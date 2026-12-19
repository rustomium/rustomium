// Vibration (https://w3c.github.io/vibration/) and Web Share
// (https://w3c.github.io/web-share/), windows only.
//
// navigator.vibrate(): desktops have no vibrator, so a valid call is
// silently ignored and returns true (false without sticky activation or
// for a hidden document, as the spec says).
//
// navigator.share() hands title, text and URL to the browser, which shows
// the OS share sheet (Windows) or copies the link to the clipboard and
// says so (elsewhere). Files are not supported: canShare() is false for
// them and share() rejects with NotAllowedError.
(function (N) {
  'use strict';
  const G = globalThis;
  if (!G.Navigator) return;
  const P = G.Navigator.prototype;
  const method = (name, fn, length) => {
    Object.defineProperty(P, name, { value: fn, writable: true, configurable: true, enumerable: true });
    Object.defineProperty(fn, 'length', { value: length });
    Object.defineProperty(fn, 'name', { value: name });
  };
  const brand = (o) => {
    if (!(o instanceof G.Navigator)) throw new TypeError('Illegal invocation');
  };

  // ------------------------------------------------------------ vibrate
  const MAX_ENTRIES = 10;
  const MAX_DURATION = 10000;
  // WebIDL `unsigned long` (modulo 2^32).
  const ulong = (v) => {
    const n = Number(v);
    if (!Number.isFinite(n)) return 0;
    const t = Math.trunc(n) % 4294967296;
    return t < 0 ? t + 4294967296 : t;
  };
  // https://w3c.github.io/vibration/#vibration-interface
  method('vibrate', function vibrate(pattern) {
    brand(this);
    if (arguments.length < 1) {
      throw new TypeError("Failed to execute 'vibrate' on 'Navigator': 1 argument required, but only 0 present.");
    }
    // (unsigned long or sequence<unsigned long>)
    let list;
    if (pattern !== null && (typeof pattern === 'object' || typeof pattern === 'function') && pattern[Symbol.iterator] !== undefined) {
      list = Array.from(pattern, ulong);
    } else {
      list = [ulong(pattern)];
    }
    // "Validate and normalize": at most MAX_ENTRIES entries of at most
    // MAX_DURATION ms (the ones beyond are dropped or clamped).
    list = list.slice(0, MAX_ENTRIES).map((d) => Math.min(d, MAX_DURATION));
    if (G.document.visibilityState !== 'visible' || !N.fullyActive()) return false;
    if (!N.sticky()) return false;
    // No vibration mechanism: "perform vibration" does nothing.
    return true;
  }, 1);

  // ------------------------------------------------------------ Web Share
  const SHARE = "Failed to execute 'share' on 'Navigator': ";
  // ShareData, its members in lexicographic order. Returns
  // { files, text, title, url } (undefined for absent members).
  const shareData = (data) => {
    if (data === undefined || data === null) return {};
    if (typeof data !== 'object' && typeof data !== 'function') {
      throw new TypeError("The provided value is not of type 'ShareData'.");
    }
    const out = {};
    if (data.files !== undefined) {
      const f = data.files;
      if (f === null || typeof f !== 'object' || typeof f[Symbol.iterator] !== 'function') {
        throw new TypeError("Failed to read the 'files' property from 'ShareData': The provided value cannot be converted to a sequence.");
      }
      out.files = Array.from(f, (x) => {
        if (!(x instanceof G.File)) throw new TypeError("Failed to read the 'files' property from 'ShareData': Failed to convert value to 'File'.");
        return x;
      });
    }
    if (data.text !== undefined) out.text = `${data.text}`;
    if (data.title !== undefined) out.title = `${data.title}`;
    if (data.url !== undefined) out.url = `${data.url}`;
    return out;
  };
  // "Validate share data": an error to throw, or the parsed URL (or '').
  const validate = (d) => {
    if (d.files === undefined && d.text === undefined && d.title === undefined && d.url === undefined) {
      return [new TypeError(`${SHARE}No known share data fields supplied. If using only new fields (other than title, text and url), you must feature-detect them first.`)];
    }
    if (d.files !== undefined && d.files.length === 0 && d.text === undefined && d.title === undefined && d.url === undefined) {
      return [new TypeError(`${SHARE}No known share data fields supplied.`)];
    }
    let url = '';
    if (d.url !== undefined) {
      let u;
      try {
        u = new URL(d.url, N.baseUrl());
      } catch (e) {
        return [new TypeError(`${SHARE}Invalid URL`)];
      }
      if (u.protocol !== 'http:' && u.protocol !== 'https:') return [new TypeError(`${SHARE}Invalid URL`)];
      url = u.href;
    }
    // No file sharing on this platform.
    if (d.files !== undefined && d.files.length > 0) {
      return [new DOMException(`${SHARE}Permission denied`, 'NotAllowedError')];
    }
    return [null, url];
  };
  let sharing = false;
  // https://w3c.github.io/web-share/#share-method
  method('share', function share(data) {
    try {
      brand(this);
      if (!N.fullyActive()) throw new DOMException(`${SHARE}The document is not fully active.`, 'InvalidStateError');
      const d = shareData(data);
      if (!N.policyAllowed(G.document, 'web-share')) {
        throw new DOMException(`${SHARE}Permission denied`, 'NotAllowedError');
      }
      if (sharing) throw new DOMException(`${SHARE}An earlier share has not yet completed.`, 'InvalidStateError');
      if (!N.activation(true)) {
        throw new DOMException(`${SHARE}Must be handling a user gesture to perform a share request.`, 'NotAllowedError');
      }
      const [error, url] = validate(d);
      if (error) throw error;
      sharing = true;
      return new Promise((resolve, reject) => {
        const sent = N.share(d.title === undefined ? '' : d.title, d.text === undefined ? '' : d.text, url, (shared) => {
          sharing = false;
          if (shared === true) resolve();
          else reject(new DOMException('Share canceled', 'AbortError'));
        });
        if (!sent) {
          sharing = false;
          reject(new DOMException(`${SHARE}Share is not supported here.`, 'NotAllowedError'));
        }
      });
    } catch (e) {
      return Promise.reject(e);
    }
  }, 0);
  // https://w3c.github.io/web-share/#canshare-method
  method('canShare', function canShare(data) {
    brand(this);
    const d = shareData(data);
    if (!N.fullyActive()) return false;
    if (!N.policyAllowed(G.document, 'web-share')) return false;
    return validate(d)[0] === null;
  }, 0);
})
