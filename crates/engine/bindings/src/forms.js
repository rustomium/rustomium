// The script-facing parts of forms that are easiest to express in
// JavaScript: ValidityState (the flags come from N.validity), FormData
// (entries from N.formEntries; values are strings or Files), the
// select.remove(index) overload and InputEvent init for trusted input
// events. Runs once per window realm after the prelude.
(function (N) {
  'use strict';
  const G = globalThis;
  const TOKEN = {};
  const { def } = N.shared;
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });

  // ------------------------------------------------------------ ValidityState

  const FLAGS = ['valueMissing', 'typeMismatch', 'patternMismatch', 'tooLong', 'tooShort',
    'rangeUnderflow', 'rangeOverflow', 'stepMismatch', 'badInput', 'customError'];
  const owners = new WeakMap();
  const ownerOf = (state) => {
    const el = owners.get(state);
    if (!el) throw new TypeError('Illegal invocation');
    return el;
  };
  class ValidityState {
    constructor(token = null, el) {
      if (token !== TOKEN) throw new TypeError('Illegal constructor');
      owners.set(this, el);
    }
    get valid() {
      const f = N.validity(ownerOf(this));
      return !f || !f.some(Boolean);
    }
  }
  FLAGS.forEach((name, i) => {
    def(ValidityState.prototype, name, Object.getOwnPropertyDescriptor({
      get [name]() {
        const f = N.validity(ownerOf(this));
        return !!(f && f[i]);
      },
    }, name));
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
          if (!(this instanceof C) || !this.nodeType) throw new TypeError('Illegal invocation');
          s = new ValidityState(TOKEN, this);
          states.set(this, s);
        }
        return s;
      },
    });
  }
  // (N.internalsElement throws unless the element is form-associated.)
  if (G.ElementInternals) {
    def(ElementInternals.prototype, 'validity', {
      get() {
        const el = N.internalsElement(this);
        let s = states.get(el);
        if (!s) states.set(el, s = new ValidityState(TOKEN, el));
        return s;
      },
    });
    def(ElementInternals.prototype, 'setFormValue', {
      writable: true,
      value: function setFormValue(value) {
        if (arguments.length < 1) throw new TypeError("Failed to execute 'setFormValue' on 'ElementInternals': 1 argument required, but only 0 present.");
        // (The second argument, the state, is for formStateRestoreCallback:
        // form state is not restored here.)
        const isFile = (v) => typeof G.File === 'function' && v instanceof G.File;
        const list = value == null ? null : value instanceof FormData ? data.get(value)
          : [['', isFile(value) ? value : str(value).toWellFormed()]];
        const el = N.internalsElement(this);
        N.setFormValue(el, list && flatten(list), !(value instanceof FormData));
      },
    });
  }

  // ------------------------------------------------------------ select.remove

  if (G.HTMLSelectElement && G.Element) {
    const elementRemove = Element.prototype.remove;
    def(HTMLSelectElement.prototype, 'remove', {
      writable: true,
      value: function remove(index = undefined) {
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
      value: function setRangeText(replacement, start = undefined, end, selectionMode) {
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
  // Entries as the natives take them: `[name, value, …]`, files as
  // `[filename, type, ArrayBuffer]`.
  const flatten = (list) => {
    const flat = [];
    for (const [k, v] of list) {
      if (typeof v === 'string') {
        flat.push(k, v);
      } else {
        const r = G.__rustomiumFormDataBody(v);
        flat.push(k, [v.name, v.type, r ? r[1] : new ArrayBuffer(0)]);
      }
    }
    return flat;
  };
  // Forms whose entry list is being constructed (the "constructing entry
  // list" flag): `new FormData(form)` from a `formdata` listener throws and
  // a submission from one does nothing.
  const constructing = new WeakSet();
  // https://html.spec.whatwg.org/multipage/form-control-infrastructure.html#constructing-the-form-data-set
  // (with the `formdata` event); `null` when the flag is already set.
  const constructEntryList = (form, submitter, charset) => {
    if (constructing.has(form)) return null;
    constructing.add(form);
    try {
      const flat = N.formEntries(form, submitter, charset);
      // File entries are the selected File objects of the form's file
      // inputs, in tree order (an input without files gives one empty File).
      const files = [];
      for (const el of form.elements) {
        if (el.localName === 'input' && el.type === 'file' && el.files) files.push(...el.files);
      }
      const list = [];
      for (let i = 0; i + 1 < flat.length; i += 2) {
        let v = flat[i + 1];
        if (Array.isArray(v)) {
          const j = files.findIndex((f) => f.name === v[0] && f.size === v[2].byteLength);
          v = j >= 0 ? files.splice(j, 1)[0] : new G.File([v[2]], v[0], { type: v[1] });
        }
        list.push([flat[i], v]);
      }
      const fd = new FormData();
      data.set(fd, list);
      const e = new FormDataEvent('formdata', { bubbles: true, formData: fd });
      N.trusted(e);
      N.dispatch(form, e);
      return data.get(fd).slice();
    } finally {
      constructing.delete(form);
    }
  };
  class FormData {
    constructor(form, submitter) {
      let list = [];
      if (form !== undefined) {
        if (!N.isForm(form)) throw new TypeError("Failed to construct 'FormData': parameter 1 is not of type 'HTMLFormElement'.");
        if (submitter !== undefined && submitter !== null) {
          if (!N.isSubmitButton(submitter)) {
            throw new TypeError("Failed to construct 'FormData': The specified element is not a submit button.");
          }
          if (submitter.form !== form) {
            throw new DOMException('The specified element is not owned by this form element', 'NotFoundError');
          }
        }
        list = constructEntryList(form, submitter == null ? null : submitter, 'UTF-8');
        if (list === null) throw new DOMException('The form is already constructing its entry list', 'InvalidStateError');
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
    // (Live, by position, as Web IDL's iterables are.)
    *entries() { const l = data.get(this); for (let i = 0; i < l.length; i++) yield [l[i][0], l[i][1]]; }
    *keys() { const l = data.get(this); for (let i = 0; i < l.length; i++) yield l[i][0]; }
    *values() { const l = data.get(this); for (let i = 0; i < l.length; i++) yield l[i][1]; }
    forEach(cb, thisArg) {
      const l = data.get(this);
      if (typeof cb !== 'function') throw new TypeError("Failed to execute 'forEach' on 'FormData': parameter 1 is not of type 'Function'.");
      for (let i = 0; i < l.length; i++) {
        const p = l[i];
        cb.call(thisArg, p[1], p[0], this);
      }
    }
    [Symbol.iterator]() { return this.entries(); }
  }
  def(FormData.prototype, Symbol.toStringTag, { value: 'FormData', enumerable: false });
  global('FormData', FormData);

  // ------------------------------------------------------------ SubmitEvent, FormDataEvent

  const eventInit = new WeakMap();
  class SubmitEvent extends Event {
    constructor(type, init) {
      if (arguments.length < 1) throw new TypeError("Failed to construct 'SubmitEvent': 1 argument required, but only 0 present.");
      super(type, init);
      let submitter = init == null ? null : init.submitter;
      if (submitter === undefined) submitter = null;
      if (submitter !== null && !(submitter instanceof G.HTMLElement)) {
        throw new TypeError("Failed to construct 'SubmitEvent': member submitter is not of type 'HTMLElement'.");
      }
      eventInit.set(this, submitter);
    }
    get submitter() {
      if (!eventInit.has(this)) throw new TypeError('Illegal invocation');
      return eventInit.get(this);
    }
  }
  def(SubmitEvent.prototype, Symbol.toStringTag, { value: 'SubmitEvent', enumerable: false });
  global('SubmitEvent', SubmitEvent);
  class FormDataEvent extends Event {
    constructor(type, init) {
      if (arguments.length < 2) throw new TypeError(`Failed to construct 'FormDataEvent': 2 arguments required, but only ${arguments.length} present.`);
      if (init === null || (typeof init !== 'object' && typeof init !== 'function')) {
        throw new TypeError("Failed to construct 'FormDataEvent': parameter 2 is not of type 'FormDataEventInit'.");
      }
      const formData = init.formData;
      if (!(formData instanceof FormData)) {
        throw new TypeError("Failed to construct 'FormDataEvent': member formData is not of type 'FormData'.");
      }
      super(type, init);
      eventInit.set(this, formData);
    }
    get formData() {
      if (!eventInit.has(this)) throw new TypeError('Illegal invocation');
      return eventInit.get(this);
    }
  }
  def(FormDataEvent.prototype, Symbol.toStringTag, { value: 'FormDataEvent', enumerable: false });
  global('FormDataEvent', FormDataEvent);

  // The form submission algorithm's `submit` event: `true` unless canceled.
  N.setHook('fireSubmit', function (form, submitter) {
    // Composed, as in browsers (SubmitEvent.window.js).
    const e = new SubmitEvent('submit', { bubbles: true, cancelable: true, composed: true, submitter: submitter || null });
    N.trusted(e);
    return N.dispatch(form, e);
  });
  // The entry list of a submission in `charset` (after the `formdata`
  // event), flat as N.formEntries returns it (files as `[filename, type,
  // ArrayBuffer]`); `null` when the form is constructing its entry list.
  N.setHook('submissionEntries', function (form, submitter, charset) {
    const list = constructEntryList(form, submitter || null, charset);
    return list && flatten(list);
  });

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
