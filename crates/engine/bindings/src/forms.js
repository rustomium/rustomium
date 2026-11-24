// The script-facing parts of forms that are easiest to express in
// JavaScript: ValidityState (the flags come from N.validity), FormData
// (entries from N.formEntries; values are strings or Files), the
// select.remove(index) overload and InputEvent init for trusted input
// events. Runs once per window realm after the prelude.
(function (N) {
  'use strict';
  const G = globalThis;
  const TOKEN = {};
  const def = (o, name, desc) =>
    Object.defineProperty(o, name, Object.assign({ configurable: true, enumerable: true }, desc));
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });

  // ------------------------------------------------------------ ValidityState

  const FLAGS = ['valueMissing', 'typeMismatch', 'patternMismatch', 'tooLong', 'tooShort',
    'rangeUnderflow', 'rangeOverflow', 'stepMismatch', 'badInput', 'customError'];
  const owners = new WeakMap();
  class ValidityState {
    constructor(token, el) {
      if (token !== TOKEN) throw new TypeError('Illegal constructor');
      owners.set(this, el);
    }
    get valid() {
      const f = N.validity(owners.get(this));
      return !f || !f.some(Boolean);
    }
  }
  FLAGS.forEach((name, i) => {
    def(ValidityState.prototype, name, {
      get() {
        const f = N.validity(owners.get(this));
        return !!(f && f[i]);
      },
    });
  });
  def(ValidityState.prototype, Symbol.toStringTag, { value: 'ValidityState', enumerable: false });
  global('ValidityState', ValidityState);
  const states = new WeakMap();
  for (const name of ['HTMLInputElement', 'HTMLTextAreaElement', 'HTMLSelectElement',
    'HTMLButtonElement', 'HTMLFieldSetElement', 'HTMLOutputElement', 'HTMLObjectElement']) {
    const C = G[name];
    if (!C) continue;
    def(C.prototype, 'validity', {
      get() {
        let s = states.get(this);
        if (!s) {
          s = new ValidityState(TOKEN, this);
          states.set(this, s);
        }
        return s;
      },
    });
  }

  // ------------------------------------------------------------ select.remove

  if (G.HTMLSelectElement && G.Element) {
    const elementRemove = Element.prototype.remove;
    def(HTMLSelectElement.prototype, 'remove', {
      writable: true,
      value: function remove(index) {
        if (arguments.length === 0) return elementRemove.call(this);
        this.options.remove(index);
      },
    });
  }

  // ------------------------------------------------------------ text selection APIs

  // setRangeText(replacement[, start, end[, selectionMode]]) and the `select`
  // event queued after selection changes (select(), setSelectionRange(),
  // setRangeText(), selectionStart/End/Direction setters).
  const queueSelect = (el) => {
    setTimeout(() => {
      N_dispatchSelect(el);
    }, 0);
  };
  const N_dispatchSelect = (el) => {
    el.dispatchEvent(new Event('select', { bubbles: true }));
  };
  for (const name of ['HTMLInputElement', 'HTMLTextAreaElement']) {
    const C = G[name];
    if (!C) continue;
    const P = C.prototype;
    const MODES = ['select', 'start', 'end', 'preserve'];
    def(P, 'setRangeText', {
      writable: true,
      value: function setRangeText(replacement, start, end, selectionMode) {
        if (arguments.length < 1) throw new TypeError("Failed to execute 'setRangeText': 1 argument required.");
        if (arguments.length === 2) throw new TypeError("Failed to execute 'setRangeText': 3 arguments required.");
        let mode;
        if (arguments.length > 2) {
          start = start >>> 0;
          end = end >>> 0;
          if (selectionMode !== undefined) {
            mode = String(selectionMode);
            if (!MODES.includes(mode)) {
              throw new TypeError("Failed to execute 'setRangeText': The provided value '" + mode + "' is not a valid enum value of type SelectionMode.");
            }
          }
        } else {
          start = undefined;
          end = undefined;
        }
        N.setRangeText(this, String(replacement), start, end, mode);
        queueSelect(this);
      },
    });
    for (const m of ['select', 'setSelectionRange']) {
      const orig = P[m];
      if (typeof orig !== 'function') continue;
      def(P, m, {
        writable: true,
        value: {
          [m](...args) {
            const r = orig.apply(this, args);
            if (N.selectionApplies(this)) queueSelect(this);
            return r;
          },
        }[m],
      });
    }
    for (const a of ['selectionStart', 'selectionEnd', 'selectionDirection']) {
      const d = Object.getOwnPropertyDescriptor(P, a);
      if (!d || !d.set) continue;
      def(P, a, {
        get: d.get,
        set(v) {
          d.set.call(this, v);
          if (N.selectionApplies(this)) queueSelect(this);
        },
      });
    }
  }

  // ------------------------------------------------------------ input.files

  if (G.HTMLInputElement) {
    def(HTMLInputElement.prototype, 'files', {
      get() { return null; },
      set(v) {},
    });
  }

  // ------------------------------------------------------------ Option()

  if (G.HTMLOptionElement) {
    const Option = function Option(text, value, defaultSelected, selected) {
      if (!new.target) throw new TypeError("Failed to construct 'Option': Please use the 'new' operator.");
      const o = G.document.createElement('option');
      if (text !== undefined && String(text) !== '') o.text = String(text);
      if (value !== undefined) o.value = String(value);
      if (defaultSelected) o.defaultSelected = true;
      o.selected = !!selected;
      if (new.target !== Option && new.target.prototype) Object.setPrototypeOf(o, new.target.prototype);
      return o;
    };
    Object.defineProperty(Option, 'prototype', { value: HTMLOptionElement.prototype, writable: false });
    global('Option', Option);
  }

  // ------------------------------------------------------------ valueAsDate

  if (G.HTMLInputElement) {
    const DATE_TYPES = ['date', 'month', 'week', 'time'];
    def(HTMLInputElement.prototype, 'valueAsDate', {
      get() {
        const t = this.type;
        if (!DATE_TYPES.includes(t)) return null;
        const n = this.valueAsNumber;
        if (Number.isNaN(n)) return null;
        if (t === 'month') {
          const y = 1970 + Math.floor(n / 12);
          return new Date(Date.UTC(y, ((n % 12) + 12) % 12, 1));
        }
        return new Date(n);
      },
      set(v) {
        const t = this.type;
        if (!DATE_TYPES.includes(t)) {
          throw new DOMException("This input element does not support Date values.", 'InvalidStateError');
        }
        if (v !== null && !(v instanceof Date)) {
          throw new TypeError("Failed to set the 'valueAsDate' property on 'HTMLInputElement': The provided value is not a Date.");
        }
        if (v === null || Number.isNaN(v.getTime())) {
          this.value = '';
          return;
        }
        if (t === 'month') {
          this.valueAsNumber = (v.getUTCFullYear() - 1970) * 12 + v.getUTCMonth();
          return;
        }
        this.valueAsNumber = t === 'time' ? ((v.getTime() % 86400000) + 86400000) % 86400000 : v.getTime();
      },
    });
  }

  // ------------------------------------------------------------ FormData

  const data = new WeakMap();
  const str = (v) => String(v);
  // https://xhr.spec.whatwg.org/#create-an-entry: a Blob value becomes a
  // File (named `filename`, the File's name, or "blob"); anything else a
  // string. (Blob and File come from the compat prelude, loaded later.)
  const isBlob = (v) => typeof G.Blob === 'function' && v instanceof G.Blob;
  const entryValue = (value, filename, argc) => {
    if (isBlob(value)) {
      const isFile = typeof G.File === 'function' && value instanceof G.File;
      if (isFile && argc < 3) return value;
      const name = argc >= 3 ? str(filename) : isFile ? value.name : 'blob';
      const opts = { type: value.type };
      if (isFile) opts.lastModified = value.lastModified;
      return new G.File([value], name, opts);
    }
    if (argc >= 3) throw new TypeError("Failed to execute 'append' on 'FormData': parameter 2 is not of type 'Blob'.");
    return str(value);
  };
  class FormData {
    constructor(form, submitter) {
      const list = [];
      if (form !== undefined) {
        if (!N.isForm(form)) throw new TypeError("Failed to construct 'FormData': parameter 1 is not of type 'HTMLFormElement'.");
        if (submitter !== undefined && submitter !== null) {
          if (submitter.form !== form) {
            throw new DOMException('The specified element is not owned by this form element', 'NotFoundError');
          }
        }
        const flat = N.formEntries(form, submitter == null ? null : submitter);
        for (let i = 0; i + 1 < flat.length; i += 2) {
          const v = flat[i + 1];
          list.push([flat[i], Array.isArray(v) ? new G.File([v[2]], v[0], { type: v[1] }) : v]);
        }
      }
      data.set(this, list);
    }
    append(name, value, filename) {
      if (arguments.length < 2) throw new TypeError("Failed to execute 'append' on 'FormData': 2 arguments required.");
      data.get(this).push([str(name), entryValue(value, filename, arguments.length)]);
    }
    delete(name) {
      name = str(name);
      const l = data.get(this);
      for (let i = l.length - 1; i >= 0; i--) if (l[i][0] === name) l.splice(i, 1);
    }
    get(name) {
      name = str(name);
      const e = data.get(this).find((p) => p[0] === name);
      return e ? e[1] : null;
    }
    getAll(name) {
      name = str(name);
      return data.get(this).filter((p) => p[0] === name).map((p) => p[1]);
    }
    has(name) {
      name = str(name);
      return data.get(this).some((p) => p[0] === name);
    }
    set(name, value, filename) {
      if (arguments.length < 2) throw new TypeError("Failed to execute 'set' on 'FormData': 2 arguments required.");
      name = str(name);
      value = entryValue(value, filename, arguments.length);
      const l = data.get(this);
      const i = l.findIndex((p) => p[0] === name);
      if (i < 0) {
        l.push([name, value]);
        return;
      }
      l[i] = [name, value];
      for (let j = l.length - 1; j > i; j--) if (l[j][0] === name) l.splice(j, 1);
    }
    *entries() { for (const [k, v] of data.get(this).slice()) yield [k, v]; }
    *keys() { for (const [k] of data.get(this).slice()) yield k; }
    *values() { for (const [, v] of data.get(this).slice()) yield v; }
    forEach(cb, thisArg) {
      for (const [k, v] of data.get(this).slice()) cb.call(thisArg, v, k, this);
    }
    [Symbol.iterator]() { return this.entries(); }
  }
  def(FormData.prototype, Symbol.toStringTag, { value: 'FormData', enumerable: false });
  global('FormData', FormData);

  // https://html.spec.whatwg.org/multipage/form-control-infrastructure.html#multipart-form-data
  // with File values (their bytes come from the Blob store).
  const enc = new TextEncoder();
  const crlf = (s) => s.replace(/\r\n|\r|\n/g, '\r\n');
  const escName = (s) => s.replace(/\n/g, '%0A').replace(/\r/g, '%0D').replace(/"/g, '%22');
  const multipartWithFiles = (list) => {
    let t = Date.now();
    let boundary = '----rustOmiumFormBoundary';
    for (let i = 0; i < 16; i++) { boundary += 'ABCDEFGHIJKLMNOP'[(t ^ (Math.random() * 65536)) & 15]; t >>>= 1; }
    const parts = [];
    for (const [k, v] of list) {
      let head = `--${boundary}\r\nContent-Disposition: form-data; name="${escName(crlf(k))}"`;
      if (typeof v === 'string') {
        parts.push(enc.encode(`${head}\r\n\r\n${crlf(v)}\r\n`));
        continue;
      }
      head += `; filename="${escName(v.name)}"\r\nContent-Type: ${v.type || 'application/octet-stream'}\r\n\r\n`;
      parts.push(enc.encode(head));
      const r = G.__rustomiumFormDataBody(v);
      parts.push(new Uint8Array(r ? r[1] : new ArrayBuffer(0)));
      parts.push(enc.encode('\r\n'));
    }
    parts.push(enc.encode(`--${boundary}--\r\n`));
    const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
    let o = 0;
    for (const p of parts) { out.set(p, o); o += p.length; }
    return [`multipart/form-data; boundary=${boundary}`, out.buffer];
  };

  // fetch()/XMLHttpRequest bodies: FormData is sent as multipart/form-data.
  G.__rustomiumFormDataBody = function (fd) {
    if (!(fd instanceof FormData)) return null;
    const list = data.get(fd);
    if (list.some(([, v]) => typeof v !== 'string')) return multipartWithFiles(list);
    const flat = [];
    for (const [k, v] of list) flat.push(k, v);
    return N.multipart(flat);
  };
  Object.defineProperty(G, '__rustomiumFormDataBody', { enumerable: false });

})
