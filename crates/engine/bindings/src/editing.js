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
  const def = (o, name, desc) =>
    Object.defineProperty(o, name, Object.assign({ configurable: true, enumerable: true }, desc));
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
  const indirectEval = G.eval;
  let engine = null;
  let engineDocument = null;
  // One engine per document (its state, such as styleWithCSS, is the
  // document's; a window keeps its realm when its initial about:blank
  // document is replaced).
  function spec() {
    if (!engine || engineDocument !== G.document) {
      engineDocument = G.document;
      engine = indirectEval(N.editingSpec())(G, N);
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

  let execDepth = 0;
  method(DP, 'execCommand', function execCommand(commandId, showUI, value) {
    const other = foreign(this, 'execCommand', execCommand);
    if (other) return other.apply(this, arguments);
    const l = String(commandId).toLowerCase();
    if (execDepth > 4) return false;
    const v = value === undefined ? '' : String(value);
    if (l === 'copy' || l === 'cut') {
      if (!N.userActivation()) return false;
      return clipboardAction(l) !== null;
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
    const other = foreign(this, 'queryCommandSupported', queryCommandSupported);
    if (other) return other.call(this, commandId);
    const l = String(commandId).toLowerCase();
    return SPEC_COMMANDS.has(l) || NATIVE_COMMANDS.has(l);
  });
  method(DP, 'queryCommandEnabled', function queryCommandEnabled(commandId) {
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
    const other = foreign(this, 'queryCommandState', queryCommandState);
    if (other) return other.call(this, commandId);
    return engineQuery('state', String(commandId).toLowerCase(), false);
  });
  method(DP, 'queryCommandIndeterm', function queryCommandIndeterm(commandId) {
    const other = foreign(this, 'queryCommandIndeterm', queryCommandIndeterm);
    if (other) return other.call(this, commandId);
    return engineQuery('indeterm', String(commandId).toLowerCase(), false);
  });
  method(DP, 'queryCommandValue', function queryCommandValue(commandId) {
    const other = foreign(this, 'queryCommandValue', queryCommandValue);
    if (other) return other.call(this, commandId);
    const v = engineQuery('value', String(commandId).toLowerCase(), '');
    return v === undefined || v === null ? '' : String(v);
  });

  // ------------------------------------------------------------ clipboard

  class DataTransferItemList {
    constructor(token, dt) {
      if (token !== TOKEN) throw new TypeError('Illegal constructor');
      hidden.set(this, dt);
    }
    get length() {
      const st = hidden.get(hidden.get(this));
      return st.order.length + st.files.length;
    }
    add(data, type) {
      const st = hidden.get(hidden.get(this));
      if (st.readOnly) return null;
      // A File item (what `input.files = dt.files` assigns).
      if (typeof G.File === 'function' && data instanceof G.File) {
        st.files.push(data);
        return null;
      }
      if (typeof data === 'string') {
        const t = String(type).toLowerCase();
        if (st.data.has(t)) throw domError('The item already exists.', 'NotSupportedError');
        hidden.get(this).setData(t, data);
        return null;
      }
      return null;
    }
    clear() { hidden.get(this).clearData(); }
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
    get types() { return Object.freeze(hidden.get(this).order.slice()); }
    get files() {
      const st = hidden.get(this);
      const fl = G.__rustomiumFileList;
      if (!fl) return Object.freeze(st.files.slice());
      if (!st.fileList || fl.items(st.fileList).length !== st.files.length) st.fileList = fl.make(st.files.slice());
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
    }
    clearData(format) {
      const st = hidden.get(this);
      if (st.readOnly) return;
      if (format === undefined) {
        st.data.clear();
        st.order.length = 0;
        return;
      }
      const f = String(format).toLowerCase();
      st.data.delete(f);
      st.order = st.order.filter((x) => x !== f);
    }
    setDragImage() {}
  }
  global('DataTransfer', DataTransfer);
  global('DataTransferItemList', DataTransferItemList);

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
  function clipboardAction(type, text, html) {
    const target = clipboardTarget();
    if (!target) return null;
    const dt = new DataTransfer();
    if (type === 'paste') {
      if (text) dt.setData('text/plain', text);
      if (html) dt.setData('text/html', html);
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
  N.setHook('clipboardAction', function (type, text, html) {
    const r = clipboardAction(type, text, html);
    if (type === 'copy' || type === 'cut') {
      if (!Array.isArray(r)) return false;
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

  // navigator.clipboard: writeText needs transient user activation;
  // readText is answered by the embedder only for the focused page.
  class Clipboard extends EventTarget {
    constructor(token) {
      if (token !== TOKEN) throw new TypeError('Illegal constructor');
      super();
    }
    writeText(data) {
      const s = String(data);
      return new Promise((resolve, reject) => {
        if (!N.userActivation() || !N.clipboardWrite(s, null)) {
          reject(domError('Write permission denied.', 'NotAllowedError'));
        } else resolve();
      });
    }
    write(items) {
      return new Promise((resolve, reject) => {
        const list = Array.from(items || []);
        const item = list[0];
        if (!item || !N.userActivation()) {
          reject(domError('Write permission denied.', 'NotAllowedError'));
          return;
        }
        Promise.resolve(item.getType ? item.getType('text/plain') : '').then((blob) =>
          typeof blob === 'string' ? blob : blob && blob.text ? blob.text() : String(blob)
        ).then((t) => {
          if (N.clipboardWrite(t, null)) resolve();
          else reject(domError('Write permission denied.', 'NotAllowedError'));
        }, reject);
      });
    }
    readText() {
      return new Promise((resolve, reject) => {
        const ok = N.clipboardRead((text) => {
          if (text === null) reject(domError('Read permission denied.', 'NotAllowedError'));
          else resolve(text);
        });
        if (!ok) reject(domError('Read permission denied.', 'NotAllowedError'));
      });
    }
    read() {
      return this.readText().then((t) => [{
        types: ['text/plain'],
        getType: () => Promise.resolve(G.Blob ? new G.Blob([t], { type: 'text/plain' }) : t),
      }]);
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
    get source() { return toggleState.get(this)[2]; }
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
        if (n.nodeType === 1 && (n.localName === 'button' || n.localName === 'input') && targetOf(n) === stack[stack.length - 1]) return;
      }
    }
    hideAllUntil(i >= 0 ? stack[i] : null, d, false, true);
  });
  N.setHook('escape', function () {
    const d = doc();
    if (!d) return false;
    const stack = stackOf(d);
    if (stack.length) {
      hidePopover(stack[stack.length - 1], true, true, false);
      return true;
    }
    // The topmost modal dialog gets `cancel`, then closes.
    const dlg = topModal(d);
    if (dlg) {
      requestClose(dlg, null);
      return true;
    }
    return false;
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
  function closeDialog(dlg, result) {
    if (!dlg.hasAttribute('open')) return;
    fireBeforeToggle(dlg, 'open', 'closed', false, null);
    if (!dlg.hasAttribute('open')) return;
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
    const go = N.dispatch(dlg, trusted(new Event('cancel', { cancelable: true })));
    if (go) closeDialog(dlg, result);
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
    constructor(token, node, offset) {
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
    method(RP, 'getClientRects', function getClientRects() {
      const [sx, sy] = scroll();
      const list = N.rangeRects(this).map((b) => new DOMRect(b[0] - sx, b[1] - sy, b[2], b[3]));
      const o = Object.create(DOMRectList.prototype);
      list.forEach((r, i) => Object.defineProperty(o, i, { value: r, enumerable: true }));
      Object.defineProperty(o, 'length', { value: list.length });
      Object.defineProperty(o, 'item', { value: (i) => list[i >>> 0] || null });
      o[Symbol.iterator] = () => list[Symbol.iterator]();
      return o;
    });
    method(RP, 'getBoundingClientRect', function getBoundingClientRect() {
      const rects = N.rangeRects(this);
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
