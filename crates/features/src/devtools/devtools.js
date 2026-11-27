// rustOmium's developer tools (see devtools.rs). Speaks the Chrome DevTools
// Protocol through the host bridge: commands go out in batches with
// rustomium.postMessage([...]), replies and events come back in batches
// as message events whose data is an array. The browser connects the page
// to the inspected tab; nothing here names a target.
(function () {
  'use strict';
  const bridge = window.rustomium;
  const $ = (id) => document.getElementById(id);

  // ------------------------------------------------------------ limits

  const MAX_CONSOLE = 2000;      // messages kept (oldest dropped)
  const MAX_REQUESTS = 3000;     // requests kept (oldest dropped)
  const MAX_TEXT = 10000;        // characters of a string shown in the console
  const MAX_BODY_SHOWN = 1 << 20; // characters of a response body shown
  const ROW = 21;                // network row height (px)
  const RENDER_DELAY = 60;       // ms between DOM updates while busy

  // ------------------------------------------------------------ protocol

  let nextId = 1;
  const pending = new Map();
  let outbox = [];
  const handlers = {};

  function flush() {
    const batch = outbox;
    outbox = [];
    if (batch.length && bridge) bridge.postMessage(batch);
  }

  function send(method, params) {
    return new Promise((resolve, reject) => {
      const id = nextId++;
      pending.set(id, [resolve, reject]);
      outbox.push({ id: id, method: method, params: params || {} });
      if (outbox.length === 1) Promise.resolve().then(flush);
    });
  }

  function receive(m) {
    if (m.id !== undefined) {
      const p = pending.get(m.id);
      if (!p) return;
      pending.delete(m.id);
      if (m.error) p[1](new Error(m.error.message || 'error'));
      else p[0](m.result || {});
      return;
    }
    const h = handlers[m.method];
    if (h) {
      try { h(m.params || {}); } catch (e) { /* keep going */ }
    }
  }

  if (bridge) {
    bridge.onmessage = (e) => {
      const data = e.data;
      if (Array.isArray(data)) {
        for (let i = 0; i < data.length; i++) receive(data[i]);
      } else if (data) {
        receive(data);
      }
      schedule();
    };
  }

  // ------------------------------------------------------------ rendering

  let renderTimer = 0;
  let lastRender = 0;
  function schedule() {
    if (renderTimer) return;
    const wait = Math.max(0, RENDER_DELAY - (Date.now() - lastRender));
    renderTimer = setTimeout(() => {
      renderTimer = 0;
      lastRender = Date.now();
      renderConsole();
      renderNetwork();
    }, wait);
  }

  function el(tag, cls, text) {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text !== undefined && text !== null) e.textContent = text;
    return e;
  }

  function clip(s, n) {
    s = String(s);
    return s.length > n ? s.slice(0, n) + '…' : s;
  }

  function fileOf(url) {
    if (!url) return '';
    let u = String(url).split('#')[0].split('?')[0];
    if (u.endsWith('/')) u = u.slice(0, -1);
    const i = u.lastIndexOf('/');
    const name = i >= 0 ? u.slice(i + 1) : u;
    return name || url;
  }

  function nameOf(url) {
    const s = String(url);
    if (s.startsWith('data:')) return clip(s, 60);
    const base = s.split('#')[0];
    const q = base.indexOf('?');
    const file = fileOf(base);
    const query = q >= 0 ? base.slice(q) : '';
    if (file && file !== s) return file + query;
    const host = s.replace(/^[a-z]+:\/\//, '').split('/')[0];
    return host || s;
  }

  // ------------------------------------------------------------ tabs

  let panel = 'console';
  function showPanel(name) {
    panel = name;
    for (const b of document.querySelectorAll('#tabs .tab')) {
      b.classList.toggle('selected', b.dataset.panel === name);
    }
    $('panel-console').classList.toggle('hidden', name !== 'console');
    $('panel-network').classList.toggle('hidden', name !== 'network');
    if (name === 'console') {
      consoleDirty = true;
      $('console-input').focus();
    } else {
      networkDirty = true;
    }
    schedule();
  }
  for (const b of document.querySelectorAll('#tabs .tab')) {
    b.addEventListener('click', () => showPanel(b.dataset.panel));
  }

  // ------------------------------------------------------------ values

  function valueSpan(o) {
    if (!o) return el('span', 'v-undefined', 'undefined');
    switch (o.type) {
      case 'string':
        return el('span', 'v-string', JSON.stringify(clip(o.value, MAX_TEXT)));
      case 'number':
        return el('span', 'v-number', o.unserializableValue || String(o.value));
      case 'boolean':
        return el('span', 'v-boolean', String(o.value));
      case 'bigint':
        return el('span', 'v-bigint', o.unserializableValue || o.description);
      case 'undefined':
        return el('span', 'v-undefined', 'undefined');
      case 'symbol':
        return el('span', 'v-string', o.description);
      case 'function':
        return objectView(o, el('span', 'v-fn', clip(o.description || 'function', 200)));
      case 'object':
        if (o.subtype === 'null') return el('span', 'v-null', 'null');
        return objectView(o, summary(o));
      default:
        return el('span', '', o.description || String(o.value));
    }
  }

  // A one-line summary of an object (its preview, or its description).
  function summary(o) {
    const s = el('span');
    if (o.subtype === 'node') {
      s.appendChild(el('span', 'v-node', o.description));
      return s;
    }
    const p = o.preview;
    if (!p || o.subtype === 'error' || o.subtype === 'regexp' || o.subtype === 'date') {
      s.appendChild(el('span', o.subtype === 'error' ? '' : 'v-key', clip(o.description || o.className || 'Object', 2000)));
      return s;
    }
    const array = o.subtype === 'array' || o.subtype === 'typedarray';
    const desc = o.description || o.className || 'Object';
    if (array || (desc !== 'Object' && desc)) s.appendChild(el('span', 'muted', desc + ' '));
    s.appendChild(document.createTextNode(array ? '[' : '{'));
    let first = true;
    const comma = () => {
      if (!first) s.appendChild(document.createTextNode(', '));
      first = false;
    };
    if (p.entries) {
      for (const e of p.entries) {
        comma();
        if (e.key) {
          s.appendChild(el('span', '', e.key.description));
          s.appendChild(document.createTextNode(' => '));
        }
        s.appendChild(el('span', '', e.value.description));
      }
    }
    for (const prop of p.properties || []) {
      comma();
      if (!array || !/^\d+$/.test(prop.name)) {
        s.appendChild(el('span', 'v-key', prop.name));
        s.appendChild(document.createTextNode(': '));
      }
      s.appendChild(previewValue(prop));
    }
    if (p.overflow) {
      comma();
      s.appendChild(document.createTextNode('…'));
    }
    s.appendChild(document.createTextNode(array ? ']' : '}'));
    return s;
  }

  function previewValue(p) {
    switch (p.type) {
      case 'string': return el('span', 'v-string', JSON.stringify(clip(p.value, 100)));
      case 'number': case 'boolean': case 'bigint': return el('span', 'v-number', p.value);
      case 'undefined': return el('span', 'v-undefined', 'undefined');
      case 'accessor': return el('span', 'muted', '(...)');
      case 'object':
        if (p.subtype === 'null') return el('span', 'v-null', 'null');
        if (p.subtype === 'node') return el('span', 'v-node', p.value);
        return el('span', '', p.value);
      default: return el('span', '', p.value);
    }
  }

  // An expandable object: clicking the head lists its properties
  // (Runtime.getProperties, fetched once).
  function objectView(o, head) {
    if (!o.objectId) return head;
    const box = el('span', 'obj');
    const h = el('span', 'head');
    h.appendChild(head);
    const props = el('div', 'props');
    box.appendChild(h);
    box.appendChild(props);
    let loaded = false;
    h.addEventListener('click', (e) => {
      e.stopPropagation();
      box.classList.toggle('open');
      if (loaded || !box.classList.contains('open')) return;
      loaded = true;
      props.appendChild(el('div', 'muted', 'Loading…'));
      send('Runtime.getProperties', {
        objectId: o.objectId, ownProperties: true, generatePreview: true,
      }).then((r) => {
        props.textContent = '';
        const list = (r.result || []).concat(r.internalProperties || []);
        if (!list.length) props.appendChild(el('div', 'muted', 'No properties'));
        for (const p of list) {
          const row = el('div', 'prop');
          row.appendChild(el('span', 'v-key', p.name));
          row.appendChild(document.createTextNode(': '));
          if (p.value) row.appendChild(valueSpan(p.value));
          else if (p.get || p.set) row.appendChild(el('span', 'muted', '(...)'));
          else row.appendChild(el('span', 'v-undefined', 'undefined'));
          props.appendChild(row);
        }
      }, (err) => {
        props.textContent = '';
        props.appendChild(el('div', 'muted', String(err.message)));
      });
    });
    return box;
  }

  // ------------------------------------------------------------ console

  const LEVELS = { verbose: 0, info: 1, warning: 2, error: 3 };
  let messages = [];        // {level, kind, args|text, source, count, node}
  let consoleDirty = false; // the whole list must be rebuilt
  let appended = [];        // messages added since the last render
  let groupDepth = 0;
  let filterText = '';
  let filterLevel = 'info';
  let preserveConsole = false;
  let hiddenCount = 0;
  let stickBottom = false;   // scroll to the end at the next render

  function levelOf(type) {
    switch (type) {
      case 'warning': return 'warning';
      case 'error': case 'assert': return 'error';
      case 'debug': return 'verbose';
      default: return 'info';
    }
  }

  function sourceOf(stack, url, line) {
    let f = stack && stack.callFrames && stack.callFrames[0];
    if (f && f.url) return { url: f.url, line: f.lineNumber + 1 };
    if (url) return { url: url, line: (line || 0) + 1 };
    return null;
  }

  function addMessage(m) {
    const last = messages[messages.length - 1];
    if (last && !m.args && !last.args && last.text === m.text && last.level === m.level &&
        last.kind === m.kind && sameSource(last.source, m.source)) {
      last.count++;
      if (last.node && last.node.parentNode) updateCount(last);
      return;
    }
    m.count = 1;
    m.depth = groupDepth;
    messages.push(m);
    appended.push(m);
    if (messages.length > MAX_CONSOLE) {
      const gone = messages.splice(0, messages.length - MAX_CONSOLE);
      const ids = [];
      for (const g of gone) {
        g.dropped = true;
        if (g.node && g.node.parentNode) g.node.parentNode.removeChild(g.node);
        for (const a of g.args || []) if (a.objectId) ids.push(a.objectId);
      }
      for (const id of ids) send('Runtime.releaseObject', { objectId: id }).catch(() => {});
    }
  }

  function sameSource(a, b) {
    return (!a && !b) || (a && b && a.url === b.url && a.line === b.line);
  }

  function updateCount(m) {
    let c = m.node.querySelector('.count');
    if (!c) {
      c = el('span', 'count');
      m.node.insertBefore(c, m.node.firstChild);
    }
    c.textContent = String(m.count);
  }

  function visible(m) {
    if (m.kind === 'command' || m.kind === 'result' || m.kind === 'nav') return true;
    if (filterLevel !== 'all' && LEVELS[m.level] < LEVELS[filterLevel]) return false;
    if (filterText) {
      const t = (m.plain || '') + ' ' + (m.source ? m.source.url : '');
      if (t.toLowerCase().indexOf(filterText) < 0) return false;
    }
    return true;
  }

  function messageNode(m) {
    const row = el('div', 'msg ' + m.level + (m.kind ? ' ' + m.kind : ''));
    if (m.depth) row.style.paddingLeft = (22 + m.depth * 14) + 'px';
    if (m.count > 1) {
      const c = el('span', 'count', String(m.count));
      row.appendChild(c);
    }
    const text = el('div', 'text');
    if (m.args) {
      let args = m.args;
      // console.log('%s …', …): the first string is the format.
      if (args.length && args[0].type === 'string' && args.length > 1 && /%[sdifoOc]/.test(args[0].value)) {
        const parts = format(args);
        for (const p of parts) text.appendChild(p);
      } else {
        for (const a of args) {
          if (a.type === 'string') text.appendChild(el('span', '', clip(a.value, MAX_TEXT)));
          else text.appendChild(valueSpan(a));
          text.appendChild(document.createTextNode(' '));
        }
      }
    } else if (m.value) {
      text.appendChild(valueSpan(m.value));
    } else {
      text.appendChild(document.createTextNode(clip(m.text || '', MAX_TEXT)));
    }
    if (m.stack) text.appendChild(el('div', 'stack', m.stack));
    row.appendChild(text);
    if (m.source) {
      const src = el('span', 'src', fileOf(m.source.url) + ':' + m.source.line);
      src.title = m.source.url + ':' + m.source.line;
      row.appendChild(src);
    }
    m.node = row;
    return row;
  }

  function format(args) {
    const out = [];
    const fmt = args[0].value;
    let i = 1;
    let buf = '';
    for (let k = 0; k < fmt.length; k++) {
      const c = fmt[k];
      if (c === '%' && k + 1 < fmt.length) {
        const d = fmt[k + 1];
        if (d === '%') { buf += '%'; k++; continue; }
        if ('sdifoOc'.indexOf(d) >= 0) {
          k++;
          if (d === 'c') { i++; continue; }
          if (buf) { out.push(document.createTextNode(buf)); buf = ''; }
          const a = args[i++];
          if (!a) { buf += '%' + d; continue; }
          if (d === 's' && a.type === 'string') out.push(el('span', '', clip(a.value, MAX_TEXT)));
          else if ((d === 'd' || d === 'i') && a.type === 'number') out.push(el('span', 'v-number', String(Math.trunc(a.value))));
          else out.push(valueSpan(a));
          continue;
        }
      }
      buf += c;
    }
    if (buf) out.push(document.createTextNode(buf));
    for (; i < args.length; i++) {
      out.push(document.createTextNode(' '));
      out.push(args[i].type === 'string' ? el('span', '', clip(args[i].value, MAX_TEXT)) : valueSpan(args[i]));
    }
    return out;
  }

  function plainText(args) {
    let s = '';
    for (const a of args || []) {
      s += ' ' + (a.type === 'string' ? a.value : (a.description || (a.value === undefined ? a.type : String(a.value))));
    }
    return s.slice(1);
  }

  function renderConsole() {
    if (panel !== 'console') return;
    const list = $('console-list');
    const scroller = $('console-scroll');
    const atBottom = stickBottom ||
      scroller.scrollTop + scroller.clientHeight >= scroller.scrollHeight - 30;
    stickBottom = false;
    if (consoleDirty) {
      consoleDirty = false;
      appended = [];
      list.textContent = '';
      hiddenCount = 0;
      const frag = document.createDocumentFragment();
      for (const m of messages) {
        if (visible(m)) frag.appendChild(messageNode(m));
        else { m.node = null; hiddenCount++; }
      }
      list.appendChild(frag);
    } else if (appended.length) {
      const frag = document.createDocumentFragment();
      for (const m of appended) {
        if (m.dropped) continue;
        if (visible(m)) frag.appendChild(messageNode(m));
        else hiddenCount++;
      }
      appended = [];
      list.appendChild(frag);
    }
    const n = messages.length;
    $('console-count').textContent = hiddenCount ? hiddenCount + ' hidden' : (n ? n + (n === 1 ? ' message' : ' messages') : '');
    if (atBottom) scroller.scrollTop = scroller.scrollHeight;
  }

  function clearConsole(note) {
    const ids = [];
    for (const m of messages) for (const a of m.args || []) if (a.objectId) ids.push(a.objectId);
    messages = [];
    appended = [];
    groupDepth = 0;
    consoleDirty = true;
    if (ids.length) send('Runtime.releaseObjectGroup', { objectGroup: 'console' }).catch(() => {});
    if (note) addMessage({ level: 'info', kind: 'nav', text: note, plain: note });
    schedule();
  }

  handlers['Runtime.consoleAPICalled'] = (p) => {
    const type = p.type;
    if (type === 'clear') {
      clearConsole('Console was cleared');
      return;
    }
    if (type === 'endGroup') {
      groupDepth = Math.max(0, groupDepth - 1);
      return;
    }
    const m = {
      level: levelOf(type),
      kind: type === 'startGroup' || type === 'startGroupCollapsed' ? 'group' : '',
      args: p.args || [],
      source: sourceOf(p.stackTrace),
    };
    if (type === 'trace' && p.stackTrace) m.stack = stackText(p.stackTrace);
    m.plain = plainText(m.args);
    // Plain strings need no object handles: they merge when repeated.
    if (m.args.every((a) => a.type === 'string' || a.type === 'number' || a.type === 'boolean')) {
      m.text = m.plain;
      if (m.args.length === 1 && m.args[0].type === 'string') m.args = null;
      else if (m.args.every((a) => a.type === 'string')) m.args = null;
    }
    addMessage(m);
    if (m.kind === 'group') groupDepth++;
  };

  function stackText(st) {
    return (st.callFrames || []).map((f) =>
      '    at ' + (f.functionName || '(anonymous)') + ' (' + f.url + ':' + (f.lineNumber + 1) + ':' + (f.columnNumber + 1) + ')'
    ).join('\n');
  }

  handlers['Runtime.exceptionThrown'] = (p) => {
    const d = p.exceptionDetails || {};
    const ex = d.exception;
    let text = d.text || 'Uncaught';
    let desc = ex ? (ex.description || (ex.value !== undefined ? String(ex.value) : '')) : '';
    const m = {
      level: 'error',
      kind: '',
      text: desc ? text + ' ' + desc : text,
      source: sourceOf(d.stackTrace, d.url, d.lineNumber),
    };
    if (d.stackTrace && desc.indexOf('\n') < 0) m.stack = stackText(d.stackTrace);
    m.plain = m.text;
    addMessage(m);
  };

  handlers['Log.entryAdded'] = (p) => {
    const e = p.entry || {};
    const level = e.level === 'verbose' ? 'verbose' : e.level === 'warning' ? 'warning' : e.level === 'error' ? 'error' : 'info';
    const m = { level: level, kind: '', text: e.text, plain: e.text, source: e.url ? { url: e.url, line: (e.lineNumber || 0) + 1 } : null };
    addMessage(m);
  };

  handlers['Rustomium.eventsDropped'] = (p) => {
    const text = p.count + ' events were dropped (too many at once)';
    addMessage({ level: 'warning', kind: 'nav', text: text, plain: text });
  };

  handlers['Runtime.executionContextsCleared'] = () => {
    if (!preserveConsole) clearConsole();
  };

  // The input line.
  const input = $('console-input');
  const history = [];
  let historyPos = 0;
  let draft = '';

  function fit() {
    input.style.height = 'auto';
    const lines = input.value.split('\n').length;
    input.style.height = Math.min(lines, 12) * 16 + 2 + 'px';
  }

  function evaluate(expression) {
    if (!expression.trim()) return;
    if (history[history.length - 1] !== expression) history.push(expression);
    if (history.length > 200) history.shift();
    historyPos = history.length;
    addMessage({ level: 'info', kind: 'command', text: expression, plain: expression });
    schedule();
    send('Runtime.evaluate', {
      expression: expression,
      objectGroup: 'console',
      includeCommandLineAPI: true,
      generatePreview: true,
      userGesture: true,
      replMode: true,
      awaitPromise: false,
    }).then((r) => {
      if (r.exceptionDetails) {
        const d = r.exceptionDetails;
        const ex = d.exception;
        const desc = ex ? (ex.description || String(ex.value)) : d.text;
        addMessage({ level: 'error', kind: 'result', text: 'Uncaught ' + desc, plain: desc });
      } else {
        addMessage({ level: 'info', kind: 'result', value: r.result, args: r.result && r.result.objectId ? [r.result] : null, plain: plainText([r.result]) });
      }
      schedule();
    }, (err) => {
      addMessage({ level: 'error', kind: 'result', text: String(err.message), plain: String(err.message) });
      schedule();
    });
  }

  input.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && !e.shiftKey) {
      e.preventDefault();
      const v = input.value;
      input.value = '';
      fit();
      stickBottom = true;
      evaluate(v);
      return;
    }
    if (e.key === 'ArrowUp' || e.key === 'ArrowDown') {
      const v = input.value;
      const pos = typeof input.selectionStart === 'number' ? input.selectionStart : 0;
      const firstLine = v.indexOf('\n') < 0 || pos <= v.indexOf('\n');
      const lastLine = v.lastIndexOf('\n') < pos;
      if (e.key === 'ArrowUp' && firstLine && historyPos > 0) {
        if (historyPos === history.length) draft = v;
        historyPos--;
        input.value = history[historyPos];
        e.preventDefault();
        fit();
      } else if (e.key === 'ArrowDown' && lastLine && historyPos < history.length) {
        historyPos++;
        input.value = historyPos === history.length ? draft : history[historyPos];
        e.preventDefault();
        fit();
      }
      return;
    }
    if (e.key === 'l' && e.ctrlKey) {
      e.preventDefault();
      clearConsole();
    }
  });
  input.addEventListener('input', fit);
  $('console-scroll').addEventListener('click', (e) => {
    // Clicks on the empty area focus the input (not when selecting text).
    if (e.target === $('console-scroll') || e.target === $('console-prompt')) input.focus();
  });
  $('console-clear').addEventListener('click', () => clearConsole());
  $('console-filter').addEventListener('input', (e) => {
    filterText = String(e.target.value).toLowerCase();
    consoleDirty = true;
    schedule();
  });
  $('console-level').addEventListener('change', (e) => {
    filterLevel = e.target.value;
    consoleDirty = true;
    schedule();
  });
  $('console-preserve').addEventListener('change', (e) => { preserveConsole = e.target.checked; });

  // ------------------------------------------------------------ network

  let requests = [];          // in order of start
  const byId = new Map();
  let networkDirty = false;
  let netFilter = '';
  let netType = 'all';
  let preserveNetwork = false;
  let selected = null;
  let detailTab = 'headers';
  let shown = [];             // the filtered list (rebuilt when dirty)
  let shownStale = true;
  let firstTime = 0;
  let lastTime = 0;
  let bodyCache = null;       // {id, body, base64, error}

  function typeOf(resourceType) {
    switch (resourceType) {
      case 'Document': return 'Doc';
      case 'Stylesheet': return 'CSS';
      case 'Script': return 'JS';
      case 'Image': return 'Img';
      case 'Font': return 'Font';
      case 'Media': return 'Media';
      case 'Fetch': case 'XHR': return 'Fetch/XHR';
      default: return 'Other';
    }
  }

  function addRequest(r) {
    requests.push(r);
    byId.set(r.id, r);
    if (requests.length > MAX_REQUESTS) {
      const gone = requests.splice(0, requests.length - MAX_REQUESTS);
      for (const g of gone) byId.delete(g.id);
      if (selected && !byId.has(selected.id)) select(null);
    }
    shownStale = true;
  }

  handlers['Network.requestWillBeSent'] = (p) => {
    const old = byId.get(p.requestId);
    if (old && p.redirectResponse) {
      // A redirect hop: the old entry ends with the redirect response, the
      // request continues under a new entry (as Chrome shows it).
      old.status = p.redirectResponse.status;
      old.statusText = p.redirectResponse.statusText;
      old.end = p.timestamp;
      old.finished = true;
      old.id = p.requestId + ':redirect:' + p.timestamp;
      byId.delete(p.requestId);
      byId.set(old.id, old);
    }
    const r = {
      id: p.requestId,
      url: p.request.url,
      method: p.request.method,
      requestHeaders: p.request.headers || {},
      postData: p.request.postData,
      type: typeOf(p.type),
      resourceType: p.type || 'Other',
      initiator: p.initiator && p.initiator.type,
      documentURL: p.documentURL,
      start: p.timestamp,
      wall: p.wallTime,
      status: 0,
      finished: false,
    };
    if (!firstTime || r.start < firstTime) firstTime = r.start;
    lastTime = Math.max(lastTime, r.start);
    addRequest(r);
    networkDirty = true;
  };

  handlers['Network.responseReceived'] = (p) => {
    const r = byId.get(p.requestId);
    if (!r) return;
    const res = p.response || {};
    r.status = res.status;
    r.statusText = res.statusText;
    r.responseHeaders = res.headers || {};
    r.mime = res.mimeType;
    r.protocol = res.protocol;
    r.remote = res.remoteIPAddress ? res.remoteIPAddress + ':' + res.remotePort : '';
    r.fromCache = res.fromDiskCache;
    r.responseAt = p.timestamp;
    r.finalUrl = res.url;
    lastTime = Math.max(lastTime, p.timestamp);
    if (r === selected) detailDirty = true;
    networkDirty = true;
  };

  handlers['Network.loadingFinished'] = (p) => {
    const r = byId.get(p.requestId);
    if (!r) return;
    r.finished = true;
    r.end = p.timestamp;
    r.size = p.encodedDataLength;
    lastTime = Math.max(lastTime, p.timestamp);
    if (r === selected) detailDirty = true;
    networkDirty = true;
  };

  handlers['Network.loadingFailed'] = (p) => {
    const r = byId.get(p.requestId);
    if (!r) return;
    r.finished = true;
    r.failed = true;
    r.canceled = p.canceled;
    r.error = p.errorText;
    r.end = p.timestamp;
    lastTime = Math.max(lastTime, p.timestamp);
    if (r === selected) detailDirty = true;
    networkDirty = true;
  };

  handlers['Page.frameNavigated'] = (p) => {
    const f = p.frame || {};
    if (f.parentId) return;
    if (preserveConsole) {
      addMessage({ level: 'info', kind: 'nav', text: 'Navigated to ' + f.url, plain: '' });
    }
    if (!preserveNetwork) {
      // Keep the request of the new document and what followed it.
      let keep = 0;
      for (let i = requests.length - 1; i >= 0; i--) {
        const r = requests[i];
        if (r.resourceType === 'Document' && (r.url === f.url || r.finalUrl === f.url)) { keep = i; break; }
      }
      const gone = requests.splice(0, keep);
      for (const g of gone) byId.delete(g.id);
      if (selected && !byId.has(selected.id)) select(null);
      firstTime = requests.length ? requests[0].start : 0;
      shownStale = true;
      networkDirty = true;
    }
    $('target').textContent = f.url || '';
    document.title = 'DevTools - ' + (f.url || '');
    schedule();
  };

  function matches(r) {
    if (netType !== 'all' && r.type !== netType) return false;
    if (netFilter && r.url.toLowerCase().indexOf(netFilter) < 0) return false;
    return true;
  }

  function size(n) {
    if (n === undefined || n === null) return '';
    if (n < 1024) return n + ' B';
    if (n < 1024 * 1024) return (n / 1024).toFixed(1) + ' kB';
    return (n / 1048576).toFixed(1) + ' MB';
  }

  function ms(seconds) {
    const v = seconds * 1000;
    if (v < 1000) return Math.round(v) + ' ms';
    return (v / 1000).toFixed(2) + ' s';
  }

  function statusText(r) {
    if (r.failed) return r.canceled ? '(canceled)' : '(failed)';
    if (!r.status) return '(pending)';
    return String(r.status);
  }

  function rowNode(r) {
    const row = el('div', 'net-row' + (r === selected ? ' selected' : '') +
      (r.failed || r.status >= 400 ? ' failed' : '') + (!r.finished ? ' pending' : ''));
    const name = el('span', 'c-name', nameOf(r.url));
    name.title = r.url;
    row.appendChild(name);
    const st = el('span', 'c-status', statusText(r));
    if (r.error) st.title = r.error;
    row.appendChild(st);
    row.appendChild(el('span', 'c-type', r.type === 'Fetch/XHR' ? 'fetch' : r.resourceType.toLowerCase()));
    row.appendChild(el('span', 'c-size', r.fromCache ? '(disk cache)' : r.finished && !r.failed ? size(r.size) : ''));
    row.appendChild(el('span', 'c-time', r.end ? ms(r.end - r.start) : ''));
    const fall = el('span', 'c-fall');
    const span = Math.max(lastTime - firstTime, 0.001);
    const bar = el('div', 'bar');
    const end = r.end || lastTime;
    bar.style.left = ((r.start - firstTime) / span * 100).toFixed(2) + '%';
    bar.style.width = Math.max((end - r.start) / span * 100, 0.3).toFixed(2) + '%';
    if (r.responseAt && end > r.start) {
      const w = el('div', 'wait');
      w.style.width = ((r.responseAt - r.start) / (end - r.start) * 100).toFixed(1) + '%';
      bar.appendChild(w);
    }
    fall.appendChild(bar);
    row.appendChild(fall);
    row.addEventListener('click', () => select(r));
    return row;
  }

  let lastRange = '';
  function renderNetwork() {
    if (panel !== 'network') return;
    if (!networkDirty && !detailDirty) return;
    if (shownStale) {
      shown = requests.filter(matches);
      shownStale = false;
    }
    const scroller = $('network-scroll');
    const total = shown.length;
    const view = scroller.clientHeight || 400;
    const atBottom = scroller.scrollTop + view >= total * ROW - ROW * 2 && !selected;
    let first = Math.max(0, Math.floor(scroller.scrollTop / ROW) - 10);
    let count = Math.ceil(view / ROW) + 20;
    if (atBottom && networkDirty) first = Math.max(0, total - count + 10);
    const last = Math.min(total, first + count);
    if (networkDirty) {
      networkDirty = false;
      $('network-top').style.height = first * ROW + 'px';
      $('network-bottom').style.height = Math.max(0, total - last) * ROW + 'px';
      const rows = $('network-rows');
      rows.textContent = '';
      const frag = document.createDocumentFragment();
      for (let i = first; i < last; i++) frag.appendChild(rowNode(shown[i]));
      rows.appendChild(frag);
      lastRange = first + ':' + last;
      if (atBottom) scroller.scrollTop = total * ROW;
      $('network-empty').classList.toggle('hidden', requests.length > 0);
      let bytes = 0;
      for (const r of requests) bytes += r.size || 0;
      const fin = requests.length ? ' · ' + ms(lastTime - firstTime) : '';
      $('network-summary').textContent = requests.length
        ? (total !== requests.length ? total + ' / ' : '') + requests.length + (requests.length === 1 ? ' request' : ' requests') + ' · ' + size(bytes) + ' transferred' + fin
        : '';
    }
    if (detailDirty) renderDetail();
  }

  $('network-scroll').addEventListener('scroll', () => {
    const s = $('network-scroll');
    const first = Math.max(0, Math.floor(s.scrollTop / ROW) - 10);
    const count = Math.ceil((s.clientHeight || 400) / ROW) + 20;
    const range = first + ':' + Math.min(shown.length, first + count);
    if (range !== lastRange) {
      networkDirty = true;
      renderNetworkSoon();
    }
  });
  let scrollTimer = 0;
  function renderNetworkSoon() {
    if (scrollTimer) return;
    scrollTimer = setTimeout(() => { scrollTimer = 0; renderNetwork(); }, 16);
  }

  // Details of the selected request.
  let detailDirty = false;
  function select(r) {
    selected = r;
    $('network-detail').classList.toggle('hidden', !r);
    $('network-left').classList.toggle('narrow', !!r);
    bodyCache = null;
    detailDirty = !!r;
    networkDirty = true;
    schedule();
  }
  $('detail-close').addEventListener('click', () => select(null));
  for (const b of document.querySelectorAll('#network-detail .dtab')) {
    b.addEventListener('click', () => {
      detailTab = b.dataset.dtab;
      for (const o of document.querySelectorAll('#network-detail .dtab')) o.classList.toggle('selected', o === b);
      detailDirty = true;
      renderDetail();
    });
  }

  function headerRows(parent, obj) {
    const names = Object.keys(obj || {}).sort();
    if (!names.length) parent.appendChild(el('div', 'muted', 'None'));
    for (const n of names) {
      const row = el('div', 'hdr');
      row.appendChild(el('span', 'n', n));
      row.appendChild(el('span', 'v', String(obj[n])));
      parent.appendChild(row);
    }
  }

  function section(parent, title) {
    const s = el('div', 'section');
    const t = el('div', 'title', title);
    const body = el('div');
    t.addEventListener('click', () => body.classList.toggle('hidden'));
    s.appendChild(t);
    s.appendChild(body);
    parent.appendChild(s);
    return body;
  }

  function renderDetail() {
    detailDirty = false;
    const box = $('detail-content');
    const r = selected;
    if (!r) return;
    const keep = box.scrollTop;
    box.textContent = '';
    if (detailTab === 'headers') {
      const g = section(box, 'General');
      headerRows(g, {
        'Request URL': r.url,
        'Request Method': r.method,
        'Status Code': r.failed ? (r.error || 'failed') : r.status ? r.status + ' ' + (r.statusText || '') + (r.fromCache ? ' (from disk cache)' : '') : '(pending)',
        'Remote Address': r.remote || '',
        'Protocol': r.protocol || '',
        'Type': r.resourceType,
      });
      if (r.responseHeaders) headerRows(section(box, 'Response Headers'), r.responseHeaders);
      const sent = section(box, 'Request Headers');
      // A response from the HTTP cache sent no request: only the page's
      // own headers are known (Chrome's "provisional headers").
      if (r.fromCache) sent.appendChild(el('div', 'muted', 'Served from the disk cache: no request was sent; only the headers the page set are shown.'));
      headerRows(sent, r.requestHeaders);
      if (r.postData) {
        const p = section(box, 'Request Payload');
        p.appendChild(el('pre', 'body', clip(r.postData, MAX_BODY_SHOWN)));
      }
      box.scrollTop = keep;
    } else if (detailTab === 'response') {
      renderBody(box, r);
    } else {
      renderTiming(box, r);
    }
  }

  function renderBody(box, r) {
    if (!r.finished) {
      box.appendChild(el('div', 'muted', 'The request is not finished yet.'));
      return;
    }
    if (r.failed) {
      box.appendChild(el('div', 'muted', 'No response: ' + (r.error || 'failed')));
      return;
    }
    if (!bodyCache || bodyCache.id !== r.id) {
      bodyCache = { id: r.id, loading: true };
      const id = r.id;
      send('Network.getResponseBody', { requestId: r.id }).then((b) => {
        if (!bodyCache || bodyCache.id !== id) return;
        bodyCache = { id: id, body: b.body, base64: b.base64Encoded };
        if (selected && selected.id === id && detailTab === 'response') renderDetail();
      }, (err) => {
        if (!bodyCache || bodyCache.id !== id) return;
        bodyCache = { id: id, error: String(err.message) };
        if (selected && selected.id === id && detailTab === 'response') renderDetail();
      });
    }
    if (bodyCache.loading) {
      box.appendChild(el('div', 'muted', 'Loading…'));
      return;
    }
    if (bodyCache.error) {
      box.appendChild(el('div', 'muted', bodyCache.error));
      return;
    }
    const mime = r.mime || '';
    if (bodyCache.base64) {
      if (/^image\//.test(mime) && mime !== 'image/svg+xml') {
        const img = el('img', 'preview');
        img.src = 'data:' + mime + ';base64,' + bodyCache.body;
        box.appendChild(img);
        box.appendChild(el('div', 'muted', mime + ' · ' + size(Math.floor(bodyCache.body.length * 3 / 4))));
      } else {
        box.appendChild(el('div', 'muted', 'Binary data (' + (mime || 'unknown type') + ', ' + size(Math.floor(bodyCache.body.length * 3 / 4)) + ')'));
      }
      return;
    }
    let text = bodyCache.body || '';
    if (/json/.test(mime) || /^\s*[{[]/.test(text) && r.type === 'Fetch/XHR') {
      try { text = JSON.stringify(JSON.parse(text), null, 2); } catch (e) { /* as is */ }
    }
    if (!text) {
      box.appendChild(el('div', 'muted', 'This request has no response data.'));
      return;
    }
    box.appendChild(el('pre', 'body', clip(text, MAX_BODY_SHOWN)));
    if (/^image\/svg/.test(mime)) {
      const img = el('img', 'preview');
      img.src = 'data:image/svg+xml;charset=utf-8,' + encodeURIComponent(text);
      box.insertBefore(img, box.firstChild);
    }
  }

  function renderTiming(box, r) {
    const end = r.end || lastTime;
    const total = Math.max(end - r.start, 0.0001);
    const rows = [];
    if (r.responseAt) {
      rows.push(['Waiting for server', r.start, r.responseAt, 'wait']);
      rows.push(['Content download', r.responseAt, end, '']);
    } else {
      rows.push([r.finished ? 'Total' : 'Pending', r.start, end, '']);
    }
    const s = section(box, 'Timing');
    s.appendChild(el('div', 'muted', 'Started at ' + new Date((r.wall || 0) * 1000).toLocaleTimeString() + (r.fromCache ? ' · served from the disk cache' : '')));
    for (const [name, a, b, cls] of rows) {
      const row = el('div', 'timing-row');
      row.appendChild(el('span', 'n', name));
      const track = el('span', 'track');
      const bar = el('div', 'bar');
      bar.style.left = ((a - r.start) / total * 100).toFixed(2) + '%';
      bar.style.width = Math.max((b - a) / total * 100, 0.5).toFixed(2) + '%';
      if (cls) bar.style.background = 'var(--fall-wait)';
      track.appendChild(bar);
      row.appendChild(track);
      row.appendChild(el('span', 'ms', ms(b - a)));
      s.appendChild(row);
    }
    const t = el('div', 'timing-row');
    t.appendChild(el('span', 'n', 'Total'));
    t.appendChild(el('span', 'track'));
    t.appendChild(el('span', 'ms', ms(total)));
    s.appendChild(t);
  }

  function clearNetwork() {
    requests = [];
    byId.clear();
    firstTime = lastTime = 0;
    shownStale = true;
    networkDirty = true;
    select(null);
  }

  $('network-clear').addEventListener('click', clearNetwork);
  $('network-filter').addEventListener('input', (e) => {
    netFilter = String(e.target.value).toLowerCase();
    shownStale = true;
    networkDirty = true;
    schedule();
  });
  for (const b of document.querySelectorAll('#network-types .type')) {
    b.addEventListener('click', () => {
      netType = b.dataset.type;
      for (const o of document.querySelectorAll('#network-types .type')) o.classList.toggle('selected', o === b);
      shownStale = true;
      networkDirty = true;
      schedule();
    });
  }
  $('network-preserve').addEventListener('change', (e) => { preserveNetwork = e.target.checked; });
  $('network-nocache').addEventListener('change', (e) => {
    send('Network.setCacheDisabled', { cacheDisabled: !!e.target.checked }).catch(() => {});
  });
  $('network-reload').addEventListener('click', () => {
    send('Page.reload', { ignoreCache: false }).catch(() => {});
  });

  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && selected) select(null);
  });

  // ------------------------------------------------------------ start

  // For tests and debugging (`rustomium://devtools` driven over CDP).
  window.__devtools = {
    messages: () => messages.map((m) => ({ level: m.level, kind: m.kind, text: m.text || m.plain || '', source: m.source, count: m.count })),
    requests: () => requests.map((r) => ({
      id: r.id, url: r.url, method: r.method, status: r.status, type: r.type,
      finished: r.finished, failed: !!r.failed, size: r.size,
      requestHeaders: r.requestHeaders, responseHeaders: r.responseHeaders || null,
    })),
    body: (id) => send('Network.getResponseBody', { requestId: id }),
    send: send,
    evaluate: (expression) => { input.value = expression; evaluate(expression); input.value = ''; },
    show: showPanel,
    select: (id) => select(byId.get(id) || null),
    detail: (tab) => { detailTab = tab; detailDirty = true; renderDetail(); },
    render: () => { consoleDirty = true; networkDirty = true; renderConsole(); renderNetwork(); },
  };

  if (!bridge) {
    addMessage({ level: 'error', kind: '', text: 'The developer tools only work in their own window (press F12 on a page).', plain: '' });
    schedule();
    return;
  }
  Promise.all([
    send('Runtime.enable'),
    send('Log.enable'),
    send('Page.enable'),
    send('Network.enable'),
  ]).catch(() => {});
  const tab = /[?&]tab=(\d+)/.exec(location.search);
  $('target').textContent = tab ? 'Tab ' + tab[1] : '';
  input.focus();
  schedule();
})();
