// Web Crypto (see crypto.rs): `crypto`, `Crypto`, `SubtleCrypto` and
// `CryptoKey`. Byte-level operations are native (`N`); this file does the
// WebIDL conversions, algorithm normalization, the JWK format and usage
// checks, and returns promises. Asymmetric keys are stored as PKCS #8
// (private) or SPKI (public) DER, which the natives decode and validate. `SubtleCrypto`, `CryptoKey` and
// `crypto.subtle` are removed again by the embedder in insecure contexts.
(function (N) {
  'use strict';
  const G = globalThis;
  const TOKEN = {};
  const keys = new WeakMap();
  const def = (o, name, desc) =>
    Object.defineProperty(o, name, Object.assign({ configurable: true, enumerable: true }, desc));
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const fail = (name, msg) => new DOMException(msg, name);
  const illegal = () => {
    throw new TypeError('Illegal constructor');
  };
  // Native results are ArrayBuffers, or "ErrorName:message" strings.
  const check = (r) => {
    if (typeof r === 'string') {
      const i = r.indexOf(':');
      throw fail(r.slice(0, i), r.slice(i + 1));
    }
    return r;
  };

  // ------------------------------------------------------------ buffers

  const abByteLength = Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'byteLength').get;
  const taTag = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(Uint8Array.prototype), Symbol.toStringTag).get;
  const isArrayBuffer = (x) => {
    if (x === null || typeof x !== 'object') return false;
    try {
      abByteLength.call(x);
      return true;
    } catch (e) {
      return false;
    }
  };
  // A copy of a BufferSource as a fresh ArrayBuffer.
  const detached = (b) => {
    try {
      return b.detached === true;
    } catch (e) {
      return false;
    }
  };
  const bytes = (data, what) => {
    // A detached buffer reads as empty.
    if (isArrayBuffer(data)) return detached(data) ? new ArrayBuffer(0) : ArrayBuffer.prototype.slice.call(data, 0);
    if (ArrayBuffer.isView(data)) {
      if (detached(data.buffer)) return new ArrayBuffer(0);
      const u = new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
      return Uint8Array.prototype.slice.call(u).buffer;
    }
    throw new TypeError((what || 'The data') + ' is not an ArrayBuffer or ArrayBufferView');
  };
  const u8 = (ab) => new Uint8Array(ab);
  const B64 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_';
  const b64url = (ab) => {
    const b = u8(ab);
    let s = '';
    for (let i = 0; i < b.length; i += 3) {
      const n = (b[i] << 16) | ((b[i + 1] || 0) << 8) | (b[i + 2] || 0);
      s += B64[(n >> 18) & 63] + B64[(n >> 12) & 63];
      if (i + 1 < b.length) s += B64[(n >> 6) & 63];
      if (i + 2 < b.length) s += B64[n & 63];
    }
    return s;
  };
  const fromB64url = (s) => {
    s = String(s).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
    if (/[^A-Za-z0-9_-]/.test(s) || s.length % 4 === 1) throw fail('DataError', 'Invalid base64url data in the JWK');
    const out = [];
    let acc = 0;
    let bits = 0;
    for (const c of s) {
      acc = (acc << 6) | B64.indexOf(c);
      bits += 6;
      if (bits >= 8) {
        bits -= 8;
        out.push((acc >> bits) & 255);
      }
    }
    return new Uint8Array(out).buffer;
  };
  const utf8 = (s) => new TextEncoder().encode(s).buffer;

  // ------------------------------------------------------------ QuotaExceededError

  // WebIDL: a DOMException subclass carrying `requested` and `quota`.
  let QuotaError = G.QuotaExceededError;
  if (typeof QuotaError !== 'function') {
    QuotaError = class QuotaExceededError extends DOMException {
      constructor(message, options) {
        super(message === undefined ? '' : message, 'QuotaExceededError');
        const o = options || {};
        const num = (v, what) => {
          if (v === undefined || v === null) return null;
          const n = Number(v);
          if (!Number.isFinite(n) || n < 0) throw new RangeError(what + ' must be a non-negative finite number');
          return n;
        };
        const requested = num(o.requested, 'requested');
        const quota = num(o.quota, 'quota');
        if (requested !== null && quota !== null && requested < quota) {
          throw new RangeError('requested must not be less than quota');
        }
        Object.defineProperty(this, '__quota', { value: [requested, quota] });
      }
      get requested() { return this.__quota[0]; }
      get quota() { return this.__quota[1]; }
    };
    global('QuotaExceededError', QuotaError);
  }

  // ------------------------------------------------------------ Crypto

  const INTEGER_ARRAYS = [
    'Int8Array', 'Uint8Array', 'Uint8ClampedArray', 'Int16Array', 'Uint16Array',
    'Int32Array', 'Uint32Array', 'BigInt64Array', 'BigUint64Array',
  ];

  class Crypto {
    constructor(token) {
      if (token !== TOKEN) illegal();
    }
    getRandomValues(array) {
      if (!(this instanceof Crypto)) throw new TypeError('Illegal invocation');
      if (arguments.length < 1) throw new TypeError("Failed to execute 'getRandomValues': 1 argument required");
      if (!ArrayBuffer.isView(array)) {
        throw new TypeError("Failed to execute 'getRandomValues': parameter 1 is not of type 'ArrayBufferView'");
      }
      const tag = taTag.call(array);
      if (!INTEGER_ARRAYS.includes(tag)) {
        throw fail('TypeMismatchError', 'The provided ArrayBufferView is not an integer array type');
      }
      const n = array.byteLength;
      if (n > 65536) {
        throw new QuotaError(
          "The ArrayBufferView's byte length (" + n + ') exceeds the number of bytes of entropy available via this API (65536)');
      }
      if (n > 0) {
        new Uint8Array(array.buffer, array.byteOffset, n).set(u8(check(N.random(n))));
      }
      return array;
    }
    randomUUID() {
      if (!(this instanceof Crypto)) throw new TypeError('Illegal invocation');
      const r = N.uuid();
      if (r.indexOf(':') >= 0) check(r);
      return r;
    }
    get subtle() {
      if (!(this instanceof Crypto)) throw new TypeError('Illegal invocation');
      return subtle;
    }
  }
  def(Crypto.prototype, Symbol.toStringTag, { value: 'Crypto', enumerable: false });

  // ------------------------------------------------------------ CryptoKey

  const USAGES = ['encrypt', 'decrypt', 'sign', 'verify', 'deriveKey', 'deriveBits', 'wrapKey', 'unwrapKey',
    'encapsulateKey', 'encapsulateBits', 'decapsulateKey', 'decapsulateBits'];

  // The internal slots: `algorithm` is a plain record (`hash` a name,
  // `publicExponent` an ArrayBuffer); `data` the key bytes (raw secret,
  // PKCS #8 private key or SPKI public key).
  class CryptoKey {
    constructor(token, type, extractable, algorithm, usages, data) {
      if (token !== TOKEN) illegal();
      keys.set(this, { type, extractable, algorithm, usages, data, alg: null, use: null });
    }
    get type() { return slot(this).type; }
    get extractable() { return slot(this).extractable; }
    get algorithm() {
      const s = slot(this);
      if (!s.alg) {
        const a = Object.assign({}, s.algorithm);
        if (a.hash) a.hash = { name: a.hash };
        if (a.publicExponent) a.publicExponent = new Uint8Array(a.publicExponent.slice(0));
        s.alg = a;
      }
      return s.alg;
    }
    get usages() {
      const s = slot(this);
      if (!s.use) s.use = s.usages.slice();
      return s.use;
    }
  }
  def(CryptoKey.prototype, Symbol.toStringTag, { value: 'CryptoKey', enumerable: false });
  const slot = (k) => {
    const s = keys.get(k);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  };
  const keySlot = (k, what) => {
    const s = k !== null && typeof k === 'object' ? keys.get(k) : undefined;
    if (!s) throw new TypeError((what || 'The key') + ' is not a CryptoKey');
    return s;
  };

  // ------------------------------------------------------------ algorithms

  const HASHES = ['SHA-1', 'SHA-256', 'SHA-384', 'SHA-512'];
  const AES = ['AES-GCM', 'AES-CBC', 'AES-CTR'];
  const RSA = ['RSASSA-PKCS1-v1_5', 'RSA-PSS', 'RSA-OAEP'];
  const ASYM = RSA.concat(['ECDSA', 'ECDH', 'Ed25519', 'X25519']);
  const SIGNERS = ['RSASSA-PKCS1-v1_5', 'RSA-PSS', 'ECDSA', 'Ed25519'];
  const CURVES = ['P-256', 'P-384', 'P-521'];
  const OPS = {
    digest: HASHES,
    importKey: ['HMAC', 'PBKDF2', 'HKDF', 'AES-KW'].concat(AES, ASYM),
    generateKey: ['HMAC', 'AES-KW'].concat(AES, ASYM),
    wrapKey: ['AES-KW'],
    unwrapKey: ['AES-KW'],
    sign: ['HMAC'].concat(SIGNERS),
    verify: ['HMAC'].concat(SIGNERS),
    encrypt: AES.concat(['RSA-OAEP']),
    decrypt: AES.concat(['RSA-OAEP']),
    deriveBits: ['PBKDF2', 'HKDF', 'ECDH', 'X25519'],
    getKeyLength: ['HMAC', 'AES-KW', 'PBKDF2', 'HKDF'].concat(AES),
  };
  const ALL = HASHES.concat(['HMAC', 'PBKDF2', 'HKDF', 'AES-KW'], AES, ASYM);
  // The registered spelling of an algorithm name (matched case-insensitively).
  const canonical = (name) => {
    const upper = String(name).toUpperCase();
    return ALL.find((n) => n.toUpperCase() === upper);
  };
  // The native key family of an asymmetric algorithm.
  const family = (name) => (RSA.includes(name) ? 'RSA' : name);
  // [private usages, public usages] of the asymmetric algorithms.
  const KEY_USAGES = {
    'RSASSA-PKCS1-v1_5': [['sign'], ['verify']],
    'RSA-PSS': [['sign'], ['verify']],
    ECDSA: [['sign'], ['verify']],
    Ed25519: [['sign'], ['verify']],
    'RSA-OAEP': [['decrypt', 'unwrapKey'], ['encrypt', 'wrapKey']],
    ECDH: [['deriveKey', 'deriveBits'], []],
    X25519: [['deriveKey', 'deriveBits'], []],
  };

  const dict = (alg) => {
    if (typeof alg === 'string') return { name: alg };
    if (alg === null || (typeof alg !== 'object' && typeof alg !== 'function')) {
      throw new TypeError('The algorithm must be a string or an object');
    }
    return alg;
  };
  const bufferMember = (o, name, required) => {
    const v = o[name];
    if (v === undefined) {
      if (required) throw new TypeError("The algorithm's '" + name + "' member is required");
      return undefined;
    }
    return bytes(v, "The algorithm's '" + name + "' member");
  };
  const intMember = (o, name, required, max) => {
    const v = o[name];
    if (v === undefined) {
      if (required) throw new TypeError("The algorithm's '" + name + "' member is required");
      return undefined;
    }
    const n = Math.trunc(Number(v));
    if (!Number.isFinite(n) || n < 0 || n > max) {
      throw new TypeError("The algorithm's '" + name + "' member is out of range");
    }
    return n;
  };
  const stringMember = (o, name) => {
    const v = o[name];
    if (v === undefined) throw new TypeError("The algorithm's '" + name + "' member is required");
    return String(v);
  };
  // `BigInteger` (a Uint8Array), copied.
  const bigIntegerMember = (o, name) => {
    const v = o[name];
    if (v === undefined) throw new TypeError("The algorithm's '" + name + "' member is required");
    if (!ArrayBuffer.isView(v) || taTag.call(v) !== 'Uint8Array') {
      throw new TypeError("The algorithm's '" + name + "' member must be a Uint8Array");
    }
    return bytes(v);
  };
  const keyMember = (o, name) => {
    const v = o[name];
    if (v === undefined) throw new TypeError("The algorithm's '" + name + "' member is required");
    keySlot(v, "The algorithm's '" + name + "' member");
    return v;
  };

  // https://w3c.github.io/webcrypto/#algorithm-normalization-normalize-an-algorithm
  function normalize(alg, op) {
    const d = dict(alg);
    if (d.name === undefined) throw new TypeError("The algorithm's 'name' member is required");
    const name = canonical(d.name);
    if (!name || !OPS[op].includes(name)) {
      throw fail('NotSupportedError', "Algorithm '" + String(d.name) + "' is not supported for " + op);
    }
    const out = { name };
    const hash = () => {
      if (d.hash === undefined) throw new TypeError("The algorithm's 'hash' member is required");
      return normalize(d.hash, 'digest').name;
    };
    switch (name) {
      case 'HMAC':
        if (op === 'importKey' || op === 'generateKey' || op === 'getKeyLength') {
          out.hash = hash();
          const l = intMember(d, 'length', false, 0xffffffff);
          if (l !== undefined) out.length = l;
        }
        break;
      case 'AES-KW':
      case 'AES-GCM':
      case 'AES-CBC':
      case 'AES-CTR':
        if (op === 'generateKey' || op === 'getKeyLength') {
          out.length = intMember(d, 'length', true, 0xffff);
        } else if (op === 'encrypt' || op === 'decrypt') {
          if (name === 'AES-GCM') {
            out.additionalData = bufferMember(d, 'additionalData', false);
            out.iv = bufferMember(d, 'iv', true);
            const t = intMember(d, 'tagLength', false, 255);
            out.tagLength = t === undefined ? 128 : t;
          } else if (name === 'AES-CBC') {
            out.iv = bufferMember(d, 'iv', true);
          } else {
            out.counter = bufferMember(d, 'counter', true);
            out.length = intMember(d, 'length', true, 255);
          }
        }
        break;
      case 'PBKDF2':
        if (op === 'deriveBits') {
          out.hash = hash();
          out.iterations = intMember(d, 'iterations', true, 0xffffffff);
          out.salt = bufferMember(d, 'salt', true);
        }
        break;
      case 'HKDF':
        if (op === 'deriveBits') {
          out.hash = hash();
          out.info = bufferMember(d, 'info', true);
          out.salt = bufferMember(d, 'salt', true);
        }
        break;
      case 'RSASSA-PKCS1-v1_5':
      case 'RSA-PSS':
      case 'RSA-OAEP':
        if (op === 'generateKey') {
          // RsaKeyGenParams members first, then RsaHashedKeyGenParams'.
          out.modulusLength = intMember(d, 'modulusLength', true, 0xffffffff);
          out.publicExponent = bigIntegerMember(d, 'publicExponent');
          out.hash = hash();
        } else if (op === 'importKey') {
          out.hash = hash();
        } else if (name === 'RSA-PSS' && (op === 'sign' || op === 'verify')) {
          out.saltLength = intMember(d, 'saltLength', true, 0xffffffff);
        } else if (name === 'RSA-OAEP' && (op === 'encrypt' || op === 'decrypt')) {
          out.label = bufferMember(d, 'label', false);
        }
        break;
      case 'ECDSA':
      case 'ECDH':
        if (op === 'generateKey' || op === 'importKey') {
          out.namedCurve = stringMember(d, 'namedCurve');
        } else if (name === 'ECDSA' && (op === 'sign' || op === 'verify')) {
          out.hash = hash();
        } else if (name === 'ECDH' && op === 'deriveBits') {
          out.public = keyMember(d, 'public');
        }
        break;
      case 'X25519':
        if (op === 'deriveBits') out.public = keyMember(d, 'public');
        break;
      default:
        break;
    }
    return out;
  }

  const blockBits = (hash) => (hash === 'SHA-384' || hash === 'SHA-512' ? 1024 : 512);
  const hashJwk = { 'SHA-1': 'HS1', 'SHA-256': 'HS256', 'SHA-384': 'HS384', 'SHA-512': 'HS512' };
  const aesJwk = (name, bits) => 'A' + bits + { 'AES-GCM': 'GCM', 'AES-CBC': 'CBC', 'AES-CTR': 'CTR', 'AES-KW': 'KW' }[name];
  const rsaJwk = (name, hash) => {
    const bits = hash.slice(4);
    if (name === 'RSA-OAEP') return hash === 'SHA-1' ? 'RSA-OAEP' : 'RSA-OAEP-' + bits;
    return (name === 'RSA-PSS' ? 'PS' : 'RS') + bits;
  };
  const EC_JWK_ALG = { ES256: 'P-256', ES384: 'P-384', ES512: 'P-521' };

  function allowedUsages(name) {
    if (name === 'HMAC') return ['sign', 'verify'];
    if (name === 'PBKDF2' || name === 'HKDF') return ['deriveKey', 'deriveBits'];
    if (name === 'AES-KW') return ['wrapKey', 'unwrapKey'];
    if (KEY_USAGES[name]) return KEY_USAGES[name][0].concat(KEY_USAGES[name][1]);
    return ['encrypt', 'decrypt', 'wrapKey', 'unwrapKey'];
  }

  function usageList(usages, name) {
    if (usages === null || typeof usages !== 'object' || typeof usages[Symbol.iterator] !== 'function') {
      throw new TypeError('The key usages must be a sequence');
    }
    const list = [];
    for (const u of usages) {
      const s = String(u);
      if (!USAGES.includes(s)) throw new TypeError("'" + s + "' is not a valid KeyUsage");
      list.push(s);
    }
    const allowed = allowedUsages(name);
    for (const u of list) {
      if (!allowed.includes(u)) throw fail('SyntaxError', "Cannot create a key with the '" + u + "' usage");
    }
    return USAGES.filter((u) => list.includes(u));
  }

  const onlyUsages = (usages, allowed, what) => {
    for (const u of usages) {
      if (!allowed.includes(u)) throw fail('SyntaxError', "Cannot create " + what + " with the '" + u + "' usage");
    }
  };

  const newKey = (extractable, algorithm, usages, data) =>
    new CryptoKey(TOKEN, 'secret', !!extractable, algorithm, usages, data);

  function importRaw(alg, data, extractable, usages) {
    const n = u8(data).length;
    switch (alg.name) {
      case 'HMAC': {
        if (n === 0) throw fail('DataError', 'The key data is empty');
        let length = n * 8;
        if (alg.length !== undefined) {
          if (alg.length > length || alg.length <= length - 8) {
            throw fail('DataError', 'The key length does not match the key data');
          }
          length = alg.length;
        }
        if (!usages.length) throw fail('SyntaxError', 'The key usages must not be empty');
        return newKey(extractable, { name: 'HMAC', hash: alg.hash, length }, usages, data);
      }
      case 'PBKDF2':
      case 'HKDF':
        if (extractable) throw fail('SyntaxError', alg.name + ' keys cannot be extractable');
        if (!usages.length) throw fail('SyntaxError', 'The key usages must not be empty');
        return newKey(false, { name: alg.name }, usages, data);
      default:
        if (n !== 16 && n !== 24 && n !== 32) throw fail('DataError', 'AES keys are 128, 192 or 256 bits');
        if (!usages.length) throw fail('SyntaxError', 'The key usages must not be empty');
        return newKey(extractable, { name: alg.name, length: n * 8 }, usages, data);
    }
  }

  // The JWK checks shared by every key type: `use`, `key_ops`, `ext`.
  function checkJwkCommon(jwk, extractable, usages, use) {
    if (usages.length && jwk.use !== undefined && jwk.use !== use) {
      throw fail('DataError', "The JWK 'use' member does not allow these usages");
    }
    if (jwk.key_ops !== undefined) {
      const ops = Array.from(jwk.key_ops, String);
      if (new Set(ops).size !== ops.length) throw fail('DataError', "The JWK 'key_ops' member has duplicates");
      if (usages.some((u) => !ops.includes(u))) throw fail('DataError', "The JWK 'key_ops' member does not allow these usages");
    }
    if (jwk.ext === false && extractable) throw fail('DataError', 'The JWK is not extractable');
  }

  function importJwk(alg, jwk, extractable, usages) {
    if (jwk === null || typeof jwk !== 'object') throw new TypeError('The key data must be a JsonWebKey');
    if (alg.name === 'PBKDF2' || alg.name === 'HKDF') {
      throw fail('NotSupportedError', alg.name + ' keys can only be imported in the raw format');
    }
    if (KEY_USAGES[alg.name]) return importAsym('jwk', alg, jwk, extractable, usages);
    if (jwk.kty !== 'oct') throw fail('DataError', "The JWK 'kty' member must be 'oct'");
    if (jwk.k === undefined) throw fail('DataError', "The JWK 'k' member is missing");
    const data = fromB64url(jwk.k);
    const bits = u8(data).length * 8;
    if (alg.name === 'HMAC') {
      if (jwk.alg !== undefined && jwk.alg !== hashJwk[alg.hash]) {
        throw fail('DataError', "The JWK 'alg' member does not match the hash");
      }
    } else {
      if (bits !== 128 && bits !== 192 && bits !== 256) throw fail('DataError', 'AES keys are 128, 192 or 256 bits');
      if (jwk.alg !== undefined && jwk.alg !== aesJwk(alg.name, bits)) {
        throw fail('DataError', "The JWK 'alg' member does not match the algorithm");
      }
    }
    checkJwkCommon(jwk, extractable, usages, alg.name === 'HMAC' ? 'sig' : 'enc');
    return importRaw(alg, data, extractable, usages);
  }

  // The JWK members of each key family, in the order the natives use.
  const JWK_MEMBERS = {
    RSA: ['n', 'e', 'd', 'p', 'q', 'dp', 'dq', 'qi'],
    EC: ['x', 'y', 'd'],
    OKP: ['x', 'd'],
  };
  const ktyOf = (name) => (RSA.includes(name) ? 'RSA' : name === 'ECDSA' || name === 'ECDH' ? 'EC' : 'OKP');

  // The public algorithm record of an asymmetric key.
  function asymAlgorithm(alg, type, der) {
    if (RSA.includes(alg.name)) {
      const [bits, e] = check(N.rsaInfo(type, der));
      return { name: alg.name, modulusLength: bits, publicExponent: e, hash: alg.hash };
    }
    if (alg.namedCurve !== undefined) return { name: alg.name, namedCurve: alg.namedCurve };
    return { name: alg.name };
  }

  // importKey for RSA, EC and OKP keys.
  function importAsym(format, alg, keyData, extractable, usages) {
    const [privateUsages, publicUsages] = KEY_USAGES[alg.name];
    const kty = ktyOf(alg.name);
    if (kty === 'EC' && !CURVES.includes(alg.namedCurve)) {
      throw fail('NotSupportedError', "The named curve '" + alg.namedCurve + "' is not supported");
    }
    let r;
    if (format === 'jwk') {
      const isPrivate = keyData.d !== undefined;
      onlyUsages(usages, isPrivate ? privateUsages : publicUsages, isPrivate ? 'a private key' : 'a public key');
      if (keyData.kty !== kty) throw fail('DataError', "The JWK 'kty' member must be '" + kty + "'");
      if (kty === 'EC' && keyData.crv !== alg.namedCurve) throw fail('DataError', "The JWK 'crv' member does not match the named curve");
      if (kty === 'OKP' && keyData.crv !== alg.name) throw fail('DataError', "The JWK 'crv' member must be '" + alg.name + "'");
      const use = alg.name === 'RSA-OAEP' || alg.name === 'ECDH' || alg.name === 'X25519' ? 'enc' : 'sig';
      checkJwkCommon(keyData, extractable, usages, use);
      if (keyData.alg !== undefined) {
        const a = String(keyData.alg);
        if (kty === 'RSA' && a !== rsaJwk(alg.name, alg.hash)) {
          throw fail('DataError', "The JWK 'alg' member does not match the algorithm");
        }
        if (alg.name === 'ECDSA' && EC_JWK_ALG[a] !== undefined && EC_JWK_ALG[a] !== alg.namedCurve) {
          throw fail('DataError', "The JWK 'alg' member does not match the named curve");
        }
        if (alg.name === 'Ed25519' && a !== 'Ed25519' && a !== 'EdDSA') {
          throw fail('DataError', "The JWK 'alg' member must be 'Ed25519' or 'EdDSA'");
        }
      }
      if (kty === 'RSA' && keyData.oth !== undefined) {
        throw fail('NotSupportedError', 'Multi-prime RSA keys are not supported');
      }
      const parts = JWK_MEMBERS[kty].map((m) => (keyData[m] === undefined ? undefined : fromB64url(keyData[m])));
      r = N.asymImport(family(alg.name), alg.namedCurve, 'jwk', parts);
    } else {
      const data = bytes(keyData, 'The key data');
      if (format === 'pkcs8') {
        onlyUsages(usages, privateUsages, 'a private key');
      } else if (format === 'spki' || kty !== 'RSA') {
        onlyUsages(usages, publicUsages, 'a public key');
      } else {
        throw fail('NotSupportedError', "The 'raw' format is not supported for " + alg.name + ' keys');
      }
      r = N.asymImport(family(alg.name), alg.namedCurve, format, data);
    }
    const [type, der] = check(r);
    if (type === 'private' && !usages.length) throw fail('SyntaxError', 'The key usages must not be empty');
    return new CryptoKey(TOKEN, type, !!extractable, asymAlgorithm(alg, type, der), usages, der);
  }

  function importKey(format, keyData, algorithm, extractable, keyUsages) {
    format = String(format);
    if (!['raw', 'jwk', 'spki', 'pkcs8'].includes(format)) throw new TypeError("'" + format + "' is not a valid KeyFormat");
    const alg = normalize(algorithm, 'importKey');
    const usages = usageList(keyUsages, alg.name);
    if (format === 'jwk') return importJwk(alg, keyData, extractable, usages);
    if (KEY_USAGES[alg.name]) return importAsym(format, alg, keyData, extractable, usages);
    if (format === 'raw') return importRaw(alg, bytes(keyData, 'The key data'), extractable, usages);
    throw fail('NotSupportedError', "The '" + format + "' format is not supported for " + alg.name + ' keys');
  }

  function exportAsym(format, s) {
    const name = s.algorithm.name;
    const kty = ktyOf(name);
    const fam = family(name);
    if (format === 'spki' || format === 'pkcs8') {
      if (s.type !== (format === 'spki' ? 'public' : 'private')) {
        throw fail('InvalidAccessError', "Only " + (format === 'spki' ? 'public' : 'private') + " keys can be exported as " + format);
      }
      return s.data.slice(0);
    }
    if (format === 'raw') {
      if (kty === 'RSA') throw fail('NotSupportedError', "The 'raw' format is not supported for " + name + ' keys');
      if (s.type !== 'public') throw fail('InvalidAccessError', "Only public keys can be exported as raw");
      return check(N.asymExport(fam, s.algorithm.namedCurve, s.type, s.data, 'raw'));
    }
    const parts = check(N.asymExport(fam, s.algorithm.namedCurve, s.type, s.data, 'jwk'));
    const jwk = { kty };
    if (kty === 'EC') jwk.crv = s.algorithm.namedCurve;
    if (kty === 'OKP') jwk.crv = name;
    JWK_MEMBERS[kty].forEach((m, i) => {
      if (i < parts.length) jwk[m] = b64url(parts[i]);
    });
    if (kty === 'RSA') jwk.alg = rsaJwk(name, s.algorithm.hash);
    if (name === 'Ed25519') jwk.alg = 'Ed25519';
    jwk.key_ops = s.usages.slice();
    jwk.ext = s.extractable;
    return jwk;
  }

  function exportKey(format, key) {
    format = String(format);
    if (!['raw', 'jwk', 'spki', 'pkcs8'].includes(format)) throw new TypeError("'" + format + "' is not a valid KeyFormat");
    const s = keySlot(key);
    const name = s.algorithm.name;
    if (name === 'PBKDF2' || name === 'HKDF') throw fail('NotSupportedError', name + ' keys cannot be exported');
    if (!s.extractable) throw fail('InvalidAccessError', 'The key is not extractable');
    if (KEY_USAGES[name]) return exportAsym(format, s);
    if (format === 'raw') return s.data.slice(0);
    if (format === 'jwk') {
      const jwk = { kty: 'oct', k: b64url(s.data) };
      jwk.alg = name === 'HMAC' ? hashJwk[s.algorithm.hash] : aesJwk(name, s.algorithm.length);
      jwk.key_ops = s.usages.slice();
      jwk.ext = true;
      return jwk;
    }
    throw fail('NotSupportedError', "The '" + format + "' format is not supported for " + name + ' keys');
  }

  function generateAsym(alg, extractable, usages) {
    const [privateAllowed, publicAllowed] = KEY_USAGES[alg.name];
    const fam = family(alg.name);
    let bits = 0;
    let exponent;
    if (fam === 'RSA') {
      bits = alg.modulusLength;
      exponent = alg.publicExponent;
      const e = Array.from(u8(exponent)).reduce((a, b) => a * 256 + b, 0);
      if (bits < 1024 || bits > 8192 || bits % 8 !== 0) {
        throw fail('OperationError', 'The RSA modulus length must be a multiple of 8 from 1024 to 8192 bits');
      }
      if (e !== 3 && e !== 65537) throw fail('OperationError', 'The RSA public exponent must be 3 or 65537');
    } else if (alg.namedCurve !== undefined && !CURVES.includes(alg.namedCurve)) {
      throw fail('NotSupportedError', "The named curve '" + alg.namedCurve + "' is not supported");
    }
    const privateUsages = usages.filter((u) => privateAllowed.includes(u));
    const publicUsages = usages.filter((u) => publicAllowed.includes(u));
    if (!privateUsages.length) throw fail('SyntaxError', 'The private key usages must not be empty');
    const [privateDer, publicDer] = check(N.asymGenerate(fam, alg.namedCurve, bits, exponent));
    const algorithm = fam === 'RSA'
      ? { name: alg.name, modulusLength: bits, publicExponent: exponent, hash: alg.hash }
      : asymAlgorithm(alg, 'public', publicDer);
    return {
      publicKey: new CryptoKey(TOKEN, 'public', true, algorithm, publicUsages, publicDer),
      privateKey: new CryptoKey(TOKEN, 'private', !!extractable, algorithm, privateUsages, privateDer),
    };
  }

  function generateKey(algorithm, extractable, keyUsages) {
    const alg = normalize(algorithm, 'generateKey');
    const usages = usageList(keyUsages, alg.name);
    if (KEY_USAGES[alg.name]) return generateAsym(alg, extractable, usages);
    let bits;
    if (alg.name === 'HMAC') {
      bits = alg.length === undefined ? blockBits(alg.hash) : alg.length;
      if (bits === 0) throw fail('OperationError', 'The key length must not be 0');
    } else {
      bits = alg.length;
      if (bits !== 128 && bits !== 192 && bits !== 256) throw fail('OperationError', 'AES keys are 128, 192 or 256 bits');
    }
    if (!usages.length) throw fail('SyntaxError', 'The key usages must not be empty');
    const data = check(N.random(Math.ceil(bits / 8)));
    const a = alg.name === 'HMAC' ? { name: 'HMAC', hash: alg.hash, length: bits } : { name: alg.name, length: bits };
    return newKey(extractable, a, usages, data);
  }

  function useKey(key, alg, usage) {
    const s = keySlot(key);
    if (s.algorithm.name !== alg.name) {
      throw fail('InvalidAccessError', "The key's algorithm (" + s.algorithm.name + ') does not match ' + alg.name);
    }
    if (!s.usages.includes(usage)) throw fail('InvalidAccessError', "The key does not allow the '" + usage + "' usage");
    return s;
  }

  const needType = (s, type) => {
    if (s.type !== type) throw fail('InvalidAccessError', 'The operation needs a ' + type + ' key');
  };

  function cipher(encrypt, alg, s, data) {
    if (alg.name === 'RSA-OAEP') {
      needType(s, encrypt ? 'public' : 'private');
      return check(N.rsaOaep(encrypt, s.algorithm.hash, s.data, data, alg.label));
    }
    if (alg.name === 'AES-KW') return check(N.aes('AES-KW', encrypt, s.data, undefined, data, undefined, 0));
    if (alg.name === 'AES-GCM') {
      if (![32, 64, 96, 104, 112, 120, 128].includes(alg.tagLength)) throw fail('OperationError', 'Invalid AES-GCM tag length');
      return check(N.aes('AES-GCM', encrypt, s.data, alg.iv, data, alg.additionalData, alg.tagLength));
    }
    if (alg.name === 'AES-CBC') {
      if (u8(alg.iv).length !== 16) throw fail('OperationError', 'The AES-CBC IV must be 16 bytes');
      return check(N.aes('AES-CBC', encrypt, s.data, alg.iv, data, undefined, 0));
    }
    if (u8(alg.counter).length !== 16) throw fail('OperationError', 'The AES-CTR counter must be 16 bytes');
    if (alg.length === 0 || alg.length > 128) throw fail('OperationError', 'The AES-CTR counter length must be 1 to 128');
    return check(N.aes('AES-CTR', encrypt, s.data, alg.counter, data, undefined, alg.length));
  }

  // The hash and RSA-PSS salt length of a signature operation.
  const sigParams = (alg, s) => [
    RSA.includes(alg.name) ? s.algorithm.hash : alg.hash,
    alg.name === 'RSA-PSS' ? alg.saltLength : -1,
  ];

  function sign(alg, s, data) {
    if (alg.name === 'HMAC') return check(N.hmac(s.algorithm.hash, s.data, data));
    needType(s, 'private');
    const [hash, salt] = sigParams(alg, s);
    return check(N.asymSign(family(alg.name), s.algorithm.namedCurve, hash, salt, s.data, data));
  }

  function verify(alg, s, sig, data) {
    if (alg.name === 'HMAC') return N.hmacVerify(s.algorithm.hash, s.data, data, sig);
    needType(s, 'public');
    const [hash, salt] = sigParams(alg, s);
    const r = N.asymVerify(family(alg.name), s.algorithm.namedCurve, hash, salt, s.data, sig, data);
    return typeof r === 'boolean' ? r : check(r);
  }

  function deriveBits(alg, s, length) {
    if (alg.name === 'ECDH' || alg.name === 'X25519') {
      needType(s, 'private');
      const p = keySlot(alg.public);
      if (p.type !== 'public') throw fail('InvalidAccessError', "The 'public' member must be a public key");
      if (p.algorithm.name !== s.algorithm.name) {
        throw fail('InvalidAccessError', "The 'public' key is not an " + s.algorithm.name + ' key');
      }
      if (p.algorithm.namedCurve !== s.algorithm.namedCurve) {
        throw fail('InvalidAccessError', "The 'public' key is on a different curve");
      }
      const secret = check(N.asymDerive(alg.name, s.algorithm.namedCurve, s.data, p.data));
      if (length === null) return secret;
      if (length > secret.byteLength * 8) throw fail('OperationError', 'The length is too large');
      const out = new Uint8Array(secret.slice(0, Math.ceil(length / 8)));
      if (length % 8) out[out.length - 1] &= 0xff << (8 - (length % 8));
      return out.buffer;
    }
    if (length === null || length === undefined) {
      throw fail('OperationError', 'The length must be given');
    }
    if (alg.name === 'PBKDF2') {
      if (length % 8 !== 0) throw fail('OperationError', 'The length must be a multiple of 8');
      if (alg.iterations === 0) throw fail('OperationError', 'The iteration count must not be 0');
      if (length === 0) return new ArrayBuffer(0);
      return check(N.pbkdf2(alg.hash, s.data, alg.salt, alg.iterations, length));
    }
    if (length % 8 !== 0) throw fail('OperationError', 'The length must be a multiple of 8');
    return check(N.hkdf(alg.hash, s.data, alg.salt, alg.info, length));
  }

  // https://w3c.github.io/webcrypto/#dfn-get-key-length (null for KDFs)
  function keyLength(alg) {
    if (alg.name === 'HMAC') {
      if (alg.length === undefined) return blockBits(alg.hash);
      if (alg.length === 0) throw new TypeError('The HMAC key length must not be 0');
      return alg.length;
    }
    if (alg.name === 'HKDF' || alg.name === 'PBKDF2') return null;
    if (alg.length !== 128 && alg.length !== 192 && alg.length !== 256) {
      throw fail('OperationError', 'AES keys are 128, 192 or 256 bits');
    }
    return alg.length;
  }

  const args = (a, n, name) => {
    if (a.length < n) {
      throw new TypeError("Failed to execute '" + name + "' on 'SubtleCrypto': " + n + ' arguments required, but only ' + a.length + ' present.');
    }
  };
  const run = (self, f) =>
    new Promise((resolve) => {
      if (!(self instanceof SubtleCrypto)) throw new TypeError('Illegal invocation');
      resolve(f());
    });

  class SubtleCrypto {
    constructor(token) {
      if (token !== TOKEN) illegal();
    }
    digest(algorithm, data) {
      const a = arguments;
      return run(this, () => {
        args(a, 2, 'digest');
        const alg = normalize(algorithm, 'digest');
        return check(N.digest(alg.name, bytes(data)));
      });
    }
    importKey(format, keyData, algorithm, extractable, keyUsages) {
      const a = arguments;
      return run(this, () => {
        args(a, 5, 'importKey');
        return importKey(format, keyData, algorithm, extractable, keyUsages);
      });
    }
    exportKey(format, key) {
      const a = arguments;
      return run(this, () => {
        args(a, 2, 'exportKey');
        return exportKey(format, key);
      });
    }
    generateKey(algorithm, extractable, keyUsages) {
      const a = arguments;
      return run(this, () => {
        args(a, 3, 'generateKey');
        return generateKey(algorithm, extractable, keyUsages);
      });
    }
    sign(algorithm, key, data) {
      const a = arguments;
      return run(this, () => {
        args(a, 3, 'sign');
        const alg = normalize(algorithm, 'sign');
        const d = bytes(data);
        return sign(alg, useKey(key, alg, 'sign'), d);
      });
    }
    verify(algorithm, key, signature, data) {
      const a = arguments;
      return run(this, () => {
        args(a, 4, 'verify');
        const alg = normalize(algorithm, 'verify');
        const sig = bytes(signature);
        const d = bytes(data);
        return verify(alg, useKey(key, alg, 'verify'), sig, d);
      });
    }
    encrypt(algorithm, key, data) {
      const a = arguments;
      return run(this, () => {
        args(a, 3, 'encrypt');
        const alg = normalize(algorithm, 'encrypt');
        const d = bytes(data);
        return cipher(true, alg, useKey(key, alg, 'encrypt'), d);
      });
    }
    decrypt(algorithm, key, data) {
      const a = arguments;
      return run(this, () => {
        args(a, 3, 'decrypt');
        const alg = normalize(algorithm, 'decrypt');
        const d = bytes(data);
        return cipher(false, alg, useKey(key, alg, 'decrypt'), d);
      });
    }
    deriveBits(algorithm, baseKey, length) {
      const a = arguments;
      return run(this, () => {
        args(a, 2, 'deriveBits');
        const alg = normalize(algorithm, 'deriveBits');
        // `optional unsigned long? length = null` with [EnforceRange].
        let len = null;
        if (length !== undefined && length !== null) {
          const n = Math.trunc(Number(length));
          if (!Number.isFinite(n) || n < 0 || n > 0xffffffff) {
            throw new TypeError('The length is out of the range of unsigned long');
          }
          len = n;
        }
        return deriveBits(alg, useKey(baseKey, alg, 'deriveBits'), len);
      });
    }
    deriveKey(algorithm, baseKey, derivedKeyType, extractable, keyUsages) {
      const a = arguments;
      return run(this, () => {
        args(a, 5, 'deriveKey');
        const alg = normalize(algorithm, 'deriveBits');
        const importAlg = normalize(derivedKeyType, 'importKey');
        const length = keyLength(normalize(derivedKeyType, 'getKeyLength'));
        const s = useKey(baseKey, alg, 'deriveKey');
        const bits = deriveBits(alg, s, length);
        return importKey('raw', bits, importAlg, extractable, keyUsages);
      });
    }
    wrapKey(format, key, wrappingKey, wrapAlgorithm) {
      const a = arguments;
      return run(this, () => {
        args(a, 4, 'wrapKey');
        let alg;
        try {
          alg = normalize(wrapAlgorithm, 'wrapKey');
        } catch (e) {
          alg = normalize(wrapAlgorithm, 'encrypt');
        }
        const s = useKey(wrappingKey, alg, 'wrapKey');
        let exported = exportKey(format, key);
        if (String(format) === 'jwk') exported = utf8(JSON.stringify(exported));
        return cipher(true, alg, s, exported);
      });
    }
    unwrapKey(format, wrappedKey, unwrappingKey, unwrapAlgorithm, unwrappedKeyAlgorithm, extractable, keyUsages) {
      const a = arguments;
      return run(this, () => {
        args(a, 7, 'unwrapKey');
        let alg;
        try {
          alg = normalize(unwrapAlgorithm, 'unwrapKey');
        } catch (e) {
          alg = normalize(unwrapAlgorithm, 'decrypt');
        }
        const d = bytes(wrappedKey);
        const s = useKey(unwrappingKey, alg, 'unwrapKey');
        let key = cipher(false, alg, s, d);
        if (String(format) === 'jwk') {
          try {
            key = JSON.parse(new TextDecoder().decode(key));
          } catch (e) {
            throw fail('DataError', 'The unwrapped key is not a valid JWK');
          }
        }
        return importKey(format, key, unwrappedKeyAlgorithm, extractable, keyUsages);
      });
    }
  }
  def(SubtleCrypto.prototype, Symbol.toStringTag, { value: 'SubtleCrypto', enumerable: false });

  const subtle = new SubtleCrypto(TOKEN);
  const crypto = new Crypto(TOKEN);
  for (const C of [Crypto, SubtleCrypto, CryptoKey]) {
    for (const name of Object.getOwnPropertyNames(C.prototype)) {
      if (name === 'constructor') continue;
      const d = Object.getOwnPropertyDescriptor(C.prototype, name);
      d.enumerable = true;
      Object.defineProperty(C.prototype, name, d);
    }
  }
  // Structured clone (CryptoKey is [Serializable]): workers.js, frames.js
  // and storage.js call this hook. A key's slots travel sealed in an opaque
  // native object, so script never sees a non-extractable key's bytes.
  const algorithmJson = (a) => JSON.stringify(a.publicExponent
    ? Object.assign({}, a, { publicExponent: Array.from(u8(a.publicExponent)) }) : a);
  Object.defineProperty(G, '__rustomiumCryptoClone', {
    value: Object.freeze({
      serialize(v) {
        const s = v !== null && typeof v === 'object' ? keys.get(v) : undefined;
        if (!s) return undefined;
        return N.seal(s.type, s.extractable, algorithmJson(s.algorithm), s.usages.join(','), s.data);
      },
      deserialize(sealed) {
        const r = N.unseal(sealed);
        if (!r) throw fail('DataCloneError', 'Invalid serialized CryptoKey.');
        const a = JSON.parse(r[2]);
        if (a.publicExponent) a.publicExponent = new Uint8Array(a.publicExponent).buffer;
        return new CryptoKey(TOKEN, r[0], r[1], a, r[3] ? r[3].split(',') : [], r[4]);
      },
    }),
    configurable: true,
    enumerable: false,
    writable: false,
  });
  global('Crypto', Crypto);
  global('SubtleCrypto', SubtleCrypto);
  global('CryptoKey', CryptoKey);
  def(G, 'crypto', { get: () => crypto });
})
