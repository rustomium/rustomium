// Credential Management (https://w3c.github.io/webappsec-credential-management/):
// navigator.credentials, Credential, PasswordCredential, FederatedCredential;
// and Web Authentication (https://w3c.github.io/webauthn/):
// PublicKeyCredential and the authenticator responses. Windows, secure
// contexts only.
//
// The options are converted and checked here as the specs say (the errors
// pages see come from here); ceremonies then go to the browser, which
// checks the caller and the relying party ID again, builds the client data
// and talks to the authenticators. Password credentials are handed to the
// password manager (store()); get() offers none (there is no account
// chooser), and federated sign-in is not supported (FedCM).
(function (N) {
  'use strict';
  const G = globalThis;
  if (!G.Navigator || !N.secure()) return;
  const S = new WeakMap();
  const TOKEN = {};
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const tag = (C, name) => Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
  const fail = (name, msg) => (name === 'TypeError' ? new TypeError(msg) : new DOMException(msg, name));
  const slot = (o, kind) => {
    const s = o !== null && typeof o === 'object' ? S.get(o) : undefined;
    if (!s || (kind && !s.kinds.includes(kind))) throw new TypeError('Illegal invocation');
    return s;
  };
  const getters = (C, kind, names) => {
    for (const [name, get] of Object.entries(names)) {
      const fn = { [name]() { return get(slot(this, kind)); } }[name];
      Object.defineProperty(fn, 'name', { value: `get ${name}` });
      Object.defineProperty(C.prototype, name, { get: fn, enumerable: true, configurable: true });
    }
  };
  const methods = (target, fns) => {
    for (const [name, fn] of Object.entries(fns)) {
      Object.defineProperty(target, name, { value: fn, writable: true, enumerable: true, configurable: true });
    }
  };
  const isObject = (v) => v !== null && (typeof v === 'object' || typeof v === 'function');
  const dict = (v, what) => {
    if (v === undefined || v === null) return {};
    if (!isObject(v)) throw new TypeError(`Failed to read the '${what}' property: The provided value is not of type 'Object'.`);
    return v;
  };
  const required = (o, key, what) => {
    const v = o[key];
    if (v === undefined) throw new TypeError(`Failed to read the '${key}' property from '${what}': Required member is undefined.`);
    return v;
  };
  const str = (v) => {
    if (typeof v === 'symbol') throw new TypeError('Cannot convert a Symbol value to a string');
    return String(v);
  };
  const optStr = (v) => (v === undefined ? undefined : str(v));
  const ulong = (v) => {
    const n = Number(v);
    if (!Number.isFinite(n)) return 0;
    const t = Math.trunc(n) % 4294967296;
    return t < 0 ? t + 4294967296 : t;
  };
  const long = (v) => {
    const t = ulong(v);
    return t >= 2147483648 ? t - 4294967296 : t;
  };
  const sequence = (v, what, each) => {
    if (v === undefined) return undefined;
    if (!isObject(v) || typeof v[Symbol.iterator] !== 'function') {
      throw new TypeError(`Failed to read the '${what}' property: The provided value cannot be converted to a sequence.`);
    }
    const out = [];
    for (const x of v) out.push(each(x));
    return out;
  };
  // A BufferSource (not backed by a SharedArrayBuffer): a copy of its bytes.
  const abByteLength = Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'byteLength').get;
  const isArrayBuffer = (v) => {
    try { abByteLength.call(v); return true; } catch (e) { return false; }
  };
  const bytes = (v, what) => {
    if (ArrayBuffer.isView(v) && isArrayBuffer(v.buffer)) {
      return new Uint8Array(v.buffer.slice(v.byteOffset, v.byteOffset + v.byteLength));
    }
    if (isObject(v) && isArrayBuffer(v)) return new Uint8Array(v.slice(0));
    throw new TypeError(`Failed to read the '${what}' property: The provided value is not of type '(ArrayBuffer or ArrayBufferView)'.`);
  };
  const B64 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_';
  const b64 = (u8) => {
    let out = '';
    for (let i = 0; i < u8.length; i += 3) {
      const n = (u8[i] << 16) | ((u8[i + 1] || 0) << 8) | (u8[i + 2] || 0);
      const k = Math.min(3, u8.length - i) + 1;
      for (let j = 0; j < k; j++) out += B64[(n >> (18 - 6 * j)) & 63];
    }
    return out;
  };
  const unb64 = (s) => {
    s = String(s).replace(/=+$/, '');
    if (s.length % 4 === 1 || /[^A-Za-z0-9_-]/.test(s)) return null;
    const out = new Uint8Array(Math.floor(s.length * 3 / 4));
    let acc = 0; let bits = 0; let k = 0;
    for (const c of s) {
      acc = (acc << 6) | B64.indexOf(c);
      bits += 6;
      if (bits >= 8) { bits -= 8; out[k++] = (acc >> bits) & 255; }
    }
    return out;
  };
  const buffer = (u8) => u8.buffer.slice(u8.byteOffset, u8.byteOffset + u8.byteLength);
  const fromB64 = (s, what) => {
    const v = unb64(s);
    if (!v) throw new DOMException(`The '${what}' value is not valid base64url.`, 'EncodingError');
    return buffer(v);
  };
  const aborted = (signal) => signal !== undefined && signal.aborted;
  const notAllowed = () => new DOMException('The operation either timed out or was not allowed.', 'NotAllowedError');
  const securityError = (msg) => new DOMException(msg, 'SecurityError');
  // Settles on a later task, unless the signal aborts first.
  const pending = (signal, start, onAbort) => new Promise((resolve, reject) => {
    let done = false;
    const settle = (f) => (v) => { if (!done) { done = true; f(v); } };
    const res = settle(resolve);
    const rej = settle(reject);
    if (signal !== undefined) {
      signal.addEventListener('abort', () => {
        if (!done && onAbort) onAbort();
        rej(signal.reason);
      }, { once: true });
    }
    try { start(res, rej); } catch (e) { rej(e); }
  });
  const soon = (f) => setTimeout(f, 0);
  const signalOf = (o) => {
    const s = o.signal;
    if (s === undefined) return undefined;
    if (typeof G.AbortSignal !== 'function' || !(s instanceof G.AbortSignal)) {
      throw new TypeError("Failed to read the 'signal' property: Failed to convert value to 'AbortSignal'.");
    }
    return s;
  };
  const MEDIATIONS = ['silent', 'optional', 'conditional', 'required'];
  const mediationOf = (o) => {
    if (o.mediation === undefined) return 'optional';
    const m = str(o.mediation);
    if (!MEDIATIONS.includes(m)) throw new TypeError(`Failed to read the 'mediation' property: The provided value '${m}' is not a valid enum value of type CredentialMediationRequirement.`);
    return m;
  };

  // --------------------------------------------------------- Credential

  function Credential() { throw new TypeError('Illegal constructor'); }
  tag(Credential, 'Credential');
  getters(Credential, null, { id: (s) => s.id, type: (s) => s.type });
  methods(Credential, {
    isConditionalMediationAvailable() { return Promise.resolve(false); },
  });
  global('Credential', Credential);

  const urlOrEmpty = (v, what) => {
    if (v === undefined || v === '') return '';
    const s = str(v);
    try { return new URL(s, document.baseURI).href; } catch (e) {
      throw new TypeError(`'${s}' is not a valid ${what}.`);
    }
  };

  // ------------------------------------------------- PasswordCredential

  // https://w3c.github.io/webappsec-credential-management/#construct-passwordcredential-data
  const passwordFromData = (data) => {
    const id = str(data.id === undefined ? '' : data.id);
    const password = str(data.password === undefined ? '' : data.password);
    if (id === '') throw new TypeError("Failed to construct 'PasswordCredential': 'id' must not be empty.");
    if (password === '') throw new TypeError("Failed to construct 'PasswordCredential': 'password' must not be empty.");
    const o = Object.create(PasswordCredential.prototype);
    S.set(o, {
      kinds: ['password'], type: 'password', id, password,
      name: data.name === undefined ? '' : str(data.name),
      iconURL: urlOrEmpty(data.iconURL, 'icon URL'),
      origin: N.origin(),
    });
    return o;
  };
  // https://w3c.github.io/webappsec-credential-management/#construct-passwordcredential-form
  const passwordFromForm = (form) => {
    const data = {};
    let newPassword;
    for (const el of form.elements) {
      if (typeof el.value !== 'string' || !el.name || el.disabled) continue;
      const tokens = String(el.getAttribute('autocomplete') || '').trim().toLowerCase().split(/\s+/);
      const t = tokens[tokens.length - 1];
      const value = el.value;
      if (t === 'username') data.id = value;
      else if (t === 'new-password') newPassword = value;
      else if (t === 'current-password') data.password = value;
      else if (t === 'photo') data.iconURL = value;
      else if (t === 'name' || t === 'nickname') data.name = value;
    }
    if (newPassword !== undefined && newPassword !== '') data.password = newPassword;
    return passwordFromData(data);
  };
  const isForm = (v) => typeof G.HTMLFormElement === 'function' && v instanceof G.HTMLFormElement;
  const passwordInit = (v) => {
    if (isForm(v)) return passwordFromForm(v);
    if (v !== undefined && v !== null && !isObject(v)) {
      throw new TypeError("Failed to read the 'password' property: The provided value is not of type '(HTMLFormElement or PasswordCredentialData)'.");
    }
    return passwordFromData(dict(v, 'password'));
  };

  function PasswordCredential(init) {
    if (!new.target) throw new TypeError("Failed to construct 'PasswordCredential': Please use the 'new' operator.");
    if (arguments.length < 1) throw new TypeError("Failed to construct 'PasswordCredential': 1 argument required, but only 0 present.");
    const o = passwordInit(init);
    Object.setPrototypeOf(o, new.target.prototype);
    return o;
  }
  Object.setPrototypeOf(PasswordCredential, Credential);
  PasswordCredential.prototype = Object.create(Credential.prototype, {
    constructor: { value: PasswordCredential, writable: true, configurable: true },
  });
  Object.defineProperty(PasswordCredential, 'prototype', { writable: false });
  tag(PasswordCredential, 'PasswordCredential');
  getters(PasswordCredential, 'password', {
    password: (s) => s.password, name: (s) => s.name, iconURL: (s) => s.iconURL,
  });
  global('PasswordCredential', PasswordCredential);

  // ------------------------------------------------ FederatedCredential

  const federatedFromData = (data) => {
    const id = str(data.id === undefined ? '' : data.id);
    if (id === '') throw new TypeError("Failed to construct 'FederatedCredential': 'id' must not be empty.");
    if (data.provider === undefined || str(data.provider) === '') {
      throw new TypeError("Failed to construct 'FederatedCredential': 'provider' must not be empty.");
    }
    let provider;
    try { provider = new URL(str(data.provider)).origin; } catch (e) {
      throw new TypeError("Failed to construct 'FederatedCredential': 'provider' is not a valid URL.");
    }
    const o = Object.create(FederatedCredential.prototype);
    S.set(o, {
      kinds: ['federated'], type: 'federated', id, provider,
      protocol: data.protocol === undefined ? null : str(data.protocol),
      name: data.name === undefined ? '' : str(data.name),
      iconURL: urlOrEmpty(data.iconURL, 'icon URL'),
    });
    return o;
  };
  function FederatedCredential(data) {
    if (!new.target) throw new TypeError("Failed to construct 'FederatedCredential': Please use the 'new' operator.");
    if (arguments.length < 1) throw new TypeError("Failed to construct 'FederatedCredential': 1 argument required, but only 0 present.");
    if (data !== undefined && data !== null && !isObject(data)) {
      throw new TypeError("Failed to construct 'FederatedCredential': The provided value is not of type 'FederatedCredentialInit'.");
    }
    const o = federatedFromData(dict(data, 'data'));
    Object.setPrototypeOf(o, new.target.prototype);
    return o;
  }
  Object.setPrototypeOf(FederatedCredential, Credential);
  FederatedCredential.prototype = Object.create(Credential.prototype, {
    constructor: { value: FederatedCredential, writable: true, configurable: true },
  });
  Object.defineProperty(FederatedCredential, 'prototype', { writable: false });
  tag(FederatedCredential, 'FederatedCredential');
  getters(FederatedCredential, 'federated', {
    provider: (s) => s.provider, protocol: (s) => s.protocol, name: (s) => s.name, iconURL: (s) => s.iconURL,
  });
  global('FederatedCredential', FederatedCredential);

  // -------------------------------------------- authenticator responses

  function AuthenticatorResponse() { throw new TypeError('Illegal constructor'); }
  tag(AuthenticatorResponse, 'AuthenticatorResponse');
  getters(AuthenticatorResponse, 'response', { clientDataJSON: (s) => s.clientDataJSON });
  global('AuthenticatorResponse', AuthenticatorResponse);
  const subclass = (C, name) => {
    Object.setPrototypeOf(C, AuthenticatorResponse);
    C.prototype = Object.create(AuthenticatorResponse.prototype, {
      constructor: { value: C, writable: true, configurable: true },
    });
    Object.defineProperty(C, 'prototype', { writable: false });
    tag(C, name);
    global(name, C);
  };
  function AuthenticatorAttestationResponse() { throw new TypeError('Illegal constructor'); }
  subclass(AuthenticatorAttestationResponse, 'AuthenticatorAttestationResponse');
  getters(AuthenticatorAttestationResponse, 'attestation', { attestationObject: (s) => s.attestationObject });
  methods(AuthenticatorAttestationResponse.prototype, {
    getTransports() { return slot(this, 'attestation').transports.slice(); },
    getAuthenticatorData() { return slot(this, 'attestation').authenticatorData.slice(0); },
    getPublicKey() {
      const k = slot(this, 'attestation').publicKey;
      return k === null ? null : k.slice(0);
    },
    getPublicKeyAlgorithm() { return slot(this, 'attestation').publicKeyAlgorithm; },
  });
  function AuthenticatorAssertionResponse() { throw new TypeError('Illegal constructor'); }
  subclass(AuthenticatorAssertionResponse, 'AuthenticatorAssertionResponse');
  getters(AuthenticatorAssertionResponse, 'assertion', {
    authenticatorData: (s) => s.authenticatorData,
    signature: (s) => s.signature,
    userHandle: (s) => s.userHandle,
  });

  // ------------------------------------------------- PublicKeyCredential

  function PublicKeyCredential() { throw new TypeError('Illegal constructor'); }
  Object.setPrototypeOf(PublicKeyCredential, Credential);
  PublicKeyCredential.prototype = Object.create(Credential.prototype, {
    constructor: { value: PublicKeyCredential, writable: true, configurable: true },
  });
  Object.defineProperty(PublicKeyCredential, 'prototype', { writable: false });
  tag(PublicKeyCredential, 'PublicKeyCredential');
  getters(PublicKeyCredential, 'public-key', {
    rawId: (s) => s.rawId,
    response: (s) => s.response,
    authenticatorAttachment: (s) => s.attachment,
  });
  const extensionResults = (ext) => {
    const out = {};
    if (ext.credProps) out.credProps = Object.assign({}, ext.credProps);
    if (ext.largeBlob) out.largeBlob = Object.assign({}, ext.largeBlob);
    if (ext.credBlob !== undefined) out.credBlob = ext.credBlob;
    if (ext.prf) out.prf = Object.assign({}, ext.prf);
    return out;
  };
  methods(PublicKeyCredential.prototype, {
    getClientExtensionResults() { return extensionResults(slot(this, 'public-key').extensions); },
    toJSON() {
      const s = slot(this, 'public-key');
      const r = S.get(s.response);
      const response = { clientDataJSON: b64(new Uint8Array(r.clientDataJSON)) };
      if (r.kinds.includes('attestation')) {
        response.authenticatorData = b64(new Uint8Array(r.authenticatorData));
        response.transports = r.transports.slice();
        if (r.publicKey !== null) response.publicKey = b64(new Uint8Array(r.publicKey));
        response.publicKeyAlgorithm = r.publicKeyAlgorithm;
        response.attestationObject = b64(new Uint8Array(r.attestationObject));
      } else {
        response.authenticatorData = b64(new Uint8Array(r.authenticatorData));
        response.signature = b64(new Uint8Array(r.signature));
        if (r.userHandle !== null) response.userHandle = b64(new Uint8Array(r.userHandle));
      }
      const out = { id: s.id, rawId: s.id, response };
      if (s.attachment !== null) out.authenticatorAttachment = s.attachment;
      out.clientExtensionResults = extensionResults(s.extensions);
      out.type = 'public-key';
      return out;
    },
  });
  // What the browser answered → a PublicKeyCredential.
  const credentialFrom = (j, create) => {
    const u = (k) => buffer(unb64(k));
    const r = j.response;
    const response = Object.create((create ? AuthenticatorAttestationResponse : AuthenticatorAssertionResponse).prototype);
    if (create) {
      S.set(response, {
        kinds: ['response', 'attestation'],
        clientDataJSON: u(r.clientDataJSON),
        attestationObject: u(r.attestationObject),
        authenticatorData: u(r.authenticatorData),
        publicKey: r.publicKey === null || r.publicKey === undefined ? null : u(r.publicKey),
        publicKeyAlgorithm: r.publicKeyAlgorithm,
        transports: Object.freeze ? r.transports.slice() : r.transports,
      });
    } else {
      S.set(response, {
        kinds: ['response', 'assertion'],
        clientDataJSON: u(r.clientDataJSON),
        authenticatorData: u(r.authenticatorData),
        signature: u(r.signature),
        userHandle: r.userHandle === null || r.userHandle === undefined ? null : u(r.userHandle),
      });
    }
    const c = Object.create(PublicKeyCredential.prototype);
    S.set(c, {
      kinds: ['public-key'], type: 'public-key', id: j.id, rawId: u(j.id), response,
      attachment: j.attachment || null, extensions: j.extensions || {},
    });
    return c;
  };

  // A browser question: `callback(json)`; rejects with NotAllowedError when
  // there is no browser to ask.
  const ask = (op, options, resolve, reject, parse) => {
    const ok = N.webauthn(op, JSON.stringify(options), (json) => {
      let r;
      try { r = JSON.parse(json); } catch (e) { reject(notAllowed()); return; }
      if (r && r.error) reject(fail(r.error[0], r.error[1]));
      else {
        try { resolve(parse(r)); } catch (e) { reject(e); }
      }
    });
    if (!ok) soon(() => reject(notAllowed()));
  };

  const ATTACHMENTS = ['platform', 'cross-platform'];
  const REQUIREMENTS = ['discouraged', 'preferred', 'required'];
  const knownOr = (v, list) => (v !== undefined && list.includes(v) ? v : undefined);
  const descriptor = (d, what) => {
    d = dict(d, what);
    const type = str(required(d, 'type', 'PublicKeyCredentialDescriptor'));
    const id = bytes(required(d, 'id', 'PublicKeyCredentialDescriptor'), 'id');
    const transports = sequence(d.transports, 'transports', str);
    return { type, id, transports };
  };
  // PublicKeyCredentialCreationOptions (WebIDL conversion: members in
  // lexicographic order).
  const creationOptions = (v) => {
    if (!isObject(v)) throw new TypeError("Failed to read the 'publicKey' property: The provided value is not of type 'PublicKeyCredentialCreationOptions'.");
    const o = {};
    o.attestation = v.attestation === undefined ? 'none' : str(v.attestation);
    o.attestationFormats = sequence(v.attestationFormats, 'attestationFormats', str) || [];
    const sel = v.authenticatorSelection === undefined ? undefined : dict(v.authenticatorSelection, 'authenticatorSelection');
    if (sel) {
      o.authenticatorSelection = {
        authenticatorAttachment: optStr(sel.authenticatorAttachment),
        requireResidentKey: !!sel.requireResidentKey,
        residentKey: optStr(sel.residentKey),
        userVerification: sel.userVerification === undefined ? 'preferred' : str(sel.userVerification),
      };
    }
    o.challenge = bytes(required(v, 'challenge', 'PublicKeyCredentialCreationOptions'), 'challenge');
    o.excludeCredentials = sequence(v.excludeCredentials, 'excludeCredentials', (d) => descriptor(d, 'excludeCredentials')) || [];
    o.extensions = v.extensions === undefined ? {} : dict(v.extensions, 'extensions');
    o.hints = sequence(v.hints, 'hints', str) || [];
    o.pubKeyCredParams = sequence(required(v, 'pubKeyCredParams', 'PublicKeyCredentialCreationOptions'), 'pubKeyCredParams', (p) => {
      p = dict(p, 'pubKeyCredParams');
      const alg = long(required(p, 'alg', 'PublicKeyCredentialParameters'));
      const type = str(required(p, 'type', 'PublicKeyCredentialParameters'));
      return { alg, type };
    });
    const rp = required(v, 'rp', 'PublicKeyCredentialCreationOptions');
    if (!isObject(rp)) throw new TypeError("Failed to read the 'rp' property: The provided value is not of type 'PublicKeyCredentialRpEntity'.");
    o.rp = { id: optStr(rp.id), name: str(required(rp, 'name', 'PublicKeyCredentialRpEntity')) };
    if (v.timeout !== undefined) o.timeout = ulong(v.timeout);
    const user = required(v, 'user', 'PublicKeyCredentialCreationOptions');
    if (!isObject(user)) throw new TypeError("Failed to read the 'user' property: The provided value is not of type 'PublicKeyCredentialUserEntity'.");
    const displayName = str(required(user, 'displayName', 'PublicKeyCredentialUserEntity'));
    const id = bytes(required(user, 'id', 'PublicKeyCredentialUserEntity'), 'id');
    const name = str(required(user, 'name', 'PublicKeyCredentialUserEntity'));
    o.user = { displayName, id, name };
    return o;
  };
  const requestOptions = (v) => {
    if (!isObject(v)) throw new TypeError("Failed to read the 'publicKey' property: The provided value is not of type 'PublicKeyCredentialRequestOptions'.");
    const o = {};
    o.allowCredentials = sequence(v.allowCredentials, 'allowCredentials', (d) => descriptor(d, 'allowCredentials')) || [];
    o.challenge = bytes(required(v, 'challenge', 'PublicKeyCredentialRequestOptions'), 'challenge');
    o.extensions = v.extensions === undefined ? {} : dict(v.extensions, 'extensions');
    o.hints = sequence(v.hints, 'hints', str) || [];
    o.rpId = optStr(v.rpId);
    if (v.timeout !== undefined) o.timeout = ulong(v.timeout);
    o.userVerification = v.userVerification === undefined ? 'preferred' : str(v.userVerification);
    return o;
  };

  // The checks of the caller common to both ceremonies; returns the RP ID.
  const checkCaller = (rpId, feature, activation) => {
    if (!N.fullyActive()) throw new DOMException('The document is not fully active.', 'InvalidStateError');
    const sameOrigin = N.sameOriginWithAncestors();
    if (!N.policy(feature)) throw new DOMException(`The '${feature}' feature is not enabled in this document.`, 'NotAllowedError');
    if (!sameOrigin && activation && !N.activation(true)) throw notAllowed();
    const origin = N.origin();
    if (origin === 'null') throw notAllowed();
    const domain = N.effectiveDomain();
    if (domain === '') throw securityError('This is an invalid domain.');
    if (rpId === undefined) return domain;
    if (!N.rpIdOk(rpId)) throw securityError('The relying party ID is not a registrable domain suffix of, nor equal to the current domain.');
    return rpId;
  };
  const toWire = (descriptors) => descriptors
    .filter((d) => d.type === 'public-key')
    .map((d) => ({ id: b64(d.id), transports: d.transports || [] }));

  // https://w3c.github.io/webauthn/#sctn-createCredential
  const createPublicKey = (pk, signal) => pending(signal, (resolve, reject) => {
    if (pk.user.id.length < 1 || pk.user.id.length > 64) {
      throw new TypeError("Failed to execute 'create' on 'CredentialsContainer': The `user.id` field must be between 1 and 64 bytes long.");
    }
    const rpId = checkCaller(pk.rp.id, 'publickey-credentials-create', true);
    let algs = [];
    if (pk.pubKeyCredParams.length === 0) algs = [-7, -257];
    for (const p of pk.pubKeyCredParams) if (p.type === 'public-key') algs.push(p.alg);
    if (algs.length === 0) throw new DOMException('None of the algorithms is supported.', 'NotSupportedError');
    const sel = pk.authenticatorSelection || {};
    let residentKey = knownOr(sel.residentKey, REQUIREMENTS);
    if (residentKey === undefined) residentKey = sel.requireResidentKey ? 'required' : 'discouraged';
    const ext = pk.extensions;
    if (ext.appid !== undefined) throw new DOMException('The appid extension is only supported in get().', 'NotSupportedError');
    if (ext.remoteDesktopClientOverride !== undefined) throw notAllowed();
    const blob = ext.largeBlob === undefined ? undefined : dict(ext.largeBlob, 'largeBlob');
    if (blob && (blob.read !== undefined || blob.write !== undefined)) {
      throw new DOMException('largeBlob read and write are only supported in get().', 'NotSupportedError');
    }
    const prf = ext.prf === undefined ? undefined : dict(ext.prf, 'prf');
    if (prf && prf.evalByCredential !== undefined) {
      throw new DOMException('prf evalByCredential is only supported in get().', 'NotSupportedError');
    }
    // No authenticator here stores large blobs or credential blobs or
    // evaluates PRFs.
    if (blob && blob.support === 'required') throw notAllowed();
    const unsupported = {};
    if (blob) unsupported.largeBlob = { supported: false };
    if (ext.credBlob !== undefined) unsupported.credBlob = false;
    if (prf) unsupported.prf = { enabled: false };
    const credProps = ext.credProps === true;
    ask('create', {
      rpId, rpName: pk.rp.name, userId: b64(pk.user.id), userName: pk.user.name,
      userDisplayName: pk.user.displayName, challenge: b64(pk.challenge), algs,
      timeout: pk.timeout, exclude: toWire(pk.excludeCredentials),
      attachment: knownOr(sel.authenticatorAttachment, ATTACHMENTS), residentKey,
      userVerification: knownOr(sel.userVerification, REQUIREMENTS) || 'preferred',
      attestation: pk.attestation, credProps,
    }, resolve, reject, (r) => {
      r.extensions = Object.assign(r.extensions || {}, unsupported);
      return credentialFrom(r, true);
    });
  }, () => N.webauthnCancel());

  // https://w3c.github.io/webauthn/#sctn-discover-from-external-source
  const getPublicKey = (pk, signal, mediation) => pending(signal, (resolve, reject) => {
    if (mediation === 'conditional') throw new TypeError('Conditional mediation is not supported.');
    const ext = pk.extensions;
    if (ext.credProps !== undefined) throw new DOMException('The credProps extension is only supported in create().', 'NotSupportedError');
    if (ext.remoteDesktopClientOverride !== undefined) throw notAllowed();
    if (ext.payment !== undefined) throw notAllowed();
    const blob = ext.largeBlob === undefined ? undefined : dict(ext.largeBlob, 'largeBlob');
    if (blob && (blob.support !== undefined || (blob.read && blob.write !== undefined))) {
      throw new DOMException('Invalid largeBlob extension input.', 'NotSupportedError');
    }
    const rpId = checkCaller(pk.rpId, 'publickey-credentials-get', false);
    ask('get', {
      rpId, challenge: b64(pk.challenge), timeout: pk.timeout,
      allow: toWire(pk.allowCredentials),
      userVerification: knownOr(pk.userVerification, REQUIREMENTS) || 'preferred',
    }, resolve, reject, (r) => credentialFrom(r, false));
  }, () => N.webauthnCancel());

  // A base64url member (TypeError if malformed), as given.
  const b64url = (o, key) => {
    const s = str(required(o, key, 'options'));
    if (!unb64(s)) throw new TypeError(`'${key}' is not valid base64url.`);
    return s;
  };
  // https://w3c.github.io/webauthn/#sctn-signal-methods
  const signal = (options, what, convert) => new Promise((resolve, reject) => {
    if (!isObject(options)) throw new TypeError(`Failed to execute '${what}': The provided value is not of type 'Object'.`);
    const rpId = str(required(options, 'rpId', what));
    const wire = convert(options);
    if (!N.rpIdOk(rpId)) throw securityError('The relying party ID is not a registrable domain suffix of, nor equal to the current domain.');
    wire.rpId = rpId;
    ask('signal', wire, resolve, reject, () => undefined);
  });
  const uvpaa = () => new Promise((resolve) => {
    const ok = N.webauthn('uvpaa', '{}', (json) => {
      try { resolve(JSON.parse(json) === true); } catch (e) { resolve(false); }
    });
    if (!ok) resolve(false);
  });

  // The JSON forms (https://w3c.github.io/webauthn/#sctn-parseCreationOptionsFromJSON).
  const descriptorsFromJSON = (list, what) => (list === undefined ? undefined : sequence(list, what, (d) => {
    d = dict(d, what);
    const out = { id: fromB64(str(required(d, 'id', 'PublicKeyCredentialDescriptorJSON')), 'id'), type: str(required(d, 'type', 'PublicKeyCredentialDescriptorJSON')) };
    if (d.transports !== undefined) out.transports = sequence(d.transports, 'transports', str);
    return out;
  }));
  const prfValuesFromJSON = (v) => {
    v = dict(v, 'prf');
    const out = { first: fromB64(str(required(v, 'first', 'AuthenticationExtensionsPRFValuesJSON')), 'first') };
    if (v.second !== undefined) out.second = fromB64(str(v.second), 'second');
    return out;
  };
  const extensionsFromJSON = (e) => {
    if (e === undefined) return undefined;
    e = dict(e, 'extensions');
    const out = {};
    for (const k of ['appid', 'appidExclude', 'credentialProtectionPolicy']) if (e[k] !== undefined) out[k] = str(e[k]);
    for (const k of ['hmacCreateSecret', 'enforceCredentialProtectionPolicy', 'minPinLength', 'credProps', 'getCredBlob']) {
      if (e[k] !== undefined) out[k] = !!e[k];
    }
    if (e.credBlob !== undefined) out.credBlob = fromB64(str(e.credBlob), 'credBlob');
    if (e.largeBlob !== undefined) {
      const l = dict(e.largeBlob, 'largeBlob');
      out.largeBlob = {};
      if (l.support !== undefined) out.largeBlob.support = str(l.support);
      if (l.read !== undefined) out.largeBlob.read = !!l.read;
      if (l.write !== undefined) out.largeBlob.write = fromB64(str(l.write), 'write');
    }
    if (e.prf !== undefined) {
      const p = dict(e.prf, 'prf');
      out.prf = {};
      if (p.eval !== undefined) out.prf.eval = prfValuesFromJSON(p.eval);
      if (p.evalByCredential !== undefined) {
        const by = dict(p.evalByCredential, 'evalByCredential');
        out.prf.evalByCredential = {};
        for (const k of Object.keys(by)) out.prf.evalByCredential[k] = prfValuesFromJSON(by[k]);
      }
    }
    return out;
  };
  const optionalStrings = (v, what) => (v === undefined ? [] : sequence(v, what, str));

  methods(PublicKeyCredential, {
    isUserVerifyingPlatformAuthenticatorAvailable() { return uvpaa(); },
    isConditionalMediationAvailable() { return Promise.resolve(false); },
    signalUnknownCredential(options) {
      return signal(options, 'signalUnknownCredential', (o) => ({
        kind: 'unknown', credentialId: b64url(o, 'credentialId'),
      }));
    },
    signalAllAcceptedCredentials(options) {
      return signal(options, 'signalAllAcceptedCredentials', (o) => ({
        kind: 'accepted', userId: b64url(o, 'userId'),
        ids: sequence(required(o, 'allAcceptedCredentialIds', 'AllAcceptedCredentialsOptions'), 'allAcceptedCredentialIds', (id) => {
          const s = str(id);
          if (!unb64(s)) throw new TypeError('Invalid base64url credential ID.');
          return s;
        }),
      }));
    },
    signalCurrentUserDetails(options) {
      return signal(options, 'signalCurrentUserDetails', (o) => ({
        kind: 'details', userId: b64url(o, 'userId'),
        name: str(required(o, 'name', 'CurrentUserDetailsOptions')),
        displayName: str(required(o, 'displayName', 'CurrentUserDetailsOptions')),
      }));
    },
    getClientCapabilities() {
      return uvpaa().then((uv) => ({
        conditionalCreate: false,
        conditionalGet: false,
        'extension:credProps': true,
        hybridTransport: false,
        passkeyPlatformAuthenticator: uv,
        relatedOrigins: false,
        signalAllAcceptedCredentials: false,
        signalCurrentUserDetails: false,
        signalUnknownCredential: false,
        userVerifyingPlatformAuthenticator: uv,
      }));
    },
    parseCreationOptionsFromJSON(options) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'parseCreationOptionsFromJSON' on 'PublicKeyCredential': 1 argument required, but only 0 present.");
      const o = dict(options, 'options');
      const rp = dict(required(o, 'rp', 'PublicKeyCredentialCreationOptionsJSON'), 'rp');
      const user = dict(required(o, 'user', 'PublicKeyCredentialCreationOptionsJSON'), 'user');
      const out = {
        rp: { name: str(required(rp, 'name', 'PublicKeyCredentialRpEntity')) },
        user: {
          id: fromB64(str(required(user, 'id', 'PublicKeyCredentialUserEntityJSON')), 'user.id'),
          name: str(required(user, 'name', 'PublicKeyCredentialUserEntityJSON')),
          displayName: str(required(user, 'displayName', 'PublicKeyCredentialUserEntityJSON')),
        },
        challenge: fromB64(str(required(o, 'challenge', 'PublicKeyCredentialCreationOptionsJSON')), 'challenge'),
        pubKeyCredParams: sequence(required(o, 'pubKeyCredParams', 'PublicKeyCredentialCreationOptionsJSON'), 'pubKeyCredParams', (p) => {
          p = dict(p, 'pubKeyCredParams');
          return { type: str(required(p, 'type', 'PublicKeyCredentialParameters')), alg: long(required(p, 'alg', 'PublicKeyCredentialParameters')) };
        }),
      };
      if (rp.id !== undefined) out.rp.id = str(rp.id);
      if (o.timeout !== undefined) out.timeout = ulong(o.timeout);
      const exclude = descriptorsFromJSON(o.excludeCredentials, 'excludeCredentials');
      out.excludeCredentials = exclude || [];
      if (o.authenticatorSelection !== undefined) {
        const s = dict(o.authenticatorSelection, 'authenticatorSelection');
        out.authenticatorSelection = {};
        if (s.authenticatorAttachment !== undefined) out.authenticatorSelection.authenticatorAttachment = str(s.authenticatorAttachment);
        if (s.residentKey !== undefined) out.authenticatorSelection.residentKey = str(s.residentKey);
        out.authenticatorSelection.requireResidentKey = !!s.requireResidentKey;
        out.authenticatorSelection.userVerification = s.userVerification === undefined ? 'preferred' : str(s.userVerification);
      }
      out.hints = optionalStrings(o.hints, 'hints');
      out.attestation = o.attestation === undefined ? 'none' : str(o.attestation);
      out.attestationFormats = optionalStrings(o.attestationFormats, 'attestationFormats');
      const ext = extensionsFromJSON(o.extensions);
      if (ext !== undefined) out.extensions = ext;
      return out;
    },
    parseRequestOptionsFromJSON(options) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'parseRequestOptionsFromJSON' on 'PublicKeyCredential': 1 argument required, but only 0 present.");
      const o = dict(options, 'options');
      const out = { challenge: fromB64(str(required(o, 'challenge', 'PublicKeyCredentialRequestOptionsJSON')), 'challenge') };
      if (o.timeout !== undefined) out.timeout = ulong(o.timeout);
      if (o.rpId !== undefined) out.rpId = str(o.rpId);
      out.allowCredentials = descriptorsFromJSON(o.allowCredentials, 'allowCredentials') || [];
      out.userVerification = o.userVerification === undefined ? 'preferred' : str(o.userVerification);
      out.hints = optionalStrings(o.hints, 'hints');
      const ext = extensionsFromJSON(o.extensions);
      if (ext !== undefined) out.extensions = ext;
      return out;
    },
  });
  for (const name of ['isUserVerifyingPlatformAuthenticatorAvailable', 'isConditionalMediationAvailable', 'getClientCapabilities']) {
    Object.defineProperty(PublicKeyCredential[name], 'length', { value: 0 });
  }
  global('PublicKeyCredential', PublicKeyCredential);

  // ------------------------------------------------ CredentialsContainer

  function CredentialsContainer() { throw new TypeError('Illegal constructor'); }
  tag(CredentialsContainer, 'CredentialsContainer');
  const container = (o) => {
    if (!isObject(o) || S.get(o) !== TOKEN) throw new TypeError('Illegal invocation');
  };
  const reject = (e) => Promise.reject(e);
  const inactive = () => new DOMException('The document is not fully active.', 'InvalidStateError');
  const opaque = () => new DOMException('Credentials cannot be used from an opaque origin.', 'SecurityError');
  methods(CredentialsContainer.prototype, {
    // https://w3c.github.io/webappsec-credential-management/#dom-credentialscontainer-get
    get(options) {
      try { container(this); } catch (e) { return reject(e); }
      if (!N.fullyActive()) return reject(inactive());
      let o; let signal; let mediation; let password; let federated; let publicKey;
      try {
        o = dict(options, 'options');
        if (o.federated !== undefined) federated = dict(o.federated, 'federated');
        mediation = mediationOf(o);
        password = !!o.password;
        if (o.publicKey !== undefined) publicKey = requestOptions(o.publicKey);
        signal = signalOf(o);
      } catch (e) { return reject(e); }
      if (aborted(signal)) return reject(signal.reason);
      const otp = o.otp !== undefined && o.otp !== null;
      const identity = o.identity !== undefined && o.identity !== null;
      const kinds = (password || federated ? 1 : 0) + (publicKey ? 1 : 0) + (otp ? 1 : 0) + (identity ? 1 : 0);
      if (kinds !== 1) {
        return pending(signal, (res, rej) => soon(() => rej(new DOMException('Only one credential type is supported at once.', 'NotSupportedError'))));
      }
      if (publicKey) return getPublicKey(publicKey, signal, mediation);
      if (mediation === 'conditional') return reject(new TypeError('Conditional mediation is not supported for these credential types.'));
      if (otp || identity) {
        return pending(signal, (res, rej) => soon(() => rej(new DOMException('This credential type is not supported.', 'NotSupportedError'))));
      }
      if (N.origin() === 'null') return reject(opaque());
      // Only documents same-origin with their ancestors, and federated
      // sign-in (FedCM) is not supported.
      if (!N.sameOriginWithAncestors() || (federated && password)) {
        return pending(signal, (res, rej) => soon(() => rej(notAllowed())));
      }
      // No account chooser: no credential is offered.
      return pending(signal, (res) => soon(() => res(null)));
    },
    // https://w3c.github.io/webappsec-credential-management/#dom-credentialscontainer-store
    store(credential) {
      try { container(this); } catch (e) { return reject(e); }
      if (arguments.length < 1) return reject(new TypeError("Failed to execute 'store' on 'CredentialsContainer': 1 argument required, but only 0 present."));
      const s = isObject(credential) ? S.get(credential) : undefined;
      if (!s || !s.kinds) return reject(new TypeError("Failed to execute 'store' on 'CredentialsContainer': parameter 1 is not of type 'Credential'."));
      if (!N.fullyActive()) return reject(inactive());
      if (N.origin() === 'null') return reject(opaque());
      if (s.type === 'public-key') return reject(new DOMException('PublicKeyCredential cannot be stored.', 'NotSupportedError'));
      if (s.type === 'password' && N.sameOriginWithAncestors()) N.storePassword(s.id, s.password);
      return Promise.resolve(undefined);
    },
    // https://w3c.github.io/webappsec-credential-management/#dom-credentialscontainer-create
    create(options) {
      try { container(this); } catch (e) { return reject(e); }
      if (!N.fullyActive()) return reject(inactive());
      let o; let signal; let password; let federated; let publicKey;
      try {
        o = dict(options, 'options');
        if (o.federated !== undefined) {
          if (!isObject(o.federated) && o.federated !== null) throw new TypeError("Failed to read the 'federated' property: The provided value is not of type 'FederatedCredentialInit'.");
          federated = dict(o.federated, 'federated');
        }
        mediationOf(o);
        if (o.password !== undefined) {
          const p = o.password;
          if (p !== null && !isObject(p)) throw new TypeError("Failed to read the 'password' property: The provided value is not of type '(HTMLFormElement or PasswordCredentialData)'.");
          password = p === null ? {} : p;
        }
        if (o.publicKey !== undefined) publicKey = creationOptions(o.publicKey);
        signal = signalOf(o);
      } catch (e) { return reject(e); }
      if (aborted(signal)) return reject(signal.reason);
      const kinds = (password !== undefined ? 1 : 0) + (federated ? 1 : 0) + (publicKey ? 1 : 0);
      if (kinds !== 1) {
        return pending(signal, (res, rej) => soon(() => rej(new DOMException('Exactly one credential type must be given.', 'NotSupportedError'))));
      }
      if (publicKey) return createPublicKey(publicKey, signal);
      if (N.origin() === 'null') return reject(opaque());
      return pending(signal, (res, rej) => soon(() => {
        try { res(password !== undefined ? passwordInit(password) : federatedFromData(federated)); } catch (e) { rej(e); }
      }));
    },
    preventSilentAccess() {
      try { container(this); } catch (e) { return reject(e); }
      if (!N.fullyActive()) return reject(inactive());
      return Promise.resolve(undefined);
    },
  });
  Object.defineProperty(CredentialsContainer.prototype.get, 'length', { value: 0 });
  Object.defineProperty(CredentialsContainer.prototype.create, 'length', { value: 0 });
  global('CredentialsContainer', CredentialsContainer);

  const credentials = Object.create(CredentialsContainer.prototype);
  S.set(credentials, TOKEN);
  const getter = { get credentials() {
    if (!(this instanceof G.Navigator)) throw new TypeError('Illegal invocation');
    return credentials;
  } };
  Object.defineProperty(G.Navigator.prototype, 'credentials', {
    get: Object.getOwnPropertyDescriptor(getter, 'credentials').get, enumerable: true, configurable: true,
  });
})
