// Editing, clipboard and the top layer, on top of the natives of
// editing.rs (`N`): contentEditable / designMode / isContentEditable,
// document.execCommand and queryCommand*, beforeinput / input dispatch for
// user editing (InputEvent.getTargetRanges / dataTransfer), copy / cut /
// paste events (ClipboardEvent, DataTransfer), navigator.clipboard, the
// popover API (light dismiss, popovertarget buttons, beforetoggle /
// toggle), <dialog> (show / showModal / close / requestClose, cancel on
// Escape), form method=dialog, ToggleEvent, CaretPosition and Range
// geometry. Runs once per window realm after the prelude.
(function (N) {
  'use strict';
  const G = globalThis;
  const TOKEN = {};
  const hidden = new WeakMap();
  const { def } = N.shared;
  const getter = (o, name, get, set) => def(o, name, { get, set });
  const method = (o, name, value) => def(o, name, { value, writable: true });
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const trusted = (e) => {
    N.trusted(e);
    return e;
  };
  const domError = (msg, name) => new DOMException(msg, name);
  const doc = () => G.document;
  const HP = HTMLElement.prototype;

  // ------------------------------------------------------------ editability

  getter(HP, 'contentEditable', function () {
    const v = this.getAttribute('contenteditable');
    if (v === null) return 'inherit';
    const l = v.toLowerCase();
    if (l === '' || l === 'true') return 'true';
    if (l === 'false') return 'false';
    if (l === 'plaintext-only') return 'plaintext-only';
    return 'inherit';
  }, function (v) {
    const l = String(v).toLowerCase();
    if (l === 'inherit') this.removeAttribute('contenteditable');
    else if (l === 'true' || l === 'false' || l === 'plaintext-only') this.setAttribute('contenteditable', l);
    else throw domError("The value provided ('" + v + "') is not one of 'true', 'false', 'plaintext-only', or 'inherit'.", 'SyntaxError');
  });
  getter(HP, 'isContentEditable', function () {
    return this.isConnected && N.editable(this) !== 0;
  });
  for (const [prop, attr] of [['enterKeyHint', 'enterkeyhint'], ['inputMode', 'inputmode']]) {
    getter(HP, prop, function () {
      return (this.getAttribute(attr) || '').toLowerCase();
    }, function (v) { this.setAttribute(attr, String(v)); });
  }
  const DP = Document.prototype;
  getter(DP, 'designMode', function () {
    return N.designMode(this) ? 'on' : 'off';
  }, function (v) {
    const l = String(v).toLowerCase();
    if (l === 'on' || l === 'off') N.designMode(this, l === 'on');
  });

  // ------------------------------------------------------------ input events

  const inputExtras = new WeakMap();
  if (G.InputEvent) {
    const IP = InputEvent.prototype;
    method(IP, 'getTargetRanges', function getTargetRanges() {
      const x = inputExtras.get(this);
      return x && x.ranges ? x.ranges.slice() : [];
    });
    getter(IP, 'dataTransfer', function () {
      const x = inputExtras.get(this);
      return x && x.dataTransfer ? x.dataTransfer : null;
    });
  }

  const INPUT_COMMANDS = {
    insertText: 'insertText',
    insertReplacementText: 'insertReplacementText',
    insertCompositionText: 'insertText',
    insertFromComposition: 'insertText',
    insertLineBreak: 'insertLineBreak',
    insertParagraph: 'insertParagraph',
    insertFromPaste: 'insertFromPaste',
    insertFromDrop: 'insertText',
    insertLink: 'createLink',
    deleteContentBackward: 'delete',
    deleteContentForward: 'forwardDelete',
    deleteWordBackward: 'deleteWordBackward',
    deleteWordForward: 'deleteWordForward',
    deleteByCut: 'deleteByCut',
    historyUndo: 'undo',
    historyRedo: 'redo',
    formatBold: 'bold',
    formatItalic: 'italic',
    formatUnderline: 'underline',
    formatStrikeThrough: 'strikeThrough',
    formatSuperscript: 'superscript',
    formatSubscript: 'subscript',
    formatRemove: 'removeFormat',
  };
  const PLAIN_ALLOWED = /^(insert(Text|ReplacementText|CompositionText|FromComposition|LineBreak|Paragraph|FromPaste|FromDrop)|delete|history)/;

  function fireInput(target, type, inputType, data, dataTransfer, cancelable) {
    const e = trusted(new InputEvent(type, {
      bubbles: true, cancelable, composed: true, inputType, data: data === undefined ? null : data, view: G,
    }));
    inputExtras.set(e, {
      ranges: type === 'beforeinput' ? N.targetRanges() : [],
      dataTransfer: dataTransfer || null,
    });
    return N.dispatch(target, e);
  }

  // User editing (called by the embedder): fires beforeinput, performs the
  // edit unless canceled, fires input. Returns true if the selection was
  // in editable content.
  function editInput(inputType, data, html) {
    const host = N.selectionHost();
    if (!host) return false;
    const plain = N.selectionEditable() === 2;
    if (plain && !PLAIN_ALLOWED.test(inputType)) return true;
    let dt = null;
    if (inputType === 'insertFromPaste' || inputType === 'insertFromDrop') {
      dt = new DataTransfer();
      if (data) dt.setData('text/plain', data);
      if (html && !plain) dt.setData('text/html', html);
    }
    const textual = /^insert/.test(inputType) && !dt;
    if (!fireInput(host, 'beforeinput', inputType, textual ? data : null, dt, true)) return true;
    const cmd = INPUT_COMMANDS[inputType];
    if (!cmd) return true;
    let done;
    if (inputType === 'insertFromPaste' && html && !plain) done = N.exec('insertHTML', html);
    else if (inputType === 'insertFromPaste' || (plain && !PLAIN_SPEC.test(cmd))) done = N.exec(cmd, data || '');
    else done = runCommand(cmd, data || '');
    if (done && host.isConnected) fireInput(host, 'input', inputType, textual ? data : null, dt, false);
    return true;
  }
  N.setHook('editInput', editInput);

  // ------------------------------------------------------------ execCommand

  // The rich-text commands run on the Editing APIs draft's reference
  // implementation (editing_spec.js), evaluated in this realm on first use
  // (it is large, and most pages never edit). The rest (undo / redo,
  // clipboard, word deletion, plain-text-only hosts, pasted markup) stays
  // native (editing.rs).
  let engine = null;
  let engineDocument = null;
  // One engine per document (its state, such as styleWithCSS, is the
  // document's; a window keeps its realm when its initial about:blank
  // document is replaced).
  function spec() {
    if (!engine || engineDocument !== G.document) {
      engineDocument = G.document;
      engine = N.editingSpec()(G, N);
    }
    return engine;
  }
  const SPEC_COMMANDS = new Set(['backcolor', 'bold', 'createlink', 'fontname', 'fontsize', 'forecolor',
    'hilitecolor', 'italic', 'removeformat', 'strikethrough', 'subscript', 'superscript', 'underline',
    'unlink', 'delete', 'formatblock', 'forwarddelete', 'indent', 'inserthorizontalrule', 'inserthtml',
    'insertimage', 'insertlinebreak', 'insertorderedlist', 'insertparagraph', 'inserttext',
    'insertunorderedlist', 'justifycenter', 'justifyfull', 'justifyleft', 'justifyright', 'outdent',
    'defaultparagraphseparator', 'stylewithcss', 'usecss']);
  // Commands that change no content (no undo step, no input event).
  const SETTINGS = new Set(['defaultparagraphseparator', 'stylewithcss', 'usecss']);
  // execCommand's `input` events (Input Events inputType; none if absent).
  const EXEC_INPUT = {
    inserttext: 'insertText', delete: 'deleteContentBackward', forwarddelete: 'deleteContentForward',
    insertparagraph: 'insertParagraph', insertlinebreak: 'insertLineBreak', inserthtml: 'insertText',
    insertimage: 'insertText', insertorderedlist: 'insertOrderedList',
    insertunorderedlist: 'insertUnorderedList', inserthorizontalrule: 'insertHorizontalRule',
    bold: 'formatBold', italic: 'formatItalic', underline: 'formatUnderline', strikethrough: 'formatStrikeThrough',
    subscript: 'formatSubscript', superscript: 'formatSuperscript', createlink: 'insertLink',
    unlink: '', removeformat: 'formatRemove', indent: 'formatIndent', outdent: 'formatOutdent',
    justifycenter: 'formatJustifyCenter', justifyfull: 'formatJustifyFull', justifyleft: 'formatJustifyLeft',
    justifyright: 'formatJustifyRight', formatblock: '', fontname: 'formatFontName', fontsize: '',
    forecolor: 'formatFontColor', backcolor: 'formatBackColor', hilitecolor: 'formatBackColor',
    undo: 'historyUndo', redo: 'historyRedo',
  };
  // The `data` of those events: the command's value.
  const VALUE_DATA = new Set(['inserttext', 'fontname', 'forecolor', 'backcolor', 'hilitecolor']);
  // Commands the engine runs in plain-text-only hosts too.
  const PLAIN_SPEC = /^(delete|forwarddelete)$/i;
  // Commands enabled in plain-text-only hosts.
  const PLAIN_ENABLED = /^(delete|forwarddelete|inserttext|insertlinebreak|insertparagraph|inserthtml|defaultparagraphseparator|stylewithcss|usecss)$/;
  const NATIVE_COMMANDS = new Set(['undo', 'redo', 'selectall', 'copy', 'cut', 'paste']);

  // Runs a command (user editing or execCommand) with an undo step;
  // returns whether it did something.
  function runCommand(cmd, value, d) {
    const l = String(cmd).toLowerCase();
    if (!SPEC_COMMANDS.has(l)) return N.exec(cmd, value, d);
    let e;
    try {
      e = spec();
    } catch (err) {
      return N.exec(cmd, value, d);
    }
    if (!e.enabled(l)) return false;
    const mark = !SETTINGS.has(l) && N.undoMark(d);
    let done = false;
    try {
      done = e.exec(l, false, value) === true;
    } catch (err) {
      // Like execCommand, the engine never throws to the page.
      done = false;
    }
    if (mark) N.undoEnd(done);
    return done;
  }

  // A document of another window (`frame.contentDocument.execCommand()`
  // can reach this realm's methods): its own window's methods run the
  // command, with that window's engine and selection.
  function foreign(d, name, self) {
    if (!d || d === G.document) return null;
    let w = null;
    try {
      w = d.defaultView;
    } catch (e) {
      return null;
    }
    if (!w || w === G) return null;
    let f = null;
    try {
      f = w.Document.prototype[name];
    } catch (e) {
      return null;
    }
    return typeof f === 'function' && f !== self ? f : null;
  }

  const command = (d, args, name) => {
    if (!d || d.nodeType !== 9) throw new TypeError('Illegal invocation');
    if (args.length < 1) throw new TypeError(`Failed to execute '${name}' on 'Document': 1 argument required, but only 0 present.`);
  };
  let execDepth = 0;
  method(DP, 'execCommand', function execCommand(commandId, showUI = false, value) {
    command(this, arguments, 'execCommand');
    const other = foreign(this, 'execCommand', execCommand);
    if (other) return other.apply(this, arguments);
    const l = String(commandId).toLowerCase();
    if (execDepth > 4) return false;
    const v = value === undefined ? '' : l === 'inserthtml'
      ? N.trustedString(value, 'TrustedHTML', 'Document execCommand') : String(value);
    if (l === 'copy' || l === 'cut') {
      if (!N.userActivation()) return false;
      const r = clipboardAction(l);
      if (Array.isArray(r)) {
        clipboardGen++;
        N.clipboardWrite(r[0], r[1]);
      }
      return r !== null;
    }
    if (l === 'paste') return false;
    if (l === 'selectall') return N.exec('selectAll', '', this);
    if (!SPEC_COMMANDS.has(l) && !NATIVE_COMMANDS.has(l)) return false;
    // Like Chrome, every command (styleWithCSS and defaultParagraphSeparator
    // too) needs a selection in editable content.
    const host = N.selectionHost(this);
    if (!host) return false;
    const plain = N.selectionEditable(this) === 2;
    execDepth++;
    try {
      let done;
      if (NATIVE_COMMANDS.has(l)) done = N.exec(l, v, this);
      else if (plain && !SETTINGS.has(l)) {
        // Plain-text-only hosts take text, line breaks and deletions only.
        // Deletions join blocks as in rich text (the engine); the rest is
        // plain text (native).
        if (PLAIN_SPEC.test(l)) done = runCommand(l, v, this);
        else done = /^(inserttext|insertlinebreak|insertparagraph|inserthtml)$/.test(l) && N.exec(l, v, this);
      } else done = runCommand(l, v, this);
      const inputType = EXEC_INPUT[l];
      if (done && host && host.isConnected && inputType !== undefined) {
        fireInput(host, 'input', inputType, VALUE_DATA.has(l) ? v : null, null, false);
      }
      return done;
    } finally {
      execDepth--;
    }
  });
  function engineQuery(name, l, fallback) {
    if (!SPEC_COMMANDS.has(l)) return fallback;
    try {
      return spec()[name](l);
    } catch (err) {
      return fallback;
    }
  }
  method(DP, 'queryCommandSupported', function queryCommandSupported(commandId) {
    command(this, arguments, 'queryCommandSupported');
    const other = foreign(this, 'queryCommandSupported', queryCommandSupported);
    if (other) return other.call(this, commandId);
    const l = String(commandId).toLowerCase();
    return SPEC_COMMANDS.has(l) || NATIVE_COMMANDS.has(l);
  });
  method(DP, 'queryCommandEnabled', function queryCommandEnabled(commandId) {
    command(this, arguments, 'queryCommandEnabled');
    const other = foreign(this, 'queryCommandEnabled', queryCommandEnabled);
    if (other) return other.call(this, commandId);
    const l = String(commandId).toLowerCase();
    if (l === 'selectall' || l === 'copy' || l === 'cut') return true;
    if (l === 'paste') return false;
    if (l === 'undo' || l === 'redo') return N.selectionEditable(this) !== 0 && N.undoState()[l === 'undo' ? 0 : 1];
    if (SETTINGS.has(l) && !N.selectionHost(this)) return false;
    if (N.selectionEditable(this) === 2 && !PLAIN_ENABLED.test(l)) return false;
    return engineQuery('enabled', l, false);
  });
  method(DP, 'queryCommandState', function queryCommandState(commandId) {
    command(this, arguments, 'queryCommandState');
    const other = foreign(this, 'queryCommandState', queryCommandState);
    if (other) return other.call(this, commandId);
    return engineQuery('state', String(commandId).toLowerCase(), false);
  });
  method(DP, 'queryCommandIndeterm', function queryCommandIndeterm(commandId) {
    command(this, arguments, 'queryCommandIndeterm');
    const other = foreign(this, 'queryCommandIndeterm', queryCommandIndeterm);
    if (other) return other.call(this, commandId);
    return engineQuery('indeterm', String(commandId).toLowerCase(), false);
  });
  method(DP, 'queryCommandValue', function queryCommandValue(commandId) {
    command(this, arguments, 'queryCommandValue');
    const other = foreign(this, 'queryCommandValue', queryCommandValue);
    if (other) return other.call(this, commandId);
    const v = engineQuery('value', String(commandId).toLowerCase(), '');
    return v === undefined || v === null ? '' : String(v);
  });

  // ------------------------------------------------------------ clipboard

  // https://html.spec.whatwg.org/multipage/dnd.html#the-datatransferitem-interface
  class DataTransferItem {
    constructor(token, dt, kind, type, file) {
      if (token !== TOKEN) throw new TypeError('Illegal constructor');
      hidden.set(this, { dt, kind, type, file });
    }
    get kind() { return hidden.get(this).kind; }
    get type() { return hidden.get(this).type; }
    getAsString(callback) {
      const it = hidden.get(this);
      if (typeof callback !== 'function' || it.kind !== 'string') return;
      const v = it.dt.getData(it.type);
      setTimeout(() => callback(v), 0);
    }
    getAsFile() {
      const it = hidden.get(this);
      return it.kind === 'file' ? it.file : null;
    }
  }
  class DataTransferItemList {
    constructor(token, dt) {
      if (token !== TOKEN) throw new TypeError('Illegal constructor');
      hidden.set(this, dt);
      itemsSync(this);
    }
    get length() {
      const st = hidden.get(hidden.get(this));
      return st.order.length + st.files.length;
    }
    add(data, type) {
      const dt = hidden.get(this);
      const st = hidden.get(dt);
      if (st.readOnly) return null;
      // A File item (what `input.files = dt.files` assigns).
      if (typeof G.File === 'function' && data instanceof G.File) {
        st.files.push(data);
        itemsSync(this);
        return this[this.length - 1];
      }
      if (typeof data === 'string') {
        const t = String(type).toLowerCase();
        if (st.data.has(t)) throw domError('The item already exists.', 'NotSupportedError');
        dt.setData(t, data);
        return this[st.order.indexOf(t)];
      }
      return null;
    }
    remove(i) {
      const dt = hidden.get(this);
      const st = hidden.get(dt);
      if (st.readOnly) throw domError('The list is read-only.', 'InvalidStateError');
      i = Number(i) >>> 0;
      if (i < st.order.length) dt.clearData(st.order[i]);
      else if (i - st.order.length < st.files.length) {
        st.files.splice(i - st.order.length, 1);
        itemsSync(this);
      }
    }
    clear() {
      const dt = hidden.get(this);
      const st = hidden.get(dt);
      if (st.readOnly) return;
      st.data.clear();
      st.order.length = 0;
      st.files.length = 0;
      itemsSync(this);
    }
  }
  // The list's indexed properties: one DataTransferItem per string type,
  // then per file (kept while the item stays in the list).
  function itemsSync(list) {
    const dt = hidden.get(list);
    const st = hidden.get(dt);
    if (!st.itemCache) st.itemCache = new Map();
    const want = st.order.map((t) => ['s:' + t, 'string', t, null])
      .concat(st.files.map((f) => ['f', 'file', f.type, f]));
    const items = want.map(([key, kind, type, file]) => {
      const k = kind === 'file' ? file : key;
      let it = st.itemCache.get(k);
      if (!it) {
        it = new DataTransferItem(TOKEN, dt, kind, type, file);
        st.itemCache.set(k, it);
      }
      return it;
    });
    let i = 0;
    for (; i < items.length; i++) {
      Object.defineProperty(list, i, { value: items[i], configurable: true, enumerable: true, writable: false });
    }
    while (Object.prototype.hasOwnProperty.call(list, i)) delete list[i++];
    // The live FileList's indexed properties.
    if (st.fileList) {
      let j = 0;
      for (; j < st.files.length; j++) {
        Object.defineProperty(st.fileList, j, { value: st.files[j], configurable: true, enumerable: true });
      }
      while (Object.prototype.hasOwnProperty.call(st.fileList, j)) delete st.fileList[j++];
    }
  }
  class DataTransfer {
    constructor() {
      hidden.set(this, { data: new Map(), order: [], files: [], readOnly: false, dropEffect: 'none', effectAllowed: 'uninitialized' });
    }
    get dropEffect() { return hidden.get(this).dropEffect; }
    set dropEffect(v) { if (/^(none|copy|link|move)$/.test(v)) hidden.get(this).dropEffect = v; }
    get effectAllowed() { return hidden.get(this).effectAllowed; }
    set effectAllowed(v) { hidden.get(this).effectAllowed = String(v); }
    get items() {
      const st = hidden.get(this);
      if (!st.items) st.items = new DataTransferItemList(TOKEN, this);
      return st.items;
    }
    get types() {
      const st = hidden.get(this);
      const t = st.order.slice();
      if (st.files.length) t.push('Files');
      return Object.freeze(t);
    }
    get files() {
      const st = hidden.get(this);
      const fl = G.__rustomiumFileList;
      if (!fl) return Object.freeze(st.files.slice());
      // One live list over the files (it follows `items` changes).
      if (!st.fileList) st.fileList = fl.make(st.files);
      return st.fileList;
    }
    getData(format) {
      let f = String(format).toLowerCase();
      if (f === 'text') f = 'text/plain';
      if (f === 'url') f = 'text/uri-list';
      const v = hidden.get(this).data.get(f);
      return v === undefined ? '' : v;
    }
    setData(format, data) {
      const st = hidden.get(this);
      if (st.readOnly) return;
      let f = String(format).toLowerCase();
      if (f === 'text') f = 'text/plain';
      if (f === 'url') f = 'text/uri-list';
      if (!st.data.has(f)) st.order.push(f);
      st.data.set(f, String(data));
      if (st.items) itemsSync(st.items);
    }
    clearData(format = undefined) {
      const st = hidden.get(this);
      if (st.readOnly) return;
      if (format === undefined) {
        st.data.clear();
        st.order.length = 0;
      } else {
        const f = String(format).toLowerCase();
        st.data.delete(f);
        st.order = st.order.filter((x) => x !== f);
      }
      if (st.items) itemsSync(st.items);
    }
    setDragImage(image, x, y) {
      if (arguments.length < 3) throw new TypeError(`Failed to execute 'setDragImage' on 'DataTransfer': 3 arguments required, but only ${arguments.length} present.`);
    }
  }
  global('DataTransfer', DataTransfer);
  global('DataTransferItemList', DataTransferItemList);
  global('DataTransferItem', DataTransferItem);

  const clipData = new WeakMap();
  class ClipboardEvent extends Event {
    constructor(type, init) {
      super(type, init);
      clipData.set(this, init && init.clipboardData ? init.clipboardData : null);
    }
    get clipboardData() { return clipData.has(this) ? clipData.get(this) : null; }
  }
  global('ClipboardEvent', ClipboardEvent);

  function clipboardTarget() {
    const f = doc().activeElement;
    const host = N.selectionHost();
    return host || (f && f !== doc().body ? f : null) || doc().body || doc().documentElement;
  }

  // copy / cut / paste with events (called by the embedder for user
  // actions). copy/cut return [text, html|null] to put on the clipboard,
  // or null; paste returns true if handled.
  function clipboardAction(type, text, html, png) {
    const target = clipboardTarget();
    if (!target) return null;
    const dt = new DataTransfer();
    if (type === 'paste') {
      if (text) dt.setData('text/plain', text);
      if (html) dt.setData('text/html', html);
      // An image on the clipboard is a file (as Chrome names it).
      if (png && typeof G.File === 'function') {
        hidden.get(dt).files.push(new G.File([png], 'image.png', { type: 'image/png' }));
      }
      hidden.get(dt).readOnly = true;
    }
    const e = trusted(new ClipboardEvent(type, { bubbles: true, cancelable: true, composed: true, clipboardData: dt }));
    const go = N.dispatch(target, e);
    if (type === 'paste') {
      if (!go) return false;
      editInput('insertFromPaste', text || '', html || null);
      return true;
    }
    if (!go) {
      const st = hidden.get(dt);
      if (st.order.length === 0) return null;
      return [dt.getData('text/plain'), st.data.has('text/html') ? dt.getData('text/html') : null];
    }
    // `text` overrides the document selection (a text control's selection).
    const sel = typeof text === 'string' ? [text, null] : N.selectionData();
    if (!sel || sel[0] === '') return null;
    if (type === 'cut' && typeof text !== 'string' && N.selectionEditable() !== 0) editInput('deleteByCut', null);
    return sel;
  }
  // copy / cut: true if data went to the clipboard; paste: true unless
  // the paste event was canceled.
  N.setHook('clipboardAction', function (type, text, html, png) {
    const r = clipboardAction(type, text, html, png);
    if (type === 'copy' || type === 'cut') {
      if (!Array.isArray(r)) return false;
      clipboardGen++;
      N.clipboardWrite(r[0], r[1]);
      return true;
    }
    return r === true;
  });
  N.setHook('selectionChanged', () => N.notifySelection());
  N.setHook('modifySelection', (alter, dir, gran) => {
    const s = doc().getSelection();
    if (s) s.modify(alter, dir, gran);
    return true;
  });

  // ------------------------------------------------------------ async clipboard
  // https://w3c.github.io/clipboard-apis/#async-clipboard-api
  // Writing needs transient user activation; reading needs the
  // `clipboard-read` permission (asked for with transient activation), and
  // the browser answers only the focused page. `text/plain`, `text/html`
  // (sanitized on read), `image/png` (decoded and re-encoded both ways),
  // `image/svg+xml`, `text/uri-list` and web custom formats (`web <type>`).

  const MIME_TOKEN = /^[!#$%&'*+.^_`|~0-9A-Za-z-]+$/;
  // https://mimesniff.spec.whatwg.org/#parse-a-mime-type (validity, the
  // essence and whether parameters follow).
  function parseMime(s) {
    s = String(s).replace(/^[\t\n\r ]+|[\t\n\r ]+$/g, '');
    const slash = s.indexOf('/');
    if (slash <= 0) return null;
    const type = s.slice(0, slash);
    const semi = s.indexOf(';', slash);
    const sub = (semi < 0 ? s.slice(slash + 1) : s.slice(slash + 1, semi)).replace(/[\t\n\r ]+$/, '');
    if (!MIME_TOKEN.test(type) || !MIME_TOKEN.test(sub)) return null;
    return { essence: (type + '/' + sub).toLowerCase(), params: semi >= 0 };
  }
  const MANDATORY_TYPES = ['text/plain', 'text/html', 'image/png'];
  const OPTIONAL_TYPES = ['text/uri-list', 'image/svg+xml'];
  // A web custom format's MIME type part (`web <type>`), or null.
  function customType(t) {
    if (!t.startsWith('web ')) return null;
    const m = parseMime(t.slice(4));
    return m && !m.params && t.slice(4) === t.slice(4).trim() ? m : null;
  }
  // https://w3c.github.io/clipboard-apis/#dom-clipboarditem-supports
  function supportsType(t) {
    t = String(t);
    if (MANDATORY_TYPES.includes(t) || OPTIONAL_TYPES.includes(t)) return true;
    return customType(t) !== null;
  }
  // A type a ClipboardItem may hold: a MIME type, or `web ` and one.
  function validItemType(t) {
    return t.startsWith('web ') ? parseMime(t.slice(4)) !== null : parseMime(t) !== null;
  }

  // Writes by this page: a ClipboardItem that read() returned is stale
  // once the clipboard changed (`getType()` rejects).
  let clipboardGen = 0;
  const isBlob = (v) => !!v && typeof v === 'object' && typeof v.arrayBuffer === 'function' &&
    typeof v.type === 'string' && typeof v.size === 'number';
  const itemSlots = new WeakMap();
  const itemSlot = (o) => {
    const s = itemSlots.get(o);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  };
  class ClipboardItem {
    constructor(items, options) {
      if (items === null || (typeof items !== 'object' && typeof items !== 'function')) {
        throw new TypeError("Failed to construct 'ClipboardItem': The provided value is not of type 'record<DOMString, (DOMString or Blob or Promise<(DOMString or Blob)>)>'.");
      }
      const reps = [];
      for (const key of Reflect.ownKeys(items)) {
        if (typeof key !== 'string') continue;
        const d = Reflect.getOwnPropertyDescriptor(items, key);
        if (!d || !d.enumerable) continue;
        let v = items[key];
        // DOMString or Blob or Promise: anything else becomes a string.
        if (!(v && typeof v.then === 'function') && !isBlob(v)) v = String(v);
        reps.push([key, v]);
      }
      if (reps.length === 0) {
        throw new TypeError("Failed to construct 'ClipboardItem': Empty dictionary argument");
      }
      for (const [t] of reps) {
        if (!validItemType(t)) {
          throw new TypeError(`Failed to construct 'ClipboardItem': Invalid type: ${t}`);
        }
      }
      let style = 'unspecified';
      if (options !== undefined && options !== null) {
        if (typeof options !== 'object') throw new TypeError("Failed to construct 'ClipboardItem': The provided value is not of type 'ClipboardItemOptions'.");
        if (options.presentationStyle !== undefined) {
          style = String(options.presentationStyle);
          if (!['unspecified', 'inline', 'attachment'].includes(style)) {
            throw new TypeError(`Failed to construct 'ClipboardItem': The provided value '${style}' is not a valid enum value of type PresentationStyle.`);
          }
        }
      }
      itemSlots.set(this, { reps, style, types: Object.freeze(reps.map((r) => r[0])) });
    }
    get presentationStyle() { return itemSlot(this).style; }
    get types() { return itemSlot(this).types; }
    getType(type) {
      let slot;
      try {
        slot = itemSlot(this);
      } catch (e) {
        return Promise.reject(e);
      }
      type = String(type);
      if (!validItemType(type)) {
        return Promise.reject(new TypeError(`Failed to execute 'getType' on 'ClipboardItem': Invalid type: ${type}`));
      }
      const rep = slot.reps.find((r) => r[0] === type);
      if (!rep) {
        return Promise.reject(domError(`Failed to execute 'getType' on 'ClipboardItem': The type '${type}' was not found`, 'NotFoundError'));
      }
      if (slot.gen !== undefined && slot.gen !== clipboardGen) {
        return Promise.reject(domError("Failed to execute 'getType' on 'ClipboardItem': The clipboard contents changed.", 'InvalidStateError'));
      }
      return Promise.resolve(rep[1]).then((v) => {
        if (isBlob(v)) return v;
        return new G.Blob([String(v)], { type });
      });
    }
    static supports(type) { return supportsType(type); }
  }
  Object.defineProperty(ClipboardItem.prototype, Symbol.toStringTag, { value: 'ClipboardItem', configurable: true });
  global('ClipboardItem', ClipboardItem);

  const fullyActive = () => N.navState()[0];
  // https://w3c.github.io/clipboard-apis/#check-clipboard-write-permission
  // Granted (as in Chrome: the browser takes writes only from the focused
  // page); with the permission at "prompt", only with transient
  // activation.
  function writePermission() {
    const p = G.isSecureContext === false ? 'denied' : N.permission('clipboard-write');
    return p === 'granted' || (p === 'prompt' && N.userActivation());
  }
  // https://w3c.github.io/clipboard-apis/#check-clipboard-read-permission
  // Granted (once asked with transient activation: the browser prompts).
  function readPermission() {
    const now = G.isSecureContext === false ? 'denied' : N.permission('clipboard-read');
    if (now === 'granted') return Promise.resolve(true);
    if (now !== 'prompt' || !N.userActivation()) return Promise.resolve(false);
    return new Promise((resolve) => {
      if (!N.request('permission', 'clipboard-read', (s) => resolve(String(s) === 'granted'))) resolve(false);
    });
  }
  // The clipboard's contents ({ text, html, png, custom }), after the
  // permission check.
  function readClipboard() {
    if (!fullyActive()) return Promise.reject(domError('Document is not fully active.', 'NotAllowedError'));
    return readPermission().then((ok) => new Promise((resolve, reject) => {
      const denied = () => reject(domError('Read permission denied.', 'NotAllowedError'));
      if (!ok) return denied();
      const asked = N.clipboardRead((data) => {
        if (data === null) denied();
        else resolve(data);
      });
      if (!asked) denied();
    }));
  }
  // Clipboard HTML for a page: parsed in an inert document, without
  // scripts, event handler attributes, `javascript:` URLs and the other
  // elements that run code or load (stable when parsed again: markup
  // that changes when re-parsed is parsed until it does not).
  const UNSAFE = 'script,iframe,frame,frameset,object,embed,applet,noscript,template,base,meta,link,style';
  function sanitizeHtml(html) {
    if (typeof G.DOMParser !== 'function') return '';
    let out = String(html);
    for (let round = 0; round < 4; round++) {
      const d = new G.DOMParser().parseFromString(out, 'text/html');
      const root = d.body || d.documentElement;
      if (!root) return '';
      for (const el of Array.from(d.querySelectorAll(UNSAFE))) el.remove();
      for (const el of Array.from(d.querySelectorAll('*'))) {
        for (const a of Array.from(el.attributes)) {
          const n = a.name.toLowerCase();
          const v = a.value.replace(/[\u0000- ]+/g, '').toLowerCase();
          if (n.startsWith('on') || n === 'srcdoc' || n === 'formaction' ||
              (/^(href|src|action|xlink:href|data|poster|background)$/.test(n) && /^(javascript|vbscript|data:text\/html)/.test(v))) {
            el.removeAttribute(a.name);
          }
        }
      }
      const next = root.innerHTML;
      if (next === out) break;
      out = next;
    }
    return out;
  }

  class Clipboard extends EventTarget {
    constructor(token) {
      if (token !== TOKEN) throw new TypeError('Illegal constructor');
      super();
    }
    writeText(data) {
      if (arguments.length < 1) {
        return Promise.reject(new TypeError("Failed to execute 'writeText' on 'Clipboard': 1 argument required, but only 0 present."));
      }
      const s = String(data);
      // A detached document's clipboard does nothing (as in Chrome).
      if (!fullyActive()) return Promise.resolve(undefined);
      return new Promise((resolve, reject) => {
        if (!writePermission() || !N.clipboardWriteItems(s, null, null, [])) {
          reject(domError('Write permission denied.', 'NotAllowedError'));
        } else {
          clipboardGen++;
          resolve();
        }
      });
    }
    write(data) {
      let items;
      try {
        if (data === null || typeof data !== 'object' || typeof data[Symbol.iterator] !== 'function') {
          throw new TypeError("Failed to execute 'write' on 'Clipboard': The provided value cannot be converted to a sequence.");
        }
        items = Array.from(data);
        for (const it of items) {
          // ClipboardItems of other windows (same-origin frames) too.
          const foreign = it && typeof it === 'object' && !itemSlots.has(it) &&
            Object.prototype.toString.call(it) === '[object ClipboardItem]';
          if (!itemSlots.has(it) && !foreign) throw new TypeError("Failed to execute 'write' on 'Clipboard': Failed to convert value to 'ClipboardItem'.");
        }
      } catch (e) {
        return Promise.reject(e);
      }
      if (!fullyActive()) return Promise.resolve(undefined);
      const denied = (msg) => Promise.reject(domError(msg || 'Write permission denied.', 'NotAllowedError'));
      if (!writePermission()) return denied();
      // As in Chrome: one item.
      if (items.length > 1) return denied('Support for multiple ClipboardItems is not implemented.');
      const it = items[0];
      const reps = !it ? [] : itemSlots.has(it) ? itemSlot(it).reps : Array.from(it.types, (t) => [t, it.getType(t)]);
      let customCount = 0;
      for (const [t] of reps) {
        if (!supportsType(t)) return denied(`Type ${t} not supported on write.`);
        if (t.startsWith('web ') && ++customCount > 100) return denied('Too many custom formats.');
      }
      return Promise.all(reps.map(([t, v]) => Promise.resolve(v).then((value) => {
        const blob = isBlob(value);
        // A custom format's Blob is of that type (with or without `web `).
        if (blob && t.startsWith('web ') && value.type !== '' && value.type !== t && value.type !== t.slice(4)) {
          throw domError(`Blob type ${value.type} does not match ${t}.`, 'NotAllowedError');
        }
        if (t === 'image/png') {
          if (!blob) throw new TypeError('Failed to write image/png: not a Blob.');
          return value.arrayBuffer().then((b) => [t, b]);
        }
        if (t === 'text/plain' || t === 'text/html' || t === 'text/uri-list' || t === 'image/svg+xml') {
          return blob ? value.text().then((s) => [t, s]) : [t, String(value)];
        }
        // Web custom formats keep their bytes.
        return (blob ? value : new G.Blob([String(value)])).arrayBuffer().then((b) => [t, b]);
      }))).then((resolved) => {
        let text = null;
        let html = null;
        let png = null;
        const custom = [];
        const enc = new G.TextEncoder();
        for (const [t, v] of resolved) {
          if (t === 'text/plain') text = v;
          else if (t === 'text/html') html = v;
          else if (t === 'image/png') png = v;
          else if (typeof v === 'string') custom.push([t, enc.encode(v).buffer]);
          else custom.push([t, v]);
        }
        const r = N.clipboardWriteItems(text, html, png, custom);
        if (r === 'DataError') throw domError('Failed to decode the image/png data.', 'DataError');
        if (r !== true) throw domError('Write permission denied.', 'NotAllowedError');
        clipboardGen++;
      });
    }
    readText() {
      if (!fullyActive()) return Promise.resolve(undefined);
      return readClipboard().then((data) => (data.text === null ? '' : data.text));
    }
    read(options) {
      let unsanitized = [];
      try {
        if (options !== undefined && options !== null && typeof options !== 'object') {
          throw new TypeError("Failed to execute 'read' on 'Clipboard': The provided value is not of type 'ClipboardUnsanitizedFormats'.");
        }
        if (options && options.unsanitized !== undefined) {
          const u = options.unsanitized;
          if (u === null || typeof u !== 'object' || typeof u[Symbol.iterator] !== 'function') {
            throw new TypeError("Failed to execute 'read' on 'Clipboard': The provided value cannot be converted to a sequence.");
          }
          unsanitized = Array.from(u, String);
        }
      } catch (e) {
        return Promise.reject(e);
      }
      if (!fullyActive()) return Promise.resolve(undefined);
      // Only `text/html` may be read unsanitized (as in Chrome).
      if (unsanitized.length > 1 || (unsanitized.length === 1 && unsanitized[0] !== 'text/html')) {
        return Promise.reject(domError('Reading unsanitized formats other than text/html is not supported.', 'NotAllowedError'));
      }
      const gen = clipboardGen;
      return readClipboard().then((data) => {
        const reps = {};
        if (data.text !== null) reps['text/plain'] = new G.Blob([data.text], { type: 'text/plain' });
        if (data.html !== null) {
          const html = unsanitized.includes('text/html') ? data.html : sanitizeHtml(data.html);
          reps['text/html'] = new G.Blob([html], { type: 'text/html' });
        }
        if (data.png !== null) reps['image/png'] = new G.Blob([data.png], { type: 'image/png' });
        for (const [t, b] of data.custom) {
          // SVG is markup: sanitized like HTML.
          reps[t] = t === 'image/svg+xml'
            ? new G.Blob([sanitizeHtml(new G.TextDecoder().decode(b))], { type: t })
            : new G.Blob([b], { type: t });
        }
        if (Object.keys(reps).length === 0) return [];
        const item = new ClipboardItem(reps);
        itemSlot(item).gen = gen;
        return [item];
      });
    }
  }
  global('Clipboard', Clipboard);
  if (G.Navigator) {
    let clip = null;
    getter(Navigator.prototype, 'clipboard', function () {
      if (!clip) clip = new Clipboard(TOKEN);
      return clip;
    });
  }

  // ------------------------------------------------------------ ToggleEvent

  const toggleState = new WeakMap();
  class ToggleEvent extends Event {
    constructor(type, init) {
      super(type, init);
      init = init || {};
      toggleState.set(this, [String(init.oldState === undefined ? '' : init.oldState),
        String(init.newState === undefined ? '' : init.newState), init.source || null]);
    }
    get oldState() { return toggleState.get(this)[0]; }
    get newState() { return toggleState.get(this)[1]; }
    get source() {
      const src = toggleState.get(this)[2];
      return src ? retargetAgainst(src, this.currentTarget) : null;
    }
  }
  if (!G.ToggleEvent) global('ToggleEvent', ToggleEvent);
  const TE = G.ToggleEvent;

  function fireBeforeToggle(el, oldState, newState, cancelable, source) {
    const e = trusted(new TE('beforetoggle', { oldState, newState, cancelable, source: source || null }));
    return N.dispatch(el, e);
  }
  // Toggle events are coalesced: a pending one keeps its old state.
  const pendingToggle = new WeakMap();
  function queueToggle(el, oldState, newState, source) {
    const p = pendingToggle.get(el);
    if (p) {
      p.newState = newState;
      return;
    }
    const rec = { oldState, newState };
    pendingToggle.set(el, rec);
    setTimeout(() => {
      pendingToggle.delete(el);
      if (rec.oldState === rec.newState) return;
      N.dispatch(el, trusted(new TE('toggle', { oldState: rec.oldState, newState: rec.newState, source: source || null })));
    }, 0);
  }

  // ------------------------------------------------------------ popovers

  const popoverType = (el) => {
    const v = el.getAttribute('popover');
    if (v === null) return null;
    const l = v.toLowerCase();
    if (l === '' || l === 'auto') return 'auto';
    if (l === 'hint') return 'hint';
    return 'manual';
  };
  getter(HP, 'popover', function () {
    return popoverType(this);
  }, function (v) {
    if (v === null) this.removeAttribute('popover');
    else this.setAttribute('popover', String(v));
  });
  const showing = (el) => N.popoverState(el);
  // Showing auto (and hint) popovers, bottom to top, per document.
  const stacks = new WeakMap();
  const stackOf = (d) => {
    let s = stacks.get(d);
    if (!s) stacks.set(d, s = []);
    // Drop popovers hidden behind our back (removed from the document).
    for (let i = s.length - 1; i >= 0; i--) if (!s[i].isConnected || !showing(s[i])) s.splice(i, 1);
    return s;
  };
  const invokers = new WeakMap();
  const prevFocus = new WeakMap();

  function checkPopover(el, expectShowing, throws, expectedDoc) {
    const fail = (msg, name) => {
      if (throws) throw domError(msg, name);
      return false;
    };
    if (popoverType(el) === null) return fail('Not supported on elements that do not have a valid value for the \'popover\' attribute.', 'NotSupportedError');
    if (expectShowing && !showing(el)) return false;
    if (!expectShowing && showing(el)) return false;
    if (!el.isConnected) return fail('Invalid on disconnected popover elements.', 'InvalidStateError');
    if (expectedDoc && el.ownerDocument !== expectedDoc) return fail('Invalid when the document changes while showing or hiding a popover element.', 'InvalidStateError');
    if (el.localName === 'dialog' && el.namespaceURI === 'http://www.w3.org/1999/xhtml' && N.modalState(el)) {
      return fail('The dialog is already open as a dialog, and therefore cannot be opened as a popover.', 'InvalidStateError');
    }
    return true;
  }

  // The topmost showing auto popover that is an inclusive ancestor of
  // `node` (through the DOM or a popover invoker).
  function popoverAncestor(node, stack) {
    let best = -1;
    let n = node;
    const seen = new Set();
    while (n && !seen.has(n)) {
      seen.add(n);
      const i = stack.indexOf(n);
      if (i > best) best = i;
      const inv = n.nodeType === 1 ? invokers.get(n) : null;
      if (inv && stack.indexOf(n) >= 0) {
        const j = popoverAncestor(inv, stack.slice(0, stack.indexOf(n)));
        if (j > best) best = j;
      }
      n = n.parentNode || (n.host instanceof Node ? n.host : null);
    }
    return best;
  }

  function hideAllUntil(endpoint, d, focusPrevious, fireEvents) {
    const stack = stackOf(d);
    const keep = endpoint === null ? -1 : stack.indexOf(endpoint);
    let guard = 0;
    while (stack.length - 1 > keep && guard++ < 100) {
      const top = stack[stack.length - 1];
      hidePopover(top, focusPrevious, fireEvents, false);
      stackOf(d);
    }
  }

  function showPopover(el, throws, invoker) {
    if (!checkPopover(el, false, throws, null)) return;
    const d = el.ownerDocument;
    if (!fireBeforeToggle(el, 'closed', 'open', true, invoker)) return;
    if (!checkPopover(el, false, false, d)) return;
    const type = popoverType(el);
    if (invoker) invokers.set(el, invoker);
    else invokers.delete(el);
    if (type === 'auto' || type === 'hint') {
      const stack = stackOf(d);
      const anc = popoverAncestor(invoker || el.parentNode, stack);
      hideAllUntil(anc >= 0 ? stack[anc] : null, d, false, true);
      if (popoverType(el) !== type || !checkPopover(el, false, false, d)) return;
      stackOf(d).push(el);
      // Esc hides it (its close watcher).
      popoverWatchers.set(el, cwEstablish({
        cancel: () => true,
        close: () => { if (checkPopover(el, true, false, null)) hidePopover(el, true, true, false); },
        enabled: () => true,
        stale: () => !showing(el),
      }));
    }
    const f = d.activeElement;
    prevFocus.set(el, f && f !== d.body ? f : null);
    N.topLayer(el, 'add');
    N.popoverState(el, true, invoker || null);
    const af = el.querySelector('[autofocus]');
    if (af && typeof af.focus === 'function') af.focus();
    queueToggle(el, 'closed', 'open', invoker);
  }

  function hidePopover(el, focusPrevious, fireEvents, throws) {
    if (!checkPopover(el, true, throws, null)) return;
    const d = el.ownerDocument;
    const type = popoverType(el);
    if (type === 'auto' || type === 'hint') {
      const stack = stackOf(d);
      const i = stack.indexOf(el);
      if (i >= 0 && i < stack.length - 1) hideAllUntil(el, d, focusPrevious, fireEvents);
      if (!checkPopover(el, true, false, null)) return;
    }
    if (fireEvents) {
      fireBeforeToggle(el, 'open', 'closed', false, null);
      if (!checkPopover(el, true, false, null)) return;
    }
    N.topLayer(el, 'remove');
    N.popoverState(el, false);
    const pw = popoverWatchers.get(el);
    if (pw) { popoverWatchers.delete(el); cwDestroy(pw); }
    const stack = stacks.get(d);
    if (stack) {
      const i = stack.indexOf(el);
      if (i >= 0) stack.splice(i, 1);
    }
    invokers.delete(el);
    if (fireEvents) queueToggle(el, 'open', 'closed', null);
    const pf = prevFocus.get(el);
    prevFocus.delete(el);
    if (focusPrevious && pf && pf.isConnected && el.contains(d.activeElement)) pf.focus();
  }

  method(HP, 'showPopover', function showPopoverM(options) {
    const source = options && typeof options === 'object' ? options.source : undefined;
    showPopover(this, true, source || null);
  });
  method(HP, 'hidePopover', function hidePopoverM() {
    hidePopover(this, true, true, true);
  });
  method(HP, 'togglePopover', function togglePopover(options) {
    let force;
    let source = null;
    if (typeof options === 'boolean') force = options;
    else if (options && typeof options === 'object') {
      if ('force' in options && options.force !== undefined) force = !!options.force;
      source = options.source || null;
    }
    if (popoverType(this) === null) {
      throw domError("Not supported on elements that do not have a valid value for the 'popover' attribute.", 'NotSupportedError');
    }
    if (showing(this) && force !== true) hidePopover(this, true, true, true);
    else if (!showing(this) && force !== false) showPopover(this, true, source);
    else checkPopover(this, !!force, true, null);
    return showing(this);
  });

  // popovertarget / popovertargetaction on buttons and inputs.
  const explicitTargets = new WeakMap();
  function targetOf(el) {
    const ex = explicitTargets.get(el);
    if (ex && el.hasAttribute('popovertarget')) {
      if (ex.isConnected && ex.getRootNode() === el.getRootNode()) return ex;
      return null;
    }
    const id = el.getAttribute('popovertarget');
    if (id === null || id === '') return null;
    const root = el.getRootNode();
    const t = root.getElementById ? root.getElementById(id) : null;
    return t;
  }
  for (const C of [G.HTMLButtonElement, G.HTMLInputElement]) {
    if (!C) continue;
    getter(C.prototype, 'popoverTargetElement', function () {
      return targetOf(this);
    }, function (v) {
      if (v === null || v === undefined) {
        explicitTargets.delete(this);
        this.removeAttribute('popovertarget');
        return;
      }
      if (!(v instanceof Element)) throw new TypeError("Failed to set the 'popoverTargetElement' property: The provided value is not of type 'Element'.");
      explicitTargets.set(this, v);
      this.setAttribute('popovertarget', '');
    });
    getter(C.prototype, 'popoverTargetAction', function () {
      const v = (this.getAttribute('popovertargetaction') || '').toLowerCase();
      return v === 'show' || v === 'hide' ? v : 'toggle';
    }, function (v) { this.setAttribute('popovertargetaction', String(v)); });
  }
  // Activation behaviour (called from button / input activation).
  N.setHook('popoverTargetActivate', function (el) {
    if (el.disabled) return;
    if (el.form && (el.type === 'submit' || el.type === 'image' || el.type === 'reset') &&
        !(el.localName === 'button' && el.type === 'button')) return;
    const t = targetOf(el);
    if (!t || popoverType(t) === null) return;
    const action = el.popoverTargetAction;
    if (showing(t) && action !== 'show') {
      if (checkPopover(t, true, false, null)) hidePopover(t, true, true, false);
    } else if (!showing(t) && action !== 'hide') {
      if (checkPopover(t, false, false, el.ownerDocument)) showPopover(t, false, el);
    }
  });

  // Light dismiss: a pointerdown outside the topmost auto popovers closes
  // them; Escape closes the topmost popover or cancels the modal dialog.
  N.setHook('lightDismiss', function (target) {
    const d = doc();
    if (!d) return;
    const stack = stackOf(d);
    if (stack.length === 0) return;
    const i = target ? popoverAncestor(target, stack) : -1;
    // Clicking a popover's invoker toggles it through activation instead.
    if (target && i < 0) {
      for (let n = target; n; n = n.parentNode) {
        if (n.nodeType !== 1) continue;
        if ((n.localName === 'button' || n.localName === 'input') && targetOf(n) === stack[stack.length - 1]) return;
        // A popover command button is an invoker too, when it would run
        // the command (enabled, and not a form's submit or reset button).
        if (n.localName === 'button' && n.namespaceURI === 'http://www.w3.org/1999/xhtml'
            && !n.disabled
            && (n.form === null || (n.getAttribute('type') || '').toLowerCase() === 'button')
            && POPOVER_COMMANDS.includes((n.getAttribute('command') || '').toLowerCase())
            && commandTargetOf(n) === stack[stack.length - 1]) return;
      }
    }
    hideAllUntil(i >= 0 ? stack[i] : null, d, false, true);
  });
  // Esc is a close request: the newest group of close watchers (popovers,
  // dialogs, CloseWatchers) gets it.
  N.setHook('escape', function () {
    if (!doc()) return false;
    return cwProcess();
  });

  // ------------------------------------------------------------ close watchers
  // https://html.spec.whatwg.org/multipage/interaction.html#close-requests-and-close-watchers
  // A watcher: { active, running, cancel(canPreventClose) → continue?,
  // close(), enabled(), stale() }. Groups form per user activation, so a
  // page cannot trap Esc with watchers it made on its own.
  const cw = { groups: [], allowed: 1, nextAllowsNewGroup: true, seenAt: 0, historySeen: 0 };
  // "Notify the close watcher manager about user activation", for the
  // activations since the last look.
  const cwNotice = () => {
    if (cw.nextAllowsNewGroup && N.activations() > cw.seenAt) {
      cw.allowed++;
      cw.nextAllowsNewGroup = false;
    }
  };
  const docActive = () => {
    const d = doc();
    return !!d && d.defaultView === G;
  };
  function cwEstablish(w) {
    cwNotice();
    w.active = true;
    w.running = false;
    if (cw.groups.length < cw.allowed) cw.groups.push([w]);
    else cw.groups[cw.groups.length - 1].push(w);
    cw.nextAllowsNewGroup = true;
    cw.seenAt = N.activations();
    return w;
  }
  function cwDestroy(w) {
    w.active = false;
    for (let i = 0; i < cw.groups.length; i++) {
      const j = cw.groups[i].indexOf(w);
      if (j < 0) continue;
      cw.groups[i].splice(j, 1);
      if (cw.groups[i].length === 0) cw.groups.splice(i, 1);
      return;
    }
  }
  function cwClose(w) {
    if (!w.active || !docActive()) return;
    cwDestroy(w);
    w.close();
  }
  // "Request to close": `cancel` (cancelable only with history-action
  // activation when Esc asked), then close.
  function cwRequestClose(w, requireHistoryActivation) {
    if (!w.active || !w.enabled() || w.running || !docActive()) return true;
    cwNotice();
    const n = N.activations();
    const canPreventClose = !requireHistoryActivation ||
      (cw.groups.length < cw.allowed && n > cw.historySeen && n > 0);
    w.running = true;
    let go;
    try {
      go = w.cancel(canPreventClose);
    } finally {
      w.running = false;
    }
    if (!go && canPreventClose) {
      cw.historySeen = n;
      return false;
    }
    if (!w.active) return true;
    cwClose(w);
    return true;
  }
  // "Process close watchers" (a close request, Esc).
  function cwProcess() {
    cwNotice();
    for (const g of cw.groups.slice()) for (const w of g.slice()) if (w.stale && w.stale()) cwDestroy(w);
    let processed = false;
    if (cw.groups.length) {
      const group = cw.groups[cw.groups.length - 1].slice();
      for (let i = group.length - 1; i >= 0; i--) {
        const w = group[i];
        if (w.active && w.enabled()) processed = true;
        if (!cwRequestClose(w, true)) break;
      }
    }
    if (cw.allowed > 1) cw.allowed--;
    return processed;
  }
  const popoverWatchers = new WeakMap();

  if (G.EventTarget && G.Window && G.Document) {
    const watchers = new WeakMap();
    const state = (o) => {
      const w = watchers.get(o);
      if (!w) throw new TypeError('Illegal invocation');
      return w;
    };
    class CloseWatcher extends EventTarget {
      constructor(options) {
        super();
        if (!docActive()) throw domError("Failed to construct 'CloseWatcher': The document is not fully active.", 'InvalidStateError');
        const self = this;
        const w = {
          cancel: (canPreventClose) => N.dispatch(self, trusted(new Event('cancel', { cancelable: canPreventClose }))),
          close: () => { N.dispatch(self, trusted(new Event('close'))); },
          enabled: () => true,
          stale: () => false,
        };
        watchers.set(this, w);
        cwEstablish(w);
        const signal = options === undefined || options === null ? undefined : options.signal;
        if (signal !== undefined) {
          if (!(signal instanceof AbortSignal)) throw new TypeError("Failed to construct 'CloseWatcher': Failed to read the 'signal' property from 'CloseWatcherOptions': Failed to convert value to 'AbortSignal'.");
          if (signal.aborted) cwDestroy(w);
          else signal.addEventListener('abort', () => cwDestroy(w));
        }
      }
      requestClose() { cwRequestClose(state(this), false); }
      close() { cwClose(state(this)); }
      destroy() { cwDestroy(state(this)); }
    }
    for (const t of ['cancel', 'close']) {
      const slot = new WeakMap();
      getter(CloseWatcher.prototype, 'on' + t, function () { return slot.get(this) || null; }, function (v) {
        const old = slot.get(this);
        if (old) this.removeEventListener(t, old);
        if (typeof v === 'function' || (v !== null && typeof v === 'object')) {
          slot.set(this, v);
          this.addEventListener(t, v);
        } else {
          slot.delete(this);
        }
      });
    }
    Object.defineProperty(CloseWatcher.prototype, Symbol.toStringTag, { value: 'CloseWatcher', configurable: true });
    global('CloseWatcher', CloseWatcher);
  }

  // ------------------------------------------------------------ invoker commands
  // https://html.spec.whatwg.org/multipage/form-elements.html#attr-button-command
  const commandEvents = new WeakMap();
  const shadowAncestor = (root, b) => {
    for (let n = b; n; n = n.parentNode || n.host || null) if (n === root) return true;
    return false;
  };
  // "Retarget A against B".
  const retargetAgainst = (a, b) => {
    while (a) {
      const r = a.getRootNode();
      if (!(r instanceof ShadowRoot) || (b && shadowAncestor(r, b))) return a;
      a = r.host;
    }
    return a;
  };
  class CommandEvent extends Event {
    constructor(type, init) {
      super(type, init);
      init = init === undefined || init === null ? {} : init;
      const src = init.source;
      if (src !== undefined && src !== null && !(src instanceof Element)) {
        throw new TypeError("Failed to construct 'CommandEvent': Failed to read the 'source' property from 'CommandEventInit': Failed to convert value to 'Element'.");
      }
      commandEvents.set(this, [src || null, init.command === undefined ? '' : String(init.command)]);
    }
    get source() {
      const st = commandEvents.get(this);
      if (!st) throw new TypeError('Illegal invocation');
      return st[0] ? retargetAgainst(st[0], this.currentTarget) : null;
    }
    get command() {
      const st = commandEvents.get(this);
      if (!st) throw new TypeError('Illegal invocation');
      return st[1];
    }
  }
  Object.defineProperty(CommandEvent.prototype, Symbol.toStringTag, { value: 'CommandEvent', configurable: true });
  if (!G.CommandEvent) global('CommandEvent', CommandEvent);
  const KNOWN_COMMANDS = ['toggle-popover', 'show-popover', 'hide-popover', 'close', 'request-close', 'show-modal'];
  const DIALOG_COMMANDS = ['show-modal', 'close', 'request-close'];
  const POPOVER_COMMANDS = ['toggle-popover', 'show-popover', 'hide-popover'];
  const commandTargets = new WeakMap();
  function commandTargetOf(el) {
    const ex = commandTargets.get(el);
    if (ex && el.hasAttribute('commandfor')) {
      return ex.isConnected && shadowAncestor(ex.getRootNode(), el) ? ex : null;
    }
    const id = el.getAttribute('commandfor');
    if (id === null || id === '') return null;
    const root = el.getRootNode();
    return root.getElementById ? root.getElementById(id) : null;
  }
  const BP = G.HTMLButtonElement && HTMLButtonElement.prototype;
  if (BP) {
    getter(BP, 'command', function () {
      const v = this.getAttribute('command');
      if (v === null) return '';
      if (v.startsWith('--')) return v;
      const l = v.toLowerCase();
      return KNOWN_COMMANDS.includes(l) ? l : '';
    }, function (v) { this.setAttribute('command', String(v)); });
    getter(BP, 'commandForElement', function () {
      return commandTargetOf(this);
    }, function (v) {
      if (v === null || v === undefined) {
        commandTargets.delete(this);
        this.removeAttribute('commandfor');
        return;
      }
      if (!(v instanceof Element)) throw new TypeError("Failed to set the 'commandForElement' property on 'HTMLButtonElement': The provided value is not of type 'Element'.");
      commandTargets.set(this, v);
      this.setAttribute('commandfor', '');
    });
  }
  // The button activation behaviour for `commandfor` (called before the
  // popover target one; `true`: the command took the activation).
  N.setHook('commandActivate', function (el) {
    if (el.localName !== 'button' || el.disabled) return false;
    if (el.form) {
      if (el.type === 'submit' || el.type === 'reset') return false;
      // The Auto state with a form owner: neither submits nor commands.
      const t = (el.getAttribute('type') || '').toLowerCase();
      if (t !== 'button') return true;
    }
    const target = commandTargetOf(el);
    if (!target) return false;
    const raw = el.getAttribute('command');
    if (raw === null) return true;
    const lower = raw.toLowerCase();
    const custom = raw.startsWith('--');
    if (!custom && !KNOWN_COMMANDS.includes(lower)) return true;
    const isPopover = popoverType(target) !== null;
    const isDialog = target.localName === 'dialog' && target.namespaceURI === 'http://www.w3.org/1999/xhtml';
    // "Is valid command": popover commands go to any HTML element (they
    // only act on popovers), the others to elements that define them.
    const html = target.namespaceURI === 'http://www.w3.org/1999/xhtml';
    if (!custom && (!html || (!POPOVER_COMMANDS.includes(lower) && !(isDialog && DIALOG_COMMANDS.includes(lower))))) return true;
    const command = custom ? raw : lower;
    const go = N.dispatch(target, trusted(new CommandEvent('command', { cancelable: true, composed: true, command, source: el })));
    if (!go || !target.isConnected || custom) return true;
    const open = isPopover && showing(target);
    if (isPopover && command === 'hide-popover') {
      if (open && checkPopover(target, true, false, null)) hidePopover(target, true, true, false);
    } else if (isPopover && command === 'toggle-popover') {
      if (open) {
        if (checkPopover(target, true, false, null)) hidePopover(target, true, true, false);
      } else if (checkPopover(target, false, false, el.ownerDocument)) showPopover(target, false, el);
    } else if (isPopover && command === 'show-popover') {
      if (!open && checkPopover(target, false, false, el.ownerDocument)) showPopover(target, false, el);
    } else if (isDialog) {
      const value = el.hasAttribute('value') ? el.getAttribute('value') : null;
      if (command === 'show-modal') {
        if (!target.hasAttribute('open') && target.isConnected && !showing(target)) {
          try { target.showModal(); } catch (e) { /* not shown */ }
        }
      } else if (command === 'close') {
        if (target.hasAttribute('open')) closeDialog(target, value);
      } else if (command === 'request-close') {
        if (target.hasAttribute('open')) requestClose(target, value);
      }
    }
    return true;
  });

  // ------------------------------------------------------------ dialog

  const DLG = G.HTMLDialogElement && HTMLDialogElement.prototype;
  const returnValues = new WeakMap();
  const dialogFocus = new WeakMap();
  const modalStack = [];
  function topModal(d) {
    for (let i = modalStack.length - 1; i >= 0; i--) {
      const m = modalStack[i];
      if (m.isConnected && m.ownerDocument === d && m.hasAttribute('open') && N.modalState(m)) return m;
      if (!m.isConnected || !m.hasAttribute('open')) {
        N.modalState(m, false);
        N.topLayer(m, 'remove');
        modalStack.splice(i, 1);
      }
    }
    return null;
  }
  function focusDialog(dlg) {
    const auto = dlg.querySelector('[autofocus]');
    const sel = 'button,input:not([type=hidden]),select,textarea,a[href],[tabindex],[contenteditable]';
    const target = auto || dlg.querySelector(sel);
    if (target && typeof target.focus === 'function') target.focus();
    else if (dlg.focus) {
      const f = dlg.ownerDocument.activeElement;
      if (f && f !== dlg.ownerDocument.body && !dlg.contains(f) && f.blur) f.blur();
    }
  }
  // The dialog's close watcher (HTML "set the dialog close watcher"): Esc
  // fires `cancel` and closes it unless `closedby=none`.
  const dialogWatchers = new WeakMap();
  const requestResults = new WeakMap();
  const requesting = new WeakSet();
  function setDialogWatcher(dlg) {
    const old = dialogWatchers.get(dlg);
    if (old) cwDestroy(old);
    dialogWatchers.set(dlg, cwEstablish({
      cancel: (canPreventClose) => N.dispatch(dlg, trusted(new Event('cancel', { cancelable: canPreventClose }))),
      close: () => {
        const r = requestResults.has(dlg) ? requestResults.get(dlg) : null;
        requestResults.delete(dlg);
        closeDialog(dlg, r);
      },
      // requestClose() closes even a `closedby=none` dialog ("enable
      // close watcher for requestClose()").
      enabled: () => requesting.has(dlg) || dlg.closedBy !== 'none',
      stale: () => !dlg.isConnected || !dlg.hasAttribute('open'),
    }));
  }
  function dropDialogWatcher(dlg) {
    const w = dialogWatchers.get(dlg);
    if (w) { dialogWatchers.delete(dlg); cwDestroy(w); }
  }
  function closeDialog(dlg, result) {
    if (!dlg.hasAttribute('open')) return;
    fireBeforeToggle(dlg, 'open', 'closed', false, null);
    if (!dlg.hasAttribute('open')) return;
    dropDialogWatcher(dlg);
    dlg.removeAttribute('open');
    N.modalState(dlg, false);
    const i = modalStack.indexOf(dlg);
    if (i >= 0) modalStack.splice(i, 1);
    N.topLayer(dlg, 'remove');
    if (result !== null && result !== undefined) returnValues.set(dlg, String(result));
    const pf = dialogFocus.get(dlg);
    dialogFocus.delete(dlg);
    if (pf && pf.isConnected && typeof pf.focus === 'function') pf.focus();
    queueToggle(dlg, 'open', 'closed', null);
    setTimeout(() => N.dispatch(dlg, trusted(new Event('close'))), 0);
  }
  function requestClose(dlg, result) {
    if (!dlg.hasAttribute('open')) return;
    const w = dialogWatchers.get(dlg);
    if (!w || !w.active) {
      const go = N.dispatch(dlg, trusted(new Event('cancel', { cancelable: true })));
      if (go) closeDialog(dlg, result);
      return;
    }
    requestResults.set(dlg, result);
    requesting.add(dlg);
    try {
      cwRequestClose(w, false);
    } finally {
      requesting.delete(dlg);
    }
  }
  if (DLG) {
    getter(DLG, 'returnValue', function () {
      const v = returnValues.get(this);
      return v === undefined ? '' : v;
    }, function (v) { returnValues.set(this, String(v)); });
    getter(DLG, 'closedBy', function () {
      const v = (this.getAttribute('closedby') || '').toLowerCase();
      if (v === 'any' || v === 'closerequest' || v === 'none') return v;
      return N.modalState(this) ? 'closerequest' : 'none';
    }, function (v) { this.setAttribute('closedby', String(v)); });
    method(DLG, 'show', function show() {
      if (this.hasAttribute('open')) {
        if (N.modalState(this)) throw domError('The dialog is already open as a modal dialog.', 'InvalidStateError');
        return;
      }
      if (showing(this)) throw domError('The dialog is already open as a Popover.', 'InvalidStateError');
      if (!fireBeforeToggle(this, 'closed', 'open', true, null)) return;
      if (this.hasAttribute('open')) return;
      this.setAttribute('open', '');
      const f = this.ownerDocument.activeElement;
      dialogFocus.set(this, f && f !== this.ownerDocument.body ? f : null);
      setDialogWatcher(this);
      queueToggle(this, 'closed', 'open', null);
      focusDialog(this);
    });
    method(DLG, 'showModal', function showModal() {
      if (this.hasAttribute('open')) {
        if (N.modalState(this)) return;
        throw domError('The dialog is already open as a non-modal dialog.', 'InvalidStateError');
      }
      if (!this.isConnected) throw domError('The element is not in a Document.', 'InvalidStateError');
      if (showing(this)) throw domError('The dialog is already open as a Popover.', 'InvalidStateError');
      if (!fireBeforeToggle(this, 'closed', 'open', true, null)) return;
      if (this.hasAttribute('open') || !this.isConnected || showing(this)) return;
      // The focused element before the rest of the document becomes inert
      // (and loses the focus to the focus fixup rule).
      const f = this.ownerDocument.activeElement;
      this.setAttribute('open', '');
      N.modalState(this, true);
      modalStack.push(this);
      N.topLayer(this, 'add');
      dialogFocus.set(this, f && f !== this.ownerDocument.body ? f : null);
      hideAllUntil(null, this.ownerDocument, false, true);
      setDialogWatcher(this);
      queueToggle(this, 'closed', 'open', null);
      focusDialog(this);
    });
    method(DLG, 'close', function close(result) {
      closeDialog(this, result === undefined ? null : result);
    });
    method(DLG, 'requestClose', function requestCloseM(result) {
      requestClose(this, result === undefined ? null : result);
    });
  }
  // form method=dialog (called by form submission).
  N.setHook('closeDialogFromForm', function (dlg, result) {
    closeDialog(dlg, result);
  });

  // ------------------------------------------------------------ geometry

  const scroll = () => [G.scrollX || 0, G.scrollY || 0];
  class CaretPosition {
    constructor(token = null, node, offset) {
      if (token !== TOKEN) throw new TypeError('Illegal constructor');
      hidden.set(this, [node, offset]);
    }
    get offsetNode() { return hidden.get(this)[0]; }
    get offset() { return hidden.get(this)[1]; }
    getClientRect() {
      const [node, offset] = hidden.get(this);
      const r = document.createRange();
      try { r.setStart(node, offset); } catch (e) { return null; }
      const rects = r.getClientRects();
      return rects.length ? rects[0] : null;
    }
  }
  Object.defineProperty(CaretPosition.prototype, Symbol.toStringTag, { value: 'CaretPosition', configurable: true });
  global('CaretPosition', CaretPosition);
  method(DP, 'caretPositionFromPoint', function caretPositionFromPoint(x, y, options) {
    if (arguments.length < 2) throw new TypeError("Failed to execute 'caretPositionFromPoint' on 'Document': 2 arguments required.");
    if (options !== undefined && options !== null && typeof options !== 'object') {
      throw new TypeError("Failed to execute 'caretPositionFromPoint' on 'Document': The provided value is not of type 'CaretPositionFromPointOptions'.");
    }
    const r = N.caretAt(+x, +y);
    return r ? new CaretPosition(TOKEN, r[0], r[1]) : null;
  });
  method(DP, 'caretRangeFromPoint', function caretRangeFromPoint(x, y) {
    const r = N.caretAt(+x, +y);
    if (!r) return null;
    const range = this.createRange();
    range.setStart(r[0], r[1]);
    return range;
  });
  if (G.Range) {
    const RP = Range.prototype;
    // The layout's boxes, and those of SVG text (svg.js).
    const rangeRects = (range) => {
      const rects = N.rangeRects(range);
      let root = range.commonAncestorContainer;
      if (root.nodeType !== 1) root = root.parentElement;
      if (!root || !(root.namespaceURI === 'http://www.w3.org/2000/svg' || rects.length === 0 && root.querySelector('svg'))) return rects;
      void G.SVGLength; // (Loads svg.js.)
      return rects.concat(N.shared.svgRangeRects(range));
    };
    method(RP, 'getClientRects', function getClientRects() {
      const [sx, sy] = scroll();
      const list = rangeRects(this).map((b) => new DOMRect(b[0] - sx, b[1] - sy, b[2], b[3]));
      return N.shared.rectList(list);
    });
    method(RP, 'getBoundingClientRect', function getBoundingClientRect() {
      const rects = rangeRects(this);
      if (rects.length === 0) return new DOMRect(0, 0, 0, 0);
      const [sx, sy] = scroll();
      let x0 = Infinity, y0 = Infinity, x1 = -Infinity, y1 = -Infinity;
      for (const b of rects) {
        x0 = Math.min(x0, b[0]); y0 = Math.min(y0, b[1]);
        x1 = Math.max(x1, b[0] + b[2]); y1 = Math.max(y1, b[1] + b[3]);
      }
      return new DOMRect(x0 - sx, y0 - sy, x1 - x0, y1 - y0);
    });
  }
})
