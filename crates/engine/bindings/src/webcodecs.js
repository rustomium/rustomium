// WebCodecs (see webcodecs.rs): VideoFrame, AudioData, EncodedVideoChunk,
// EncodedAudioChunk, VideoColorSpace, VideoDecoder, VideoEncoder,
// AudioDecoder, AudioEncoder and ImageDecoder, in window and dedicated
// worker realms. Pictures and samples live in the realm (as bytes); the
// codecs run in the media process (media jobs: never in the renderer).
// Runs once per realm (loaded on first use) and receives its natives as
// `N`.
// https://w3c.github.io/webcodecs/
(function (N) {
  'use strict';
  const G = globalThis;
  const def = (o, name, desc) =>
    Object.defineProperty(o, name, Object.assign({ configurable: true, enumerable: true }, desc));
  const global = (name, value) =>
    Object.defineProperty(G, name, { value, writable: true, configurable: true, enumerable: false });
  const tag = (C, name) =>
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
  const fail = (message, name) => new DOMException(message, name);
  const illegal = () => new TypeError('Illegal constructor');
  const brand = (map, o, iface) => {
    const s = map.get(o);
    if (!s) throw new TypeError(`Illegal invocation (${iface})`);
    return s;
  };
  const queueTask = (fn) => G.setTimeout(fn, 0);
  const handler = (P, type) => {
    const slot = new WeakMap();
    def(P, 'on' + type, {
      get() { const h = slot.get(this); return h ? h.fn : null; },
      set(v) {
        const old = slot.get(this);
        if (old) this.removeEventListener(type, old.listener);
        if (typeof v === 'function' || (v !== null && typeof v === 'object')) {
          const fn = v;
          const listener = function (e) { if (typeof fn === 'function') return fn.call(this, e); };
          slot.set(this, { fn, listener });
          this.addEventListener(type, listener);
        } else {
          slot.delete(this);
        }
      },
    });
  };

  // ------------------------------------------------------------ WebIDL helpers
  const dict = (v, where, what) => {
    if (v === undefined || v === null) return {};
    if (typeof v !== 'object' && typeof v !== 'function') throw new TypeError(`${where}: The provided value is not of type '${what}'.`);
    return v;
  };
  // [EnforceRange] integer conversions.
  const enforce = (v, where, member, min, max) => {
    const n = Number(v);
    if (!Number.isFinite(n)) throw new TypeError(`${where}: ${member} is not a finite number.`);
    const t = Math.trunc(n);
    if (t < min || t > max) throw new TypeError(`${where}: ${member} is outside the accepted range.`);
    return t === 0 ? 0 : t;
  };
  const U32 = 0xffffffff;
  const U64 = Number.MAX_SAFE_INTEGER;
  const I64 = Number.MAX_SAFE_INTEGER;
  // `long long` (no [EnforceRange]): wraps like WebIDL (within doubles).
  const longLong = (v) => {
    const n = Number(v);
    if (!Number.isFinite(n)) return 0;
    const t = Math.trunc(n);
    return t === 0 ? 0 : t;
  };
  const enumOf = (v, values, where, type) => {
    const s = String(v);
    if (!values.includes(s)) throw new TypeError(`${where}: The provided value '${s}' is not a valid enum value of type ${type}.`);
    return s;
  };
  const isDetached = (buf) => {
    try { return buf.detached === true || (buf.byteLength === 0 && (() => { try { new Uint8Array(buf); return false; } catch (e) { return true; } })()); } catch (e) { return true; }
  };
  // The bytes of a BufferSource (a view of them, not a copy); null when it
  // is not one.
  const bytesOf = (v) => {
    if (v instanceof ArrayBuffer || (typeof SharedArrayBuffer === 'function' && v instanceof SharedArrayBuffer)) {
      if (v.detached) return new Uint8Array(0);
      return new Uint8Array(v);
    }
    if (ArrayBuffer.isView(v)) {
      if (v.buffer.detached) return new Uint8Array(0);
      return new Uint8Array(v.buffer, v.byteOffset, v.byteLength);
    }
    return null;
  };
  const isBufferSource = (v) => v instanceof ArrayBuffer ||
    (typeof SharedArrayBuffer === 'function' && v instanceof SharedArrayBuffer) || ArrayBuffer.isView(v);
  const detachedSource = (v) => (v instanceof ArrayBuffer && v.detached) || (ArrayBuffer.isView(v) && v.buffer.detached);
  const copyBytes = (v) => bytesOf(v).slice();
  // `transfer`: the buffers are detached after their bytes were taken.
  const checkTransfer = (list, where) => {
    if (list === undefined) return [];
    if (list === null || typeof list !== 'object' || typeof list[Symbol.iterator] !== 'function') throw new TypeError(`${where}: transfer is not a sequence.`);
    const out = Array.from(list);
    for (const b of out) {
      if (!(b instanceof ArrayBuffer)) throw new TypeError(`${where}: transfer contains a value that is not an ArrayBuffer.`);
    }
    for (let i = 0; i < out.length; i++) {
      if (out.indexOf(out[i]) !== i) throw fail(`${where}: transfer contains duplicate buffers.`, 'DataCloneError');
      if (out[i].detached) throw fail(`${where}: transfer contains a detached buffer.`, 'DataCloneError');
    }
    return out;
  };
  const detachAll = (list) => {
    for (const b of list) {
      try { if (!b.detached) b.transfer(); } catch (e) { /* not detachable */ }
    }
  };

  // ------------------------------------------------------------ DOMRectReadOnly
  const rect = (x, y, w, h) => new G.DOMRectReadOnly(x, y, w, h);

  // ------------------------------------------------------------ VideoColorSpace
  const PRIMARIES = ['bt709', 'bt470bg', 'smpte170m', 'bt2020', 'smpte432'];
  const TRANSFERS = ['bt709', 'smpte170m', 'iec61966-2-1', 'linear', 'pq', 'hlg'];
  const MATRICES = ['rgb', 'bt709', 'bt470bg', 'smpte170m', 'bt2020-ncl'];
  const CS = new WeakMap();
  const parseColorSpace = (init, where) => {
    const o = dict(init, where, 'VideoColorSpaceInit');
    const fullRange = o.fullRange;
    const matrix = o.matrix;
    const primaries = o.primaries;
    const transfer = o.transfer;
    return {
      fullRange: fullRange === undefined || fullRange === null ? null : !!fullRange,
      matrix: matrix === undefined || matrix === null ? null : enumOf(matrix, MATRICES, where, 'VideoMatrixCoefficients'),
      primaries: primaries === undefined || primaries === null ? null : enumOf(primaries, PRIMARIES, where, 'VideoColorPrimaries'),
      transfer: transfer === undefined || transfer === null ? null : enumOf(transfer, TRANSFERS, where, 'VideoTransferCharacteristics'),
    };
  };
  class VideoColorSpace {
    constructor(init) {
      CS.set(this, parseColorSpace(init, "Failed to construct 'VideoColorSpace'"));
    }
    get primaries() { return brand(CS, this, 'VideoColorSpace').primaries; }
    get transfer() { return brand(CS, this, 'VideoColorSpace').transfer; }
    get matrix() { return brand(CS, this, 'VideoColorSpace').matrix; }
    get fullRange() { return brand(CS, this, 'VideoColorSpace').fullRange; }
    toJSON() {
      const s = brand(CS, this, 'VideoColorSpace');
      return { primaries: s.primaries, transfer: s.transfer, matrix: s.matrix, fullRange: s.fullRange };
    }
  }
  tag(VideoColorSpace, 'VideoColorSpace');
  global('VideoColorSpace', VideoColorSpace);
  const colorSpaceOf = (c) => { const v = new VideoColorSpace(); CS.set(v, Object.assign({}, c)); return v; };

  // ------------------------------------------------------------ Encoded chunks
  const CHUNK = new WeakMap();
  const chunkInit = (init, where) => {
    if (init === undefined || init === null || typeof init !== 'object') throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
    // Members in lexicographic order.
    const data = init.data;
    if (data === undefined) throw new TypeError(`${where}: required member data is undefined.`);
    if (!isBufferSource(data)) throw new TypeError(`${where}: member data is not of type BufferSource.`);
    const duration = init.duration === undefined ? null : enforce(init.duration, where, 'duration', 0, U64);
    if (init.timestamp === undefined) throw new TypeError(`${where}: required member timestamp is undefined.`);
    const timestamp = enforce(init.timestamp, where, 'timestamp', -I64, I64);
    const transfer = checkTransfer(init.transfer, where);
    if (init.type === undefined) throw new TypeError(`${where}: required member type is undefined.`);
    const type = enumOf(init.type, ['key', 'delta'], where, 'EncodedChunkType');
    const bytes = copyBytes(data);
    detachAll(transfer);
    return { type, timestamp, duration, bytes };
  };
  const chunkCopyTo = (s, destination, iface) => {
    const where = `Failed to execute 'copyTo' on '${iface}'`;
    if (!isBufferSource(destination)) throw new TypeError(`${where}: parameter 1 is not of type 'AllowSharedBufferSource'.`);
    if (detachedSource(destination)) throw new TypeError(`${where}: The destination buffer is detached.`);
    const dst = bytesOf(destination);
    if (dst.byteLength < s.bytes.byteLength) throw new TypeError(`${where}: The destination buffer is not large enough.`);
    dst.set(s.bytes);
  };
  class EncodedVideoChunk {
    constructor(init) {
      CHUNK.set(this, chunkInit(init, "Failed to construct 'EncodedVideoChunk'"));
    }
    get type() { return brand(CHUNK, this, 'EncodedVideoChunk').type; }
    get timestamp() { return brand(CHUNK, this, 'EncodedVideoChunk').timestamp; }
    get duration() { return brand(CHUNK, this, 'EncodedVideoChunk').duration; }
    get byteLength() { return brand(CHUNK, this, 'EncodedVideoChunk').bytes.byteLength; }
    copyTo(destination) { chunkCopyTo(brand(CHUNK, this, 'EncodedVideoChunk'), destination, 'EncodedVideoChunk'); }
  }
  tag(EncodedVideoChunk, 'EncodedVideoChunk');
  global('EncodedVideoChunk', EncodedVideoChunk);
  class EncodedAudioChunk {
    constructor(init) {
      CHUNK.set(this, chunkInit(init, "Failed to construct 'EncodedAudioChunk'"));
    }
    get type() { return brand(CHUNK, this, 'EncodedAudioChunk').type; }
    get timestamp() { return brand(CHUNK, this, 'EncodedAudioChunk').timestamp; }
    get duration() { return brand(CHUNK, this, 'EncodedAudioChunk').duration; }
    get byteLength() { return brand(CHUNK, this, 'EncodedAudioChunk').bytes.byteLength; }
    copyTo(destination) { chunkCopyTo(brand(CHUNK, this, 'EncodedAudioChunk'), destination, 'EncodedAudioChunk'); }
  }
  tag(EncodedAudioChunk, 'EncodedAudioChunk');
  global('EncodedAudioChunk', EncodedAudioChunk);
  const makeChunk = (C, s) => { const c = Object.create(C.prototype); CHUNK.set(c, s); return c; };

  // ------------------------------------------------------------ AudioData
  // https://w3c.github.io/webcodecs/#audiodata-interface
  const SAMPLE_FORMATS = ['u8', 's16', 's32', 'f32', 'u8-planar', 's16-planar', 's32-planar', 'f32-planar'];
  const sampleBytes = (f) => (f.startsWith('u8') ? 1 : f.startsWith('s16') ? 2 : 4);
  const planar = (f) => f.endsWith('-planar');
  const baseOf = (f) => f.replace('-planar', '');
  // A typed array reading `bytes` as samples of `base`.
  const samplesView = (bytes, base) => {
    const n = bytes.byteLength / sampleBytes(base);
    const buf = bytes.byteOffset % sampleBytes(base) === 0 ? bytes : bytes.slice();
    switch (base) {
      case 'u8': return new Uint8Array(buf.buffer, buf.byteOffset, n);
      case 's16': return new Int16Array(buf.buffer, buf.byteOffset, n);
      case 's32': return new Int32Array(buf.buffer, buf.byteOffset, n);
      default: return new Float32Array(buf.buffer, buf.byteOffset, n);
    }
  };
  // Sample conversions: integers through a 32-bit integer scale (exact
  // shifts), floats directly.
  const toS32 = { u8: (v) => (v - 128) * 16777216, s16: (v) => v * 65536, s32: (v) => v };
  const fromS32 = {
    u8: (x) => Math.max(0, Math.min(255, Math.floor(x / 16777216) + 128)),
    s16: (x) => Math.max(-32768, Math.min(32767, Math.floor(x / 65536))),
    s32: (x) => x,
  };
  const convertSample = (v, from, to) => {
    if (from === to) return v;
    if (from === 'f32') {
      if (Number.isNaN(v)) v = 0;
      switch (to) {
        case 'u8': return Math.max(0, Math.min(255, Math.floor(v * 128 + 128)));
        case 's16': return Math.max(-32768, Math.min(32767, Math.floor(v * 32768)));
        default: return Math.max(-2147483648, Math.min(2147483647, Math.floor(v * 2147483648)));
      }
    }
    const x = toS32[from](v);
    if (to === 'f32') return x / 2147483648;
    return fromS32[to](x);
  };
  const AD = new WeakMap();
  const adLive = (s, where) => { if (s.closed) throw fail(`${where}: AudioData is closed.`, 'InvalidStateError'); };
  class AudioData {
    constructor(init) {
      const where = "Failed to construct 'AudioData'";
      if (init === undefined || init === null || typeof init !== 'object') throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      const data = init.data;
      if (data === undefined) throw new TypeError(`${where}: required member data is undefined.`);
      if (!isBufferSource(data)) throw new TypeError(`${where}: member data is not of type BufferSource.`);
      if (init.format === undefined) throw new TypeError(`${where}: required member format is undefined.`);
      const format = enumOf(init.format, SAMPLE_FORMATS, where, 'AudioSampleFormat');
      if (init.numberOfChannels === undefined) throw new TypeError(`${where}: required member numberOfChannels is undefined.`);
      const channels = enforce(init.numberOfChannels, where, 'numberOfChannels', 0, U32);
      if (init.numberOfFrames === undefined) throw new TypeError(`${where}: required member numberOfFrames is undefined.`);
      const frames = enforce(init.numberOfFrames, where, 'numberOfFrames', 0, U32);
      if (init.sampleRate === undefined) throw new TypeError(`${where}: required member sampleRate is undefined.`);
      const rate = Math.fround(Number(init.sampleRate));
      if (!Number.isFinite(rate)) throw new TypeError(`${where}: sampleRate is not a finite number.`);
      if (init.timestamp === undefined) throw new TypeError(`${where}: required member timestamp is undefined.`);
      const timestamp = enforce(init.timestamp, where, 'timestamp', -I64, I64);
      const transfer = checkTransfer(init.transfer, where);
      if (!(rate > 0)) throw new TypeError(`${where}: sampleRate must be greater than 0.`);
      if (frames === 0) throw new TypeError(`${where}: numberOfFrames must be greater than 0.`);
      if (channels === 0) throw new TypeError(`${where}: numberOfChannels must be greater than 0.`);
      const need = frames * channels * sampleBytes(format);
      const src = bytesOf(data);
      if (src.byteLength < need) throw new TypeError(`${where}: data is too small for the given format and size.`);
      const bytes = src.slice(0, need);
      detachAll(transfer);
      AD.set(this, { format, rate, frames, channels, timestamp, bytes, closed: false });
    }
    get format() { const s = brand(AD, this, 'AudioData'); return s.closed ? null : s.format; }
    get sampleRate() { const s = brand(AD, this, 'AudioData'); return s.closed ? 0 : s.rate; }
    get numberOfFrames() { const s = brand(AD, this, 'AudioData'); return s.closed ? 0 : s.frames; }
    get numberOfChannels() { const s = brand(AD, this, 'AudioData'); return s.closed ? 0 : s.channels; }
    get duration() { const s = brand(AD, this, 'AudioData'); return s.closed ? 0 : Math.trunc(s.frames / s.rate * 1e6); }
    get timestamp() { return brand(AD, this, 'AudioData').timestamp; }
    allocationSize(options) {
      const where = "Failed to execute 'allocationSize' on 'AudioData'";
      const s = brand(AD, this, 'AudioData');
      adLive(s, where);
      const c = copyOptions(s, options, where);
      return c.count * c.elements * sampleBytes(c.format);
    }
    copyTo(destination, options) {
      const where = "Failed to execute 'copyTo' on 'AudioData'";
      const s = brand(AD, this, 'AudioData');
      if (!isBufferSource(destination)) throw new TypeError(`${where}: parameter 1 is not of type 'AllowSharedBufferSource'.`);
      adLive(s, where);
      const c = copyOptions(s, options, where);
      const size = c.count * c.elements * sampleBytes(c.format);
      const dst = bytesOf(destination);
      if (dst.byteLength < size) throw new RangeError(`${where}: destination is not large enough.`);
      const src = samplesView(s.bytes, baseOf(s.format));
      const out = samplesView(dst.subarray(0, size), baseOf(c.format));
      const from = baseOf(s.format), to = baseOf(c.format);
      const srcPlanar = planar(s.format);
      const read = (frame, ch) => src[srcPlanar ? ch * s.frames + frame : frame * s.channels + ch];
      if (planar(c.format)) {
        for (let i = 0; i < c.count; i++) out[i] = convertSample(read(c.offset + i, c.plane), from, to);
      } else {
        for (let i = 0; i < c.count; i++) {
          for (let ch = 0; ch < s.channels; ch++) out[i * s.channels + ch] = convertSample(read(c.offset + i, ch), from, to);
        }
      }
      if (out.buffer !== dst.buffer) dst.set(new Uint8Array(out.buffer, out.byteOffset, size));
    }
    clone() {
      const s = brand(AD, this, 'AudioData');
      adLive(s, "Failed to execute 'clone' on 'AudioData'");
      const c = Object.create(AudioData.prototype);
      AD.set(c, Object.assign({}, s));
      return c;
    }
    close() {
      const s = brand(AD, this, 'AudioData');
      s.closed = true;
      s.bytes = new Uint8Array(0);
    }
  }
  // https://w3c.github.io/webcodecs/#compute-copy-element-count
  function copyOptions(s, options, where) {
    if (options === undefined || options === null || typeof options !== 'object') {
      if (options !== undefined && options !== null) throw new TypeError(`${where}: options is not an object.`);
      throw new TypeError(`${where}: required member planeIndex is undefined.`);
    }
    const format = options.format === undefined ? s.format : enumOf(options.format, SAMPLE_FORMATS, where, 'AudioSampleFormat');
    const frameCount = options.frameCount === undefined ? undefined : enforce(options.frameCount, where, 'frameCount', 0, U32);
    const frameOffset = options.frameOffset === undefined ? 0 : enforce(options.frameOffset, where, 'frameOffset', 0, U32);
    if (options.planeIndex === undefined) throw new TypeError(`${where}: required member planeIndex is undefined.`);
    const plane = enforce(options.planeIndex, where, 'planeIndex', 0, U32);
    // Conversions are allowed to every format here (f32-planar at least).
    if (!planar(format)) {
      if (plane !== 0) throw new RangeError(`${where}: planeIndex must be 0 for an interleaved format.`);
    } else if (plane >= s.channels) {
      throw new RangeError(`${where}: planeIndex is out of range.`);
    }
    if (planar(s.format) === false && planar(format) === false && false) throw new RangeError(where);
    if (frameOffset >= s.frames) throw new RangeError(`${where}: frameOffset is out of range.`);
    const left = s.frames - frameOffset;
    if (frameCount !== undefined && frameCount > left) throw new RangeError(`${where}: frameCount is out of range.`);
    const count = frameCount === undefined ? left : frameCount;
    return { format, plane, offset: frameOffset, count, elements: planar(format) ? 1 : s.channels };
  }
  tag(AudioData, 'AudioData');
  global('AudioData', AudioData);
  // An AudioData of interleaved f32 `samples`.
  const makeAudioData = (samples, rate, channels, timestamp) => {
    const a = Object.create(AudioData.prototype);
    const frames = Math.floor(samples.length / channels);
    AD.set(a, { format: 'f32', rate: Math.fround(rate), frames, channels, timestamp, bytes: new Uint8Array(samples.buffer, samples.byteOffset, frames * channels * 4), closed: false });
    return a;
  };
  // Interleaved f32 samples of an AudioData.
  const audioSamples = (s) => {
    const out = new Float32Array(s.frames * s.channels);
    const src = samplesView(s.bytes, baseOf(s.format));
    const from = baseOf(s.format);
    const p = planar(s.format);
    for (let i = 0; i < s.frames; i++) {
      for (let ch = 0; ch < s.channels; ch++) {
        out[i * s.channels + ch] = convertSample(src[p ? ch * s.frames + i : i * s.channels + ch], from, 'f32');
      }
    }
    return out;
  };

  // ------------------------------------------------------------ VideoFrame
  // https://w3c.github.io/webcodecs/#videoframe-interface
  // Planes of each format: [bytes per sample, horizontal, vertical
  // subsampling, samples per pixel].
  const FORMATS = {};
  const yuv = (name, sx, sy, bytes, alpha) => {
    const planes = [[bytes, 1, 1, 1], [bytes, sx, sy, 1], [bytes, sx, sy, 1]];
    if (alpha) planes.push([bytes, 1, 1, 1]);
    FORMATS[name] = { planes, yuv: true, alpha, bits: bytes === 1 ? 8 : 0 };
  };
  for (const [base, sx, sy] of [['I420', 2, 2], ['I422', 2, 1], ['I444', 1, 1]]) {
    yuv(base, sx, sy, 1, false);
    yuv(base + 'A', sx, sy, 1, true);
    for (const bits of [10, 12]) {
      yuv(`${base}P${bits}`, sx, sy, 2, false);
      yuv(`${base}AP${bits}`, sx, sy, 2, true);
      FORMATS[`${base}P${bits}`].bits = bits;
      FORMATS[`${base}AP${bits}`].bits = bits;
    }
  }
  FORMATS.NV12 = { planes: [[1, 1, 1, 1], [1, 2, 2, 2]], yuv: true, alpha: false, bits: 8, nv12: true };
  for (const f of ['RGBA', 'RGBX', 'BGRA', 'BGRX']) FORMATS[f] = { planes: [[1, 1, 1, 4]], yuv: false, alpha: f.endsWith('A'), bits: 8 };
  const FORMAT_NAMES = Object.keys(FORMATS);
  const opaqueOf = (f) => {
    if (f === 'RGBA') return 'RGBX';
    if (f === 'BGRA') return 'BGRX';
    if (/^I4[24][04]A/.test(f)) return f.replace('A', '');
    return f;
  };
  const sampleAligned = (format, x, y) => FORMATS[format].planes.every(([, sx, sy]) => x % sx === 0 && y % sy === 0);
  // https://w3c.github.io/webcodecs/#videoframe-compute-layout-and-allocation-size
  function computeLayout(format, r, layout, where) {
    const planes = FORMATS[format].planes;
    if (layout !== undefined && layout.length !== planes.length) throw new TypeError(`${where}: layout has ${layout.length} planes, the format ${planes.length}.`);
    let min = 0;
    const out = [];
    const ends = [];
    for (let i = 0; i < planes.length; i++) {
      const [bytes, sx, sy, spp] = planes[i];
      const rowBytes = Math.ceil(r.width / sx) * bytes * spp;
      const rows = Math.ceil(r.height / sy);
      let offset = min, stride = rowBytes;
      if (layout !== undefined) {
        offset = layout[i].offset;
        stride = layout[i].stride;
        if (stride < rowBytes) throw new TypeError(`${where}: the stride of plane ${i} is too small.`);
      }
      const size = stride * rows;
      const end = offset + size;
      if (end > U32 + 1 && layout !== undefined) throw new TypeError(`${where}: plane ${i} is too large.`);
      for (const [s, e] of ends) {
        if (offset < e && s < end) throw new TypeError(`${where}: planes ${i} overlaps another plane.`);
      }
      ends.push([offset, end]);
      out.push({ offset, stride, rowBytes, rows, x: Math.trunc(r.x / sx) * bytes * spp, y: Math.trunc(r.y / sy) });
      min = Math.max(min, end);
    }
    return { planes: out, size: min };
  }
  const parseLayout = (v, where) => {
    if (v === undefined) return undefined;
    if (v === null || typeof v !== 'object' || typeof v[Symbol.iterator] !== 'function') throw new TypeError(`${where}: layout is not a sequence.`);
    return Array.from(v, (p) => {
      if (p === null || typeof p !== 'object') throw new TypeError(`${where}: layout contains a value that is not a PlaneLayout.`);
      if (p.offset === undefined) throw new TypeError(`${where}: required member offset is undefined.`);
      const offset = enforce(p.offset, where, 'offset', 0, U32);
      if (p.stride === undefined) throw new TypeError(`${where}: required member stride is undefined.`);
      const stride = enforce(p.stride, where, 'stride', 0, U32);
      return { offset, stride };
    });
  };
  const parseRect = (v, where) => {
    if (v === undefined) return undefined;
    if (v === null || typeof v !== 'object') throw new TypeError(`${where}: visibleRect is not a DOMRectInit.`);
    const n = (k) => {
      const x = v[k] === undefined ? 0 : Number(v[k]);
      if (!Number.isFinite(x)) throw new TypeError(`${where}: visibleRect.${k} is not finite.`);
      return x;
    };
    const r = { x: n('x'), y: n('y'), width: n('width'), height: n('height') };
    if (r.x < 0 || r.y < 0) throw new TypeError(`${where}: visibleRect has a negative origin.`);
    if (r.width <= 0 || r.height <= 0) throw new TypeError(`${where}: visibleRect has an empty size.`);
    return r;
  };
  // https://w3c.github.io/webcodecs/#videoframe-parse-visible-rect
  const checkRect = (format, r, codedW, codedH, where) => {
    if (r.x + r.width > codedW || r.y + r.height > codedH) throw new TypeError(`${where}: visibleRect exceeds the coded size.`);
    if (!Number.isInteger(r.x) || !Number.isInteger(r.y) || !Number.isInteger(r.width) || !Number.isInteger(r.height)) throw new TypeError(`${where}: visibleRect is not integral.`);
    if (format && !sampleAligned(format, r.x, r.y)) throw new TypeError(`${where}: visibleRect is not sample aligned.`);
  };
  const DEFAULT_CS = {
    yuv: { primaries: 'bt709', transfer: 'bt709', matrix: 'bt709', fullRange: false },
    rgb: { primaries: 'bt709', transfer: 'iec61966-2-1', matrix: 'rgb', fullRange: true },
  };
  const VF = new WeakMap();
  // A frame's resource: shared by its clones; `refs` counts the frames
  // that hold it.
  const resource = (format, codedW, codedH, bytes, layout) => ({ format, codedW, codedH, bytes, layout, refs: 1 });
  const vfLive = (s, where) => { if (!s.res) throw fail(`${where}: VideoFrame is closed.`, 'InvalidStateError'); };
  const ROTATIONS = [0, 90, 180, 270];
  const parseRotation = (v) => {
    if (v === undefined) return 0;
    const n = Number(v);
    if (!Number.isFinite(n)) throw new TypeError('rotation is not finite.');
    // `%` is exact, so huge angles keep their place on the circle.
    const m = ((n % 360) + 360) % 360;
    return (Math.floor(m / 90 + 0.5) * 90) % 360;
  };
  const sizeAfterRotation = (w, h, rot) => (rot === 90 || rot === 270 ? [h, w] : [w, h]);
  // The display size of a frame before its rotation (stored so; the
  // displayWidth/displayHeight getters rotate it): given (after `rotation`),
  // or the visible rect scaled as the base frame's was:
  // https://w3c.github.io/webcodecs/#videoframe-initialize-visible-rect-and-display-size
  const displayFor = (init, visible, base, rotation, where) => {
    const hasW = init.displayWidth !== undefined, hasH = init.displayHeight !== undefined;
    if (hasW !== hasH) throw new TypeError(`${where}: displayWidth and displayHeight must be given together.`);
    if (hasW) {
      const w = enforce(init.displayWidth, where, 'displayWidth', 0, U32);
      const h = enforce(init.displayHeight, where, 'displayHeight', 0, U32);
      if (w === 0 || h === 0) throw new TypeError(`${where}: display size must not be 0.`);
      return sizeAfterRotation(w, h, rotation);
    }
    if (!base) return [visible.width, visible.height];
    const w = Math.round(visible.width * base.displayW / base.visible.width);
    const h = Math.round(visible.height * base.displayH / base.visible.height);
    if (w === 0 || h === 0) throw new TypeError(`${where}: the computed display size is 0.`);
    return [w, h];
  };
  const imageSourceKind = (image) => {
    if (G.HTMLImageElement && image instanceof G.HTMLImageElement) return 'img';
    if (G.SVGImageElement && image instanceof G.SVGImageElement) return 'img';
    if (G.HTMLVideoElement && image instanceof G.HTMLVideoElement) return 'video';
    if (G.HTMLCanvasElement && image instanceof G.HTMLCanvasElement) return 'canvas';
    if (G.ImageBitmap && image instanceof G.ImageBitmap) return 'bitmap';
    if (G.OffscreenCanvas && image instanceof G.OffscreenCanvas) return 'offscreen';
    if (image instanceof VideoFrame) return 'frame';
    return null;
  };
  // RGBA pixels (unpremultiplied) of an image source: [bytes, w, h].
  const pixelsOf = (image, kind, where) => {
    let w, h;
    if (kind === 'bitmap') { w = image.width; h = image.height; if (w === 0 || h === 0) throw fail(`${where}: The ImageBitmap is closed.`, 'InvalidStateError'); }
    else if (kind === 'video') {
      if (image.readyState < 2) throw fail(`${where}: The video is not ready.`, 'InvalidStateError');
      w = image.videoWidth; h = image.videoHeight;
    } else if (kind === 'img') {
      if (!image.complete || !(image.naturalWidth > 0)) throw fail(`${where}: The image is not decoded.`, 'InvalidStateError');
      w = image.naturalWidth || image.width; h = image.naturalHeight || image.height;
    } else { w = image.width; h = image.height; }
    if (!(w > 0) || !(h > 0)) throw fail(`${where}: The image has no pixels.`, 'InvalidStateError');
    if (typeof G.OffscreenCanvas !== 'function') throw fail(`${where}: The image cannot be read.`, 'NotSupportedError');
    const oc = new G.OffscreenCanvas(w, h);
    const ctx = oc.getContext('2d');
    try {
      ctx.drawImage(image, 0, 0);
    } catch (e) {
      throw fail(`${where}: The image cannot be read.`, 'InvalidStateError');
    }
    let data;
    try { data = ctx.getImageData(0, 0, w, h).data; } catch (e) { throw fail(`${where}: The image is cross-origin.`, 'SecurityError'); }
    return [new Uint8Array(data.buffer, data.byteOffset, data.byteLength).slice(), w, h];
  };
  const hasAlphaPixels = (bytes) => {
    for (let i = 3; i < bytes.length; i += 4) if (bytes[i] !== 255) return true;
    return false;
  };
  const parseMetadata = (v) => {
    if (v === undefined || v === null) return {};
    const out = {};
    if (v.rtpTimestamp !== undefined) out.rtpTimestamp = enforce(v.rtpTimestamp, 'VideoFrameMetadata', 'rtpTimestamp', 0, U32);
    return out;
  };
  class VideoFrame {
    constructor(data, init) {
      const where = "Failed to construct 'VideoFrame'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      if (isBufferSource(data)) { VF.set(this, fromBuffer(data, init, where)); return; }
      const kind = imageSourceKind(data);
      if (!kind) throw new TypeError(`${where}: The provided value is not of type '(AllowSharedBufferSource or CanvasImageSource or VideoFrame)'.`);
      const o = dict(init, where, 'VideoFrameInit');
      if (kind === 'frame') {
        const src = VF.get(data);
        vfLive(src, where);
        VF.set(this, fromFrame(src, o, where));
        return;
      }
      // Members in lexicographic order.
      const alpha = o.alpha === undefined ? 'keep' : enumOf(o.alpha, ['keep', 'discard'], where, 'AlphaOption');
      const duration = o.duration === undefined ? null : enforce(o.duration, where, 'duration', 0, U64);
      const flip = !!o.flip;
      const metadata = parseMetadata(o.metadata);
      const rotation = parseRotation(o.rotation);
      if (o.timestamp === undefined) throw new TypeError(`${where}: timestamp is required for this image source.`);
      const timestamp = enforce(o.timestamp, where, 'timestamp', -I64, I64);
      const visibleIn = parseRect(o.visibleRect, where);
      if (kind === 'offscreen' && (data.width === 0 || data.height === 0)) throw fail(`${where}: The canvas has no pixels.`, 'InvalidStateError');
      if (kind === 'canvas' && (data.width === 0 || data.height === 0)) throw fail(`${where}: The canvas has no pixels.`, 'InvalidStateError');
      if (kind === 'bitmap' && (data.width === 0 || data.height === 0)) throw fail(`${where}: The ImageBitmap is closed.`, 'InvalidStateError');
      if (kind === 'video' && !(data.readyState >= 2)) throw fail(`${where}: The video has no frame.`, 'InvalidStateError');
      const [bytes, w, h] = pixelsOf(data, kind, where);
      const visible = visibleIn || { x: 0, y: 0, width: w, height: h };
      checkRect(null, visible, w, h, where);
      const [dw, dh] = displayFor(o, visible, null, rotation, where);
      const format = alpha === 'discard' || !hasAlphaPixels(bytes) && kind === 'video' ? 'RGBX' : 'RGBA';
      VF.set(this, {
        res: resource(format, w, h, bytes, null), format, visible, displayW: dw, displayH: dh,
        timestamp, duration, colorSpace: Object.assign({}, DEFAULT_CS.rgb), rotation, flip, metadata,
      });
    }
    get format() { const s = brand(VF, this, 'VideoFrame'); return s.res ? s.format : null; }
    get codedWidth() { const s = brand(VF, this, 'VideoFrame'); return s.res ? s.res.codedW : 0; }
    get codedHeight() { const s = brand(VF, this, 'VideoFrame'); return s.res ? s.res.codedH : 0; }
    get codedRect() { const s = brand(VF, this, 'VideoFrame'); return s.res ? rect(0, 0, s.res.codedW, s.res.codedH) : null; }
    get visibleRect() { const s = brand(VF, this, 'VideoFrame'); return s.res ? rect(s.visible.x, s.visible.y, s.visible.width, s.visible.height) : null; }
    get rotation() { const s = brand(VF, this, 'VideoFrame'); return s.res ? s.rotation : 0; }
    get flip() { const s = brand(VF, this, 'VideoFrame'); return s.res ? s.flip : false; }
    get displayWidth() { const s = brand(VF, this, 'VideoFrame'); return s.res ? (s.rotation % 180 ? s.displayH : s.displayW) : 0; }
    get displayHeight() { const s = brand(VF, this, 'VideoFrame'); return s.res ? (s.rotation % 180 ? s.displayW : s.displayH) : 0; }
    get duration() { return brand(VF, this, 'VideoFrame').duration; }
    get timestamp() { return brand(VF, this, 'VideoFrame').timestamp; }
    get colorSpace() {
      const s = brand(VF, this, 'VideoFrame');
      return colorSpaceOf(s.res ? s.colorSpace : { primaries: null, transfer: null, matrix: null, fullRange: null });
    }
    metadata() {
      const s = brand(VF, this, 'VideoFrame');
      vfLive(s, "Failed to execute 'metadata' on 'VideoFrame'");
      return Object.assign({}, s.metadata);
    }
    allocationSize(options) {
      const where = "Failed to execute 'allocationSize' on 'VideoFrame'";
      const s = brand(VF, this, 'VideoFrame');
      vfLive(s, where);
      return copyPlan(s, options, where).layout.size;
    }
    copyTo(destination, options) {
      const where = "Failed to execute 'copyTo' on 'VideoFrame'";
      try {
        const s = brand(VF, this, 'VideoFrame');
        if (!isBufferSource(destination)) throw new TypeError(`${where}: parameter 1 is not of type 'AllowSharedBufferSource'.`);
        vfLive(s, where);
        const plan = copyPlan(s, options, where);
        const dst = bytesOf(destination);
        if (dst.byteLength < plan.layout.size) throw new TypeError(`${where}: The destination buffer is not large enough.`);
        copyPlanes(s, plan, dst);
        return Promise.resolve(plan.layout.planes.map((p) => ({ offset: p.offset, stride: p.stride })));
      } catch (e) {
        return Promise.reject(e);
      }
    }
    clone() {
      const s = brand(VF, this, 'VideoFrame');
      vfLive(s, "Failed to execute 'clone' on 'VideoFrame'");
      return cloneFrame(s);
    }
    close() {
      const s = brand(VF, this, 'VideoFrame');
      if (!s.res) return;
      s.res.refs--;
      s.res = null;
    }
  }
  tag(VideoFrame, 'VideoFrame');
  global('VideoFrame', VideoFrame);
  const cloneFrame = (s) => {
    const c = Object.create(VideoFrame.prototype);
    s.res.refs++;
    VF.set(c, Object.assign({}, s, { metadata: Object.assign({}, s.metadata) }));
    return c;
  };
  const makeFrame = (st) => { const f = Object.create(VideoFrame.prototype); VF.set(f, st); return f; };

  // https://w3c.github.io/webcodecs/#dom-videoframe-videoframe-data-init
  function fromBuffer(data, init, where) {
    if (init === undefined || init === null || typeof init !== 'object') throw new TypeError(`${where}: VideoFrameBufferInit is required.`);
    const o = init;
    // Members in lexicographic order.
    if (o.codedHeight === undefined) throw new TypeError(`${where}: required member codedHeight is undefined.`);
    const codedH = enforce(o.codedHeight, where, 'codedHeight', 0, U32);
    if (o.codedWidth === undefined) throw new TypeError(`${where}: required member codedWidth is undefined.`);
    const codedW = enforce(o.codedWidth, where, 'codedWidth', 0, U32);
    const cs = o.colorSpace === undefined ? null : parseColorSpace(o.colorSpace, where);
    const displayInit = { displayWidth: o.displayHeight === undefined && o.displayWidth === undefined ? undefined : o.displayWidth, displayHeight: o.displayHeight };
    if (o.displayHeight !== undefined) displayInit.displayHeight = enforce(o.displayHeight, where, 'displayHeight', 0, U32);
    if (o.displayWidth !== undefined) displayInit.displayWidth = enforce(o.displayWidth, where, 'displayWidth', 0, U32);
    const duration = o.duration === undefined ? null : enforce(o.duration, where, 'duration', 0, U64);
    const flip = !!o.flip;
    if (o.format === undefined) throw new TypeError(`${where}: required member format is undefined.`);
    const format = enumOf(o.format, FORMAT_NAMES, where, 'VideoPixelFormat');
    const layout = parseLayout(o.layout, where);
    const metadata = parseMetadata(o.metadata);
    const rotation = parseRotation(o.rotation);
    if (o.timestamp === undefined) throw new TypeError(`${where}: required member timestamp is undefined.`);
    const timestamp = enforce(o.timestamp, where, 'timestamp', -I64, I64);
    const transfer = checkTransfer(o.transfer, where);
    const visibleIn = parseRect(o.visibleRect, where);
    if (codedW === 0 || codedH === 0) throw new TypeError(`${where}: codedWidth and codedHeight must not be 0.`);
    if (codedW * codedH > 16384 * 16384) throw new TypeError(`${where}: the coded size is too large.`);
    const visible = visibleIn || { x: 0, y: 0, width: codedW, height: codedH };
    checkRect(format, visible, codedW, codedH, where);
    // The buffer holds the whole coded size.
    const full = computeLayout(format, { x: 0, y: 0, width: codedW, height: codedH }, layout, where);
    const src = bytesOf(data);
    if (src.byteLength < full.size) throw new TypeError(`${where}: data is too small for the given format and size.`);
    // Kept tightly packed (the coded size).
    const tight = computeLayout(format, { x: 0, y: 0, width: codedW, height: codedH }, undefined, where);
    const bytes = new Uint8Array(tight.size);
    for (let i = 0; i < tight.planes.length; i++) {
      const from = full.planes[i], to = tight.planes[i];
      for (let r = 0; r < to.rows; r++) {
        bytes.set(src.subarray(from.offset + r * from.stride, from.offset + r * from.stride + to.rowBytes), to.offset + r * to.stride);
      }
    }
    detachAll(transfer);
    if ((displayInit.displayWidth === undefined) !== (displayInit.displayHeight === undefined)) throw new TypeError(`${where}: displayWidth and displayHeight must be given together.`);
    if (displayInit.displayWidth !== undefined && (displayInit.displayWidth === 0 || displayInit.displayHeight === 0)) throw new TypeError(`${where}: display size must not be 0.`);
    const [dw, dh] = displayInit.displayWidth !== undefined
      ? sizeAfterRotation(displayInit.displayWidth, displayInit.displayHeight, rotation) : [visible.width, visible.height];
    const base = FORMATS[format].yuv ? DEFAULT_CS.yuv : DEFAULT_CS.rgb;
    const colorSpace = cs ? cs : Object.assign({}, base);
    return {
      res: resource(format, codedW, codedH, bytes, tight), format, visible, displayW: dw, displayH: dh,
      timestamp, duration, colorSpace, rotation, flip, metadata,
    };
  }

  function fromFrame(src, o, where) {
    const alpha = o.alpha === undefined ? 'keep' : enumOf(o.alpha, ['keep', 'discard'], where, 'AlphaOption');
    const duration = o.duration === undefined ? src.duration : enforce(o.duration, where, 'duration', 0, U64);
    const flip = o.flip === undefined ? src.flip : (src.flip !== !!o.flip);
    const metadata = o.metadata === undefined ? Object.assign({}, src.metadata) : parseMetadata(o.metadata);
    // The init's rotation turns the base frame's image, so it turns the
    // other way under the base frame's flip.
    const rotation = o.rotation === undefined ? src.rotation
      : (src.rotation + (src.flip ? 360 - parseRotation(o.rotation) : parseRotation(o.rotation))) % 360;
    const timestamp = o.timestamp === undefined ? src.timestamp : enforce(o.timestamp, where, 'timestamp', -I64, I64);
    const visibleIn = parseRect(o.visibleRect, where);
    const visible = visibleIn || Object.assign({}, src.visible);
    checkRect(src.format, visible, src.res.codedW, src.res.codedH, where);
    const [dw, dh] = visibleIn || o.displayWidth !== undefined || o.displayHeight !== undefined
      ? displayFor(o, visible, visibleIn ? src : null, rotation, where)
      : [src.displayW, src.displayH];
    const format = alpha === 'discard' ? opaqueOf(src.format) : src.format;
    src.res.refs++;
    return {
      res: src.res, format, visible, displayW: dw, displayH: dh, timestamp, duration,
      colorSpace: Object.assign({}, src.colorSpace), rotation, flip, metadata,
    };
  }

  // What copyTo() copies: the rect, the format and the destination layout.
  function copyPlan(s, options, where) {
    const o = dict(options, where, 'VideoFrameCopyToOptions');
    const colorSpace = o.colorSpace === undefined ? undefined : enumOf(o.colorSpace, ['srgb', 'display-p3'], where, 'PredefinedColorSpace');
    const format = o.format === undefined ? s.format : enumOf(o.format, FORMAT_NAMES, where, 'VideoPixelFormat');
    const layout = parseLayout(o.layout, where);
    const rIn = o.rect === undefined ? undefined : parseRect(o.rect, where);
    const r = rIn || Object.assign({}, s.visible);
    if (r.x + r.width > s.res.codedW || r.y + r.height > s.res.codedH) throw new TypeError(`${where}: rect exceeds the coded size.`);
    if (!Number.isInteger(r.x) || !Number.isInteger(r.y) || !Number.isInteger(r.width) || !Number.isInteger(r.height)) throw new TypeError(`${where}: rect is not integral.`);
    const convert = format !== s.format;
    if (convert) {
      // Conversion: to RGB formats only.
      if (FORMATS[format].yuv) throw fail(`${where}: conversion to ${format} is not supported.`, 'NotSupportedError');
    } else if (!sampleAligned(format, r.x, r.y)) {
      throw new TypeError(`${where}: rect is not sample aligned.`);
    }
    return { rect: r, format, convert, colorSpace, layout: computeLayout(format, r, layout, where) };
  }
  function copyPlanes(s, plan, dst) {
    const res = s.res;
    if (plan.convert) {
      const out = N.convertFrame(res.bytes.buffer, res.bytes.byteOffset, res.format, res.codedW, res.codedH,
        plan.rect.x, plan.rect.y, plan.rect.width, plan.rect.height,
        s.colorSpace.matrix || 'bt709', !!s.colorSpace.fullRange, plan.format, plan.rect.width, plan.rect.height);
      const p = plan.layout.planes[0];
      const src = new Uint8Array(out);
      const row = plan.rect.width * 4;
      for (let y = 0; y < plan.rect.height; y++) dst.set(src.subarray(y * row, y * row + row), p.offset + y * p.stride);
      return;
    }
    const full = res.layout || computeLayout(res.format, { x: 0, y: 0, width: res.codedW, height: res.codedH }, undefined, 'copyTo');
    for (let i = 0; i < plan.layout.planes.length; i++) {
      const to = plan.layout.planes[i], from = full.planes[i];
      for (let r = 0; r < to.rows; r++) {
        const start = from.offset + (to.y + r) * from.stride + to.x;
        dst.set(res.bytes.subarray(start, start + to.rowBytes), to.offset + r * to.stride);
      }
    }
    // The padding of RGBX/BGRX reads as opaque.
    if (plan.format.endsWith('X')) {
      const to = plan.layout.planes[0];
      for (let r = 0; r < to.rows; r++) {
        for (let i = to.offset + r * to.stride + 3; i < to.offset + r * to.stride + to.rowBytes; i += 4) dst[i] = 255;
      }
    }
  }
  // Packed 8-bit RGBA of a frame at its display size (for drawImage(),
  // createImageBitmap(), texImage2D() and encoders): [ArrayBuffer, w, h].
  const framePixels = (frame, w, h) => {
    const s = VF.get(frame);
    if (!s) return null;
    if (!s.res) throw fail('The VideoFrame is closed.', 'InvalidStateError');
    const res = s.res;
    // `w`x`h` (the oriented size) before the orientation.
    const [dw, dh] = w ? sizeAfterRotation(w, h, s.rotation) : [s.displayW, s.displayH];
    const buf = N.convertFrame(res.bytes.buffer, res.bytes.byteOffset, res.format, res.codedW, res.codedH,
      s.visible.x, s.visible.y, s.visible.width, s.visible.height,
      s.colorSpace.matrix || 'bt709', !!s.colorSpace.fullRange, s.format === 'RGBX' || s.format === 'BGRX' || !FORMATS[s.format].alpha ? 'RGBX' : 'RGBA', dw, dh);
    if (s.rotation === 0 && !s.flip) return [buf, dw, dh];
    return orient(buf, dw, dh, s.rotation, s.flip);
  };
  // RGBA pixels turned clockwise by `rotation`, then mirrored
  // horizontally if `flip`.
  const orient = (buf, w, h, rotation, flip) => {
    const src = new Uint32Array(buf);
    const [ow, oh] = sizeAfterRotation(w, h, rotation);
    const out = new ArrayBuffer(ow * oh * 4);
    const dst = new Uint32Array(out);
    for (let y = 0; y < oh; y++) {
      for (let x = 0; x < ow; x++) {
        const fx = flip ? ow - 1 - x : x;
        let sx, sy;
        if (rotation === 90) { sx = y; sy = h - 1 - fx; }
        else if (rotation === 180) { sx = w - 1 - fx; sy = h - 1 - y; }
        else if (rotation === 270) { sx = w - 1 - y; sy = fx; }
        else { sx = fx; sy = y; }
        dst[y * ow + x] = src[sy * w + sx];
      }
    }
    return [out, ow, oh];
  };
  // Packed I420 (BT.601 limited, as the encoders take) of a frame at
  // `w`x`h`.
  const frameI420 = (s, w, h) => {
    const res = s.res;
    return N.frameToI420(res.bytes.buffer, res.bytes.byteOffset, res.format, res.codedW, res.codedH,
      s.visible.x, s.visible.y, s.visible.width, s.visible.height,
      s.colorSpace.matrix || 'bt709', !!s.colorSpace.fullRange, w, h);
  };
  // For canvas.js and webgl.js: `VideoFrame[@@rustomium.pixels](frame)`.
  Object.defineProperty(VideoFrame, Symbol.for('rustomium.videoFramePixels'), { value: framePixels });

  // ------------------------------------------------------------ codec strings
  // https://w3c.github.io/webcodecs-codec-registry/
  const hex2 = (s) => /^[0-9A-Fa-f]{2}$/.test(s);
  const dec2 = (s) => /^[0-9]{2}$/.test(s);
  // A video codec string: { codec, profile... } or null (unrecognized).
  function videoCodec(c) {
    if (c === 'vp8') return { codec: 'vp8' };
    let m = /^vp09\.(\d{2})\.(\d{2})\.(\d{2})((?:\.\d{2}){0,5})$/.exec(c);
    if (m) {
      const profile = +m[1], level = +m[2], bits = +m[3];
      if (profile > 3 || ![8, 10, 12].includes(bits)) return null;
      if (![10, 11, 20, 21, 30, 31, 40, 41, 50, 51, 52, 60, 61, 62].includes(level)) return null;
      const rest = m[4] ? m[4].slice(1).split('.').map(Number) : [];
      if (rest.length) {
        const [chroma, prim, trans, matrix, full] = rest;
        if (chroma !== undefined && chroma > 3) return null;
        if (chroma !== undefined && (profile === 0 || profile === 2) && chroma > 1) return null;
        if (chroma !== undefined && (profile === 1 || profile === 3) && chroma < 2) return null;
        if (prim !== undefined && (prim < 1 || prim > 22)) return null;
        if (trans !== undefined && (trans < 1 || trans > 18)) return null;
        if (matrix !== undefined && matrix > 14) return null;
        if (full !== undefined && full > 1) return null;
        if (matrix === 0 && chroma !== 3) return null;
      }
      if ((profile === 0 || profile === 1) && bits !== 8) return null;
      if ((profile === 2 || profile === 3) && bits === 8) return null;
      return { codec: 'vp9', profile, bits };
    }
    m = /^av01\.(\d)\.(\d{2})([MH])\.(\d{2})((?:\.\d+){0,6})$/.exec(c);
    if (m) {
      const profile = +m[1], level = +m[2], bits = +m[4];
      if (profile > 2 || ![8, 10, 12].includes(bits)) return null;
      if (level > 23 && level !== 31) return null;
      return { codec: 'av1', profile, bits };
    }
    m = /^(avc[13])\.([0-9A-Fa-f]{2})([0-9A-Fa-f]{2})([0-9A-Fa-f]{2})$/.exec(c);
    if (m) {
      const profile = parseInt(m[2], 16), level = parseInt(m[4], 16);
      if (![66, 77, 88, 100, 110, 122, 244, 44].includes(profile)) return null;
      if (![10, 11, 12, 13, 20, 21, 22, 30, 31, 32, 40, 41, 42, 50, 51, 52, 60, 61, 62, 9].includes(level)) return null;
      return { codec: 'h264', profile, level, inband: m[1] === 'avc3' };
    }
    m = /^(hvc1|hev1)\.[A-C]?\d{1,2}\.[0-9A-Fa-f]{1,8}\.[LH]\d{1,3}(\.[0-9A-Fa-f]{1,2}){0,6}$/.exec(c);
    if (m) {
      const parts = c.split('.');
      const prof = parseInt(parts[1].replace(/^[A-C]/, ''), 10);
      if (prof < 1 || prof > 11) return null;
      const lvl = parseInt(parts[3].slice(1), 10);
      if (lvl % 3 !== 0 || lvl > 186) return null;
      return { codec: 'hevc' };
    }
    return null;
  }
  function audioCodec(c) {
    if (c === 'opus') return { codec: 'opus' };
    if (c === 'mp3' || c === 'mp4a.69' || c === 'mp4a.6B' || c === 'mp4a.6b') return { codec: 'mp3' };
    if (c === 'flac') return { codec: 'flac' };
    if (c === 'vorbis') return { codec: 'vorbis' };
    if (c === 'ulaw' || c === 'alaw') return { codec: c };
    if (/^pcm-(u8|s16|s24|s32|f32)$/.test(c)) return { codec: c };
    if (/^mp4a\.40\.(2|02|5|05|29)$/.test(c)) return { codec: 'aac' };
    if (c === 'mp4a.67') return { codec: 'aac' };
    return null;
  }
  let capsCache = null;
  const caps = () => capsCache || (capsCache = JSON.parse(N.codecCaps()));

  // ------------------------------------------------------------ codec configs
  const descriptionOf = (v, where) => {
    if (v === undefined) return undefined;
    if (!isBufferSource(v)) throw new TypeError(`${where}: description is not a BufferSource.`);
    if (detachedSource(v)) throw new TypeError(`${where}: description is detached.`);
    return copyBytes(v);
  };
  // A clone of a config with the members the spec knows (for
  // isConfigSupported()'s answer).
  const cloneKnown = (o, keys) => {
    const out = {};
    for (const k of keys) {
      if (o[k] === undefined) continue;
      const v = o[k];
      if (k === 'description') out[k] = copyBytes(v);
      else if (k === 'colorSpace') out[k] = Object.assign({}, parseColorSpace(v, 'config'));
      else if (v !== null && typeof v === 'object' && !isBufferSource(v)) out[k] = cloneKnown(v, Object.keys(v));
      else out[k] = v;
    }
    return out;
  };
  const VIDEO_DECODER_KEYS = ['codec', 'description', 'codedWidth', 'codedHeight', 'displayAspectWidth', 'displayAspectHeight', 'colorSpace', 'hardwareAcceleration', 'optimizeForLatency', 'rotation', 'flip'];
  const AUDIO_DECODER_KEYS = ['codec', 'sampleRate', 'numberOfChannels', 'description'];
  const VIDEO_ENCODER_KEYS = ['codec', 'width', 'height', 'displayWidth', 'displayHeight', 'bitrate', 'framerate', 'hardwareAcceleration', 'alpha', 'scalabilityMode', 'bitrateMode', 'latencyMode', 'contentHint', 'avc', 'hevc'];
  const AUDIO_ENCODER_KEYS = ['codec', 'sampleRate', 'numberOfChannels', 'bitrate', 'bitrateMode', 'opus', 'aac', 'flac'];
  const codecString = (o, where) => {
    if (o.codec === undefined) throw new TypeError(`${where}: required member codec is undefined.`);
    const c = String(o.codec);
    const trimmed = c.trim();
    if (trimmed === '') throw new TypeError(`${where}: codec is empty.`);
    return c;
  };
  // https://w3c.github.io/webcodecs/#valid-videodecoderconfig
  function videoDecoderConfig(config, where) {
    if (config === null || typeof config !== 'object') throw new TypeError(`${where}: config is not a VideoDecoderConfig.`);
    const o = config;
    const codec = codecString(o, where);
    const n = (k) => (o[k] === undefined ? undefined : enforce(o[k], where, k, 0, U32));
    const codedHeight = n('codedHeight'), codedWidth = n('codedWidth');
    const aspectH = n('displayAspectHeight'), aspectW = n('displayAspectWidth');
    const description = descriptionOf(o.description, where);
    if (o.colorSpace !== undefined) parseColorSpace(o.colorSpace, where);
    if (o.hardwareAcceleration !== undefined) enumOf(o.hardwareAcceleration, ['no-preference', 'prefer-hardware', 'prefer-software'], where, 'HardwareAcceleration');
    if ((codedWidth === undefined) !== (codedHeight === undefined)) throw new TypeError(`${where}: codedWidth and codedHeight must be given together.`);
    if (codedWidth === 0 || codedHeight === 0) throw new TypeError(`${where}: coded size must not be 0.`);
    if ((aspectW === undefined) !== (aspectH === undefined)) throw new TypeError(`${where}: displayAspectWidth and displayAspectHeight must be given together.`);
    if (aspectW === 0 || aspectH === 0) throw new TypeError(`${where}: display aspect must not be 0.`);
    const parsed = videoCodec(codec);
    let supported = !!parsed;
    if (parsed) {
      const cp = caps();
      if (parsed.codec === 'h264') supported = cp.h264;
      else if (parsed.codec === 'hevc') supported = cp.hevc;
      else if (parsed.codec === 'vp9') supported = cp.vpx && (parsed.profile === 0 || parsed.profile === 2);
      else if (parsed.codec === 'av1') supported = cp.av1 && parsed.profile === 0;
      else supported = cp.vpx;
    }
    return {
      supported, parsed, codec, description, codedWidth, codedHeight,
      optimizeForLatency: !!o.optimizeForLatency, rotation: parseRotation(o.rotation), flip: !!o.flip,
      colorSpace: o.colorSpace === undefined ? null : parseColorSpace(o.colorSpace, where),
      aspect: aspectW ? [aspectW, aspectH] : null,
    };
  }
  function audioDecoderConfig(config, where) {
    if (config === null || typeof config !== 'object') throw new TypeError(`${where}: config is not an AudioDecoderConfig.`);
    const o = config;
    const codec = codecString(o, where);
    const description = descriptionOf(o.description, where);
    if (o.numberOfChannels === undefined) throw new TypeError(`${where}: required member numberOfChannels is undefined.`);
    const channels = enforce(o.numberOfChannels, where, 'numberOfChannels', 0, U32);
    if (o.sampleRate === undefined) throw new TypeError(`${where}: required member sampleRate is undefined.`);
    const rate = enforce(o.sampleRate, where, 'sampleRate', 0, U32);
    if (channels === 0) throw new TypeError(`${where}: numberOfChannels must not be 0.`);
    if (rate === 0) throw new TypeError(`${where}: sampleRate must not be 0.`);
    const parsed = audioCodec(codec);
    let supported = !!parsed;
    if (parsed) {
      const cp = caps();
      if (parsed.codec === 'aac') supported = cp.aac;
      else if (parsed.codec === 'opus') supported = cp.opus && channels <= 255 && (channels <= 2 || !!description);
      else if (parsed.codec === 'flac') supported = false;
      else if (parsed.codec === 'vorbis') supported = !!description;
      if (rate > 768000 || channels > 32) supported = false;
    }
    return { supported, parsed, codec, description, channels, rate };
  }
  function videoEncoderConfig(config, where) {
    if (config === null || typeof config !== 'object') throw new TypeError(`${where}: config is not a VideoEncoderConfig.`);
    const o = config;
    const alpha = o.alpha === undefined ? 'discard' : enumOf(o.alpha, ['keep', 'discard'], where, 'AlphaOption');
    let avcFormat = 'avc';
    if (o.avc !== undefined && o.avc !== null) {
      if (typeof o.avc !== 'object') throw new TypeError(`${where}: avc is not an AvcEncoderConfig.`);
      if (o.avc.format !== undefined) avcFormat = enumOf(o.avc.format, ['annexb', 'avc'], where, 'AvcBitstreamFormat');
    }
    const bitrate = o.bitrate === undefined ? undefined : enforce(o.bitrate, where, 'bitrate', 0, U64);
    const bitrateMode = o.bitrateMode === undefined ? 'variable' : enumOf(o.bitrateMode, ['constant', 'variable', 'quantizer'], where, 'VideoEncoderBitrateMode');
    const codec = codecString(o, where);
    const contentHint = o.contentHint === undefined ? '' : String(o.contentHint);
    const n = (k) => (o[k] === undefined ? undefined : enforce(o[k], where, k, 0, U32));
    const displayHeight = n('displayHeight'), displayWidth = n('displayWidth');
    let framerate;
    if (o.framerate !== undefined) {
      framerate = Number(o.framerate);
      if (!Number.isFinite(framerate)) throw new TypeError(`${where}: framerate is not finite.`);
    }
    if (o.hardwareAcceleration !== undefined) enumOf(o.hardwareAcceleration, ['no-preference', 'prefer-hardware', 'prefer-software'], where, 'HardwareAcceleration');
    if (o.height === undefined) throw new TypeError(`${where}: required member height is undefined.`);
    const height = enforce(o.height, where, 'height', 0, U32);
    if (o.hevc !== undefined && o.hevc !== null && o.hevc.format !== undefined) enumOf(o.hevc.format, ['annexb', 'hevc'], where, 'HevcBitstreamFormat');
    const latencyMode = o.latencyMode === undefined ? 'quality' : enumOf(o.latencyMode, ['quality', 'realtime'], where, 'LatencyMode');
    const scalabilityMode = o.scalabilityMode === undefined ? undefined : String(o.scalabilityMode);
    if (o.width === undefined) throw new TypeError(`${where}: required member width is undefined.`);
    const width = enforce(o.width, where, 'width', 0, U32);
    if (width === 0 || height === 0) throw new TypeError(`${where}: width and height must not be 0.`);
    if ((displayWidth === undefined) !== (displayHeight === undefined)) throw new TypeError(`${where}: displayWidth and displayHeight must be given together.`);
    if (displayWidth === 0 || displayHeight === 0) throw new TypeError(`${where}: display size must not be 0.`);
    if (framerate !== undefined && !(framerate > 0)) throw new TypeError(`${where}: framerate must be greater than 0.`);
    if (bitrate === 0) throw new TypeError(`${where}: bitrate must not be 0.`);
    const parsed = videoCodec(codec.trim() === codec ? codec : '');
    const cp = caps();
    let supported = !!parsed;
    let layers = 1;
    if (scalabilityMode !== undefined) {
      const m = /^L1T([123])$/.exec(scalabilityMode);
      if (!m) supported = false; else layers = +m[1];
    }
    if (parsed) {
      if (parsed.codec === 'vp8') supported = supported && cp.vpxEncode;
      else if (parsed.codec === 'vp9') supported = supported && cp.vpxEncode && parsed.profile === 0;
      else if (parsed.codec === 'h264') supported = supported && cp.h264Encode && layers === 1 && width % 2 === 0 && height % 2 === 0;
      else supported = false;
      if (width > 8192 || height > 8192) supported = false;
      if (alpha === 'keep') supported = false;
      if (bitrateMode === 'quantizer' && parsed.codec === 'h264') supported = false;
    }
    return {
      supported, parsed, codec, width, height, displayWidth: displayWidth || width, displayHeight: displayHeight || height,
      bitrate: bitrate === undefined ? 0 : Math.min(bitrate, U32), framerate: framerate || 30, latencyMode, bitrateMode,
      avcFormat, layers, contentHint, alpha,
    };
  }
  function audioEncoderConfig(config, where) {
    if (config === null || typeof config !== 'object') throw new TypeError(`${where}: config is not an AudioEncoderConfig.`);
    const o = config;
    let aacFormat = 'aac';
    if (o.aac !== undefined && o.aac !== null && o.aac.format !== undefined) aacFormat = enumOf(o.aac.format, ['aac', 'adts'], where, 'AacBitstreamFormat');
    const bitrate = o.bitrate === undefined ? undefined : enforce(o.bitrate, where, 'bitrate', 0, U64);
    const bitrateMode = o.bitrateMode === undefined ? 'variable' : enumOf(o.bitrateMode, ['constant', 'variable'], where, 'BitrateMode');
    const codec = codecString(o, where);
    if (o.numberOfChannels === undefined) throw new TypeError(`${where}: required member numberOfChannels is undefined.`);
    const channels = enforce(o.numberOfChannels, where, 'numberOfChannels', 0, U32);
    let opus = {};
    if (o.opus !== undefined && o.opus !== null) {
      const p = o.opus;
      const c = p.complexity === undefined ? undefined : enforce(p.complexity, where, 'complexity', 0, U32);
      const fd = p.frameDuration === undefined ? 20000 : enforce(p.frameDuration, where, 'frameDuration', 0, U64);
      const format = p.format === undefined ? 'opus' : enumOf(p.format, ['opus', 'ogg'], where, 'OpusBitstreamFormat');
      const pl = p.packetlossperc === undefined ? 0 : enforce(p.packetlossperc, where, 'packetlossperc', 0, U32);
      const signal = p.signal === undefined ? 'auto' : enumOf(p.signal, ['auto', 'music', 'voice'], where, 'OpusSignal');
      const application = p.application === undefined ? 'audio' : enumOf(p.application, ['voip', 'audio', 'lowdelay'], where, 'OpusApplication');
      if (fd < 2500 || fd > 120000 || fd % 2500 !== 0) throw new TypeError(`${where}: invalid opus frameDuration.`);
      if (c !== undefined && c > 10) throw new TypeError(`${where}: invalid opus complexity.`);
      if (pl > 100) throw new TypeError(`${where}: invalid opus packetlossperc.`);
      opus = { format, signal, application, complexity: c === undefined ? 9 : c, frameDuration: fd, packetlossperc: pl, useinbandfec: !!p.useinbandfec, usedtx: !!p.usedtx };
    }
    if (bitrate !== undefined && (bitrate === 0 || bitrate > U32)) throw new TypeError(`${where}: invalid bitrate.`);
    if (o.sampleRate === undefined) throw new TypeError(`${where}: required member sampleRate is undefined.`);
    const rate = enforce(o.sampleRate, where, 'sampleRate', 0, U32);
    if (channels === 0) throw new TypeError(`${where}: numberOfChannels must not be 0.`);
    if (rate === 0) throw new TypeError(`${where}: sampleRate must not be 0.`);
    const parsed = audioCodec(codec);
    const cp = caps();
    let supported = !!parsed;
    if (parsed) {
      if (parsed.codec === 'opus') {
        if (bitrate !== undefined && (bitrate < 6000 || bitrate > 510000)) throw new TypeError(`${where}: the bitrate is out of Opus's range.`);
        // Other rates are resampled to 48 kHz.
        supported = cp.opusEncode && channels <= 2 && rate >= 3000 && rate <= 768000 && (opus.format || 'opus') === 'opus';
      } else if (/^pcm-/.test(parsed.codec)) {
        supported = false;
      } else {
        supported = false;
      }
    }
    return { supported, parsed, codec, channels, rate, bitrate: bitrate === undefined ? 0 : Math.min(bitrate, U32), opus, bitrateMode, aacFormat };
  }

  // ------------------------------------------------------------ codecs
  // https://w3c.github.io/webcodecs/#codec-processing-model-section
  // One machinery for the four interfaces: a control message queue, the
  // codec's media job, the outputs as tasks.
  const CODEC = new WeakMap();
  const jobs = new Map();
  N.jobHook((job, kind, ...args) => {
    const fn = jobs.get(job);
    if (fn) fn(kind, args);
  });
  class Codec {
    constructor(owner, kind, init, where) {
      if (init === undefined || init === null || typeof init !== 'object') throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      if (init.error === undefined) throw new TypeError(`${where}: required member error is undefined.`);
      if (typeof init.error !== 'function') throw new TypeError(`${where}: member error is not a function.`);
      if (init.output === undefined) throw new TypeError(`${where}: required member output is undefined.`);
      if (typeof init.output !== 'function') throw new TypeError(`${where}: member output is not a function.`);
      this.owner = owner;
      this.kind = kind;
      this.output = init.output;
      this.error = init.error;
      this.state = 'unconfigured';
      this.queueSize = 0;
      this.dequeueScheduled = false;
      this.flushes = [];
      this.job = 0;
      this.config = null;
      // The configuration of the outputs coming (`config` once the
      // inputs before a reconfiguration are done).
      this.outConfig = null;
      this.reconfigs = [];
      // Encoders: the orientation of each input in the job.
      this.orients = [];
      this.orientation = null;
      this.needKey = true;
      this.pending = new Map();
      this.generation = 0;
      this.activeOutputConfig = null;
      this.blocked = false;
      this.messages = [];
    }
    // https://w3c.github.io/webcodecs/#schedule-dequeue-event
    scheduleDequeue() {
      if (this.dequeueScheduled) return;
      this.dequeueScheduled = true;
      queueTask(() => {
        this.dequeueScheduled = false;
        if (this.state === 'closed') return;
        this.owner.dispatchEvent(new Event('dequeue'));
      });
    }
    ensureJob() {
      if (this.job) return true;
      const job = N.jobStart();
      if (!job) return false;
      this.job = job;
      const g = this.generation;
      jobs.set(job, (kind, args) => this.event(kind, args, g));
      return true;
    }
    closeJob() {
      if (this.job) {
        jobs.delete(this.job);
        N.jobClose(this.job);
        this.job = 0;
      }
    }
    // https://w3c.github.io/webcodecs/#reset-videodecoder (and the others)
    reset(exception) {
      if (this.state === 'closed') throw fail('The codec is closed.', 'InvalidStateError');
      this.state = 'unconfigured';
      this.generation++;
      this.closeJob();
      this.needKey = true;
      this.orients = [];
      this.orientation = null;
      this.pending.clear();
      this.activeOutputConfig = null;
      if (this.queueSize > 0) {
        this.queueSize = 0;
        this.scheduleDequeue();
      }
      const flushes = this.flushes.splice(0);
      for (const f of flushes) f.reject(exception);
    }
    close(exception) {
      this.reset(exception);
      this.state = 'closed';
      if (exception && exception.name !== 'AbortError') {
        const error = this.error;
        try { error.call(undefined, exception); } catch (e) { reportError(e); }
      }
    }
    // A codec error (closes the codec, as a task).
    fatal(name, message) {
      const gen = this.generation;
      // Flushes from now on wait for this error, not the job.
      this.failGen = gen;
      queueTask(() => {
        if (gen !== this.generation || this.state === 'closed') return;
        this.close(fail(message, name));
      });
    }
    event(kind, args, gen) {
      if (gen !== this.generation || this.state === 'closed') return;
      if (kind === 'error') { this.close(fail(args[1], args[0])); return; }
      if (kind === 'flushed') {
        if (this.reconfigs.length && this.reconfigs[0].id === args[0]) {
          this.outConfig = this.reconfigs.shift().cfg;
          this.activeOutputConfig = null;
          return;
        }
        const i = this.flushes.findIndex((f) => f.id === args[0]);
        // After the outputs' and dequeue events queued before it.
        if (i >= 0) { const [f] = this.flushes.splice(i, 1); queueTask(() => {
          if (gen === this.generation) f.resolve();
          else f.reject(fail('The codec was reset.', 'AbortError'));
        }); }
        return;
      }
      if (kind === 'done') {
        // One input fully processed.
        this.orients.shift();
        if (this.queueSize > 0) { this.queueSize--; this.scheduleDequeue(); }
        return;
      }
      this.owner.__output(kind, args);
    }
    callOutput(...args) {
      try { this.output.call(undefined, ...args); } catch (e) { reportError(e); }
    }
  }
  const reportError = (e) => { try { G.reportError(e); } catch (x) { /* ignore */ } };
  let flushIds = 0;
  const flushCodec = (c, where) => {
    if (c.state !== 'configured') return Promise.reject(fail(`${where}: The codec is not configured.`, 'InvalidStateError'));
    c.needKey = true;
    const id = ++flushIds;
    return new Promise((resolve, reject) => {
      c.flushes.push({ id, resolve, reject });
      if (c.job && c.failGen !== c.generation) N.codecFlush(c.job, id);
    });
  };
  const codecOf = (o, iface) => brand(CODEC, o, iface);
  // Starts the codec of a supported configuration; an unsupported one
  // closes the codec with NotSupportedError (asynchronously).
  const configureCodec = (c, cfg, json) => {
    if (c.state === 'configured' && c.job && cfg.supported && c.failGen !== c.generation) {
      // Configured again: the inputs before it finish with the old
      // configuration (its outputs and their metadata), then the job
      // switches.
      const id = ++flushIds;
      c.reconfigs.push({ id, cfg });
      c.needKey = true;
      N.codecFlush(c.job, id);
      N.codecConfigure(c.job, JSON.stringify(json), cfg.description ? cfg.description.buffer : null);
      return;
    }
    c.state = 'configured';
    c.needKey = true;
    c.outConfig = cfg;
    c.reconfigs = [];
    c.activeOutputConfig = null;
    c.generation++;
    c.closeJob();
    if (!cfg.supported) { c.fatal('NotSupportedError', `The configuration is not supported: ${cfg.codec}`); return; }
    if (!c.ensureJob()) { c.fatal('NotSupportedError', 'Codecs are not available here.'); return; }
    N.codecConfigure(c.job, JSON.stringify(json), cfg.description ? cfg.description.buffer : null);
  };
  const support = (fn, config, keys, where) => new Promise((resolve) => {
    const cfg = fn(config, where);
    if (cfg.description === undefined && config.description !== undefined) cfg.description = undefined;
    const out = cloneKnown(config, keys);
    // The Opus options with their defaults, and no others.
    if (out.opus !== undefined && cfg.opus) out.opus = Object.assign({}, cfg.opus);
    resolve({ supported: !!cfg.supported, config: out });
  });

  // VideoDecoder: https://w3c.github.io/webcodecs/#videodecoder-interface
  class VideoDecoder extends EventTarget {
    constructor(init) {
      const where = "Failed to construct 'VideoDecoder'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      const c = new Codec(null, 'video-decoder', init, where);
      super();
      c.owner = this;
      CODEC.set(this, c);
      this.__output = (kind, args) => {
        if (kind !== 'picture') return;
        const s = CODEC.get(this);
        const frame = pictureFrame(args, s.outConfig);
        if (s.pending.size) {
          const meta = s.pending.get(frame.timestamp);
          if (meta) { s.pending.delete(frame.timestamp); VF.get(frame).duration = meta.duration; }
        }
        s.callOutput(frame);
      };
      Object.defineProperty(this, '__output', { enumerable: false });
    }
    get state() { return codecOf(this, 'VideoDecoder').state; }
    get decodeQueueSize() { return codecOf(this, 'VideoDecoder').queueSize; }
    configure(config) {
      const where = "Failed to execute 'configure' on 'VideoDecoder'";
      const c = codecOf(this, 'VideoDecoder');
      const cfg = videoDecoderConfig(config, where);
      if (c.state === 'closed') throw fail(`${where}: The codec is closed.`, 'InvalidStateError');
      c.config = cfg;
      configureCodec(c, cfg, {
        kind: 'video-decoder', codec: cfg.parsed ? cfg.parsed.codec : '', profile: cfg.parsed && cfg.parsed.profile || 0,
        width: cfg.codedWidth || 0, height: cfg.codedHeight || 0, latency: cfg.optimizeForLatency,
      });
    }
    decode(chunk) {
      const where = "Failed to execute 'decode' on 'VideoDecoder'";
      const c = codecOf(this, 'VideoDecoder');
      if (!(chunk instanceof EncodedVideoChunk)) throw new TypeError(`${where}: parameter 1 is not of type 'EncodedVideoChunk'.`);
      if (c.state !== 'configured') throw fail(`${where}: The codec is not configured.`, 'InvalidStateError');
      const s = CHUNK.get(chunk);
      if (c.needKey) {
        if (s.type !== 'key') throw fail(`${where}: A key frame is required after configure() or flush().`, 'DataError');
        c.needKey = false;
      }
      c.queueSize++;
      if (s.duration !== null) c.pending.set(s.timestamp, { duration: s.duration });
      if (c.job) N.codecDecode(c.job, s.bytes.buffer, s.bytes.byteOffset, s.bytes.byteLength, s.type === 'key', s.timestamp, s.duration === null ? -1 : s.duration);
    }
    flush() { return flushCodec(codecOf(this, 'VideoDecoder'), "Failed to execute 'flush' on 'VideoDecoder'"); }
    reset() { codecOf(this, 'VideoDecoder').reset(fail('reset() was called.', 'AbortError')); }
    close() { codecOf(this, 'VideoDecoder').close(fail('close() was called.', 'AbortError')); }
    static isConfigSupported(config) {
      try {
        return support(videoDecoderConfig, config, VIDEO_DECODER_KEYS, "Failed to execute 'isConfigSupported' on 'VideoDecoder'");
      } catch (e) { return Promise.reject(e); }
    }
  }
  handler(VideoDecoder.prototype, 'dequeue');
  tag(VideoDecoder, 'VideoDecoder');
  global('VideoDecoder', VideoDecoder);

  // CICP code points → WebCodecs names (null: not one of them).
  const CICP_PRIMARIES = { 1: 'bt709', 5: 'bt470bg', 6: 'smpte170m', 9: 'bt2020', 12: 'smpte432' };
  const CICP_TRANSFER = { 1: 'bt709', 6: 'smpte170m', 13: 'iec61966-2-1', 8: 'linear', 16: 'pq', 18: 'hlg' };
  const CICP_MATRIX = { 0: 'rgb', 1: 'bt709', 5: 'bt470bg', 6: 'smpte170m', 9: 'bt2020-ncl' };
  // A decoded picture (from the media job): [data, width, height, format,
  // timestamp, primaries, transfer, matrix, fullRange].
  function pictureFrame(args, cfg) {
    const [data, width, height, format, timestamp, prim, trans, matrix, full] = args;
    const p = {
      width, height, timestamp,
      primaries: CICP_PRIMARIES[prim] || null, transfer: CICP_TRANSFER[trans] || null,
      matrix: CICP_MATRIX[matrix] || null, fullRange: !!full,
    };
    const bytes = new Uint8Array(data);
    const layout = computeLayout(format, { x: 0, y: 0, width: p.width, height: p.height }, undefined, 'decode');
    let visible = { x: 0, y: 0, width: p.width, height: p.height };
    let [dw, dh] = [p.width, p.height];
    if (cfg && cfg.aspect) {
      dw = Math.round(p.height * cfg.aspect[0] / cfg.aspect[1]);
      dh = p.height;
    }
    const cs = cfg && cfg.colorSpace ? Object.assign({}, cfg.colorSpace) : {
      primaries: p.primaries || null, transfer: p.transfer || null, matrix: p.matrix || null, fullRange: p.fullRange === undefined ? null : p.fullRange,
    };
    return makeFrame({
      res: resource(format, p.width, p.height, bytes, layout), format, visible, displayW: dw, displayH: dh,
      timestamp: p.timestamp, duration: null,
      colorSpace: cs, rotation: cfg ? cfg.rotation : 0, flip: cfg ? cfg.flip : false, metadata: {},
    });
  }

  // AudioDecoder: https://w3c.github.io/webcodecs/#audiodecoder-interface
  class AudioDecoder extends EventTarget {
    constructor(init) {
      const where = "Failed to construct 'AudioDecoder'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      const c = new Codec(null, 'audio-decoder', init, where);
      super();
      c.owner = this;
      CODEC.set(this, c);
      this.__output = (kind, args) => {
        if (kind !== 'audio') return;
        const s = CODEC.get(this);
        const [data, rate, channels, timestamp] = args;
        s.callOutput(makeAudioData(new Float32Array(data), rate, channels, timestamp));
      };
      Object.defineProperty(this, '__output', { enumerable: false });
    }
    get state() { return codecOf(this, 'AudioDecoder').state; }
    get decodeQueueSize() { return codecOf(this, 'AudioDecoder').queueSize; }
    configure(config) {
      const where = "Failed to execute 'configure' on 'AudioDecoder'";
      const c = codecOf(this, 'AudioDecoder');
      const cfg = audioDecoderConfig(config, where);
      if (c.state === 'closed') throw fail(`${where}: The codec is closed.`, 'InvalidStateError');
      c.config = cfg;
      configureCodec(c, cfg, {
        kind: 'audio-decoder', codec: cfg.parsed ? cfg.parsed.codec : '', rate: cfg.rate, channels: cfg.channels,
      });
    }
    decode(chunk) {
      const where = "Failed to execute 'decode' on 'AudioDecoder'";
      const c = codecOf(this, 'AudioDecoder');
      if (!(chunk instanceof EncodedAudioChunk)) throw new TypeError(`${where}: parameter 1 is not of type 'EncodedAudioChunk'.`);
      if (c.state !== 'configured') throw fail(`${where}: The codec is not configured.`, 'InvalidStateError');
      const s = CHUNK.get(chunk);
      if (c.needKey) {
        if (s.type !== 'key') throw fail(`${where}: A key frame is required after configure() or flush().`, 'DataError');
        c.needKey = false;
      }
      c.queueSize++;
      if (c.job) N.codecDecode(c.job, s.bytes.buffer, s.bytes.byteOffset, s.bytes.byteLength, s.type === 'key', s.timestamp, s.duration === null ? -1 : s.duration);
    }
    flush() { return flushCodec(codecOf(this, 'AudioDecoder'), "Failed to execute 'flush' on 'AudioDecoder'"); }
    reset() { codecOf(this, 'AudioDecoder').reset(fail('reset() was called.', 'AbortError')); }
    close() { codecOf(this, 'AudioDecoder').close(fail('close() was called.', 'AbortError')); }
    static isConfigSupported(config) {
      try {
        return support(audioDecoderConfig, config, AUDIO_DECODER_KEYS, "Failed to execute 'isConfigSupported' on 'AudioDecoder'");
      } catch (e) { return Promise.reject(e); }
    }
  }
  handler(AudioDecoder.prototype, 'dequeue');
  tag(AudioDecoder, 'AudioDecoder');
  global('AudioDecoder', AudioDecoder);

  // VideoEncoder: https://w3c.github.io/webcodecs/#videoencoder-interface
  class VideoEncoder extends EventTarget {
    constructor(init) {
      const where = "Failed to construct 'VideoEncoder'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      const c = new Codec(null, 'video-encoder', init, where);
      super();
      c.owner = this;
      CODEC.set(this, c);
      this.__output = (kind, args) => {
        if (kind !== 'chunk') return;
        const s = CODEC.get(this);
        const [data, key, timestamp, duration, description] = args;
        const a = { key, description, layer: 0 };
        const chunk = makeChunk(EncodedVideoChunk, {
          type: key ? 'key' : 'delta', timestamp, duration: duration < 0 ? null : duration,
          bytes: new Uint8Array(data),
        });
        const meta = {};
        const cfg = s.outConfig;
        if (a.key || !s.activeOutputConfig) {
          const dc = { codec: cfg.codec, codedWidth: cfg.width, codedHeight: cfg.height, displayAspectWidth: cfg.displayWidth, displayAspectHeight: cfg.displayHeight };
          dc.colorSpace = { primaries: 'bt709', transfer: 'bt709', matrix: 'bt709', fullRange: false };
          if (a.description) dc.description = new Uint8Array(a.description);
          // The orientation of the frame being encoded.
          const [rotation, flip] = s.orients[0] || [0, false];
          dc.rotation = rotation;
          dc.flip = flip;
          const key = JSON.stringify([dc.codec, dc.codedWidth, dc.codedHeight, rotation, flip, a.description ? Array.from(new Uint8Array(a.description)) : null]);
          if (s.activeOutputConfig !== key) {
            s.activeOutputConfig = key;
            meta.decoderConfig = dc;
          }
        }
        if (cfg.layers > 1) meta.svc = { temporalLayerId: a.layer || 0 };
        s.callOutput(chunk, meta);
      };
      Object.defineProperty(this, '__output', { enumerable: false });
    }
    get state() { return codecOf(this, 'VideoEncoder').state; }
    get encodeQueueSize() { return codecOf(this, 'VideoEncoder').queueSize; }
    configure(config) {
      const where = "Failed to execute 'configure' on 'VideoEncoder'";
      const c = codecOf(this, 'VideoEncoder');
      const cfg = videoEncoderConfig(config, where);
      if (c.state === 'closed') throw fail(`${where}: The codec is closed.`, 'InvalidStateError');
      c.config = cfg;
      configureCodec(c, cfg, {
        kind: 'video-encoder', codec: cfg.parsed ? cfg.parsed.codec : '', width: cfg.width, height: cfg.height,
        bitrate: cfg.bitrate, framerate: cfg.framerate, realtime: cfg.latencyMode === 'realtime',
        annexb: cfg.avcFormat === 'annexb', layers: cfg.layers, quantizer: cfg.bitrateMode === 'quantizer',
        constant: cfg.bitrateMode === 'constant',
      });
      c.needKey = false;
      // The frames after a configure() may have another orientation.
      c.orientation = null;
    }
    encode(frame, options) {
      const where = "Failed to execute 'encode' on 'VideoEncoder'";
      const c = codecOf(this, 'VideoEncoder');
      if (!(frame instanceof VideoFrame)) throw new TypeError(`${where}: parameter 1 is not of type 'VideoFrame'.`);
      const o = dict(options, where, 'VideoEncoderEncodeOptions');
      const keyFrame = !!o.keyFrame;
      let quantizer;
      if (o.vp9 && o.vp9.quantizer !== undefined) quantizer = enforce(o.vp9.quantizer, where, 'quantizer', 0, 63);
      if (o.av1 && o.av1.quantizer !== undefined) quantizer = enforce(o.av1.quantizer, where, 'quantizer', 0, 63);
      if (o.avc && o.avc.quantizer !== undefined) quantizer = enforce(o.avc.quantizer, where, 'quantizer', 0, 51);
      const s = VF.get(frame);
      if (!s.res) throw new TypeError(`${where}: The VideoFrame is closed.`);
      if (c.state !== 'configured') throw fail(`${where}: The codec is not configured.`, 'InvalidStateError');
      // One orientation per configuration.
      const orient = [s.rotation, s.flip];
      if (c.orientation && (c.orientation[0] !== orient[0] || c.orientation[1] !== orient[1])) {
        throw fail(`${where}: The frame's orientation differs from the earlier frames'.`, 'DataError');
      }
      c.orientation = orient;
      const cfg = c.config;
      c.queueSize++;
      if (c.job) {
        c.orients.push(orient);
        const data = frameI420(s, cfg.width, cfg.height);
        N.codecEncodeVideo(c.job, data, cfg.width, cfg.height, s.timestamp, s.duration === null ? -1 : s.duration, keyFrame);
      }
    }
    flush() { return flushCodec(codecOf(this, 'VideoEncoder'), "Failed to execute 'flush' on 'VideoEncoder'"); }
    reset() { codecOf(this, 'VideoEncoder').reset(fail('reset() was called.', 'AbortError')); }
    close() { codecOf(this, 'VideoEncoder').close(fail('close() was called.', 'AbortError')); }
    static isConfigSupported(config) {
      try {
        return support(videoEncoderConfig, config, VIDEO_ENCODER_KEYS, "Failed to execute 'isConfigSupported' on 'VideoEncoder'");
      } catch (e) { return Promise.reject(e); }
    }
  }
  handler(VideoEncoder.prototype, 'dequeue');
  tag(VideoEncoder, 'VideoEncoder');
  global('VideoEncoder', VideoEncoder);

  // AudioEncoder: https://w3c.github.io/webcodecs/#audioencoder-interface
  class AudioEncoder extends EventTarget {
    constructor(init) {
      const where = "Failed to construct 'AudioEncoder'";
      if (arguments.length < 1) throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      const c = new Codec(null, 'audio-encoder', init, where);
      super();
      c.owner = this;
      CODEC.set(this, c);
      this.__output = (kind, args) => {
        if (kind !== 'chunk') return;
        const s = CODEC.get(this);
        const [data, , timestamp, duration, description] = args;
        const a = { description };
        const chunk = makeChunk(EncodedAudioChunk, {
          type: 'key', timestamp, duration: duration < 0 ? null : duration, bytes: new Uint8Array(data),
        });
        const meta = {};
        if (!s.activeOutputConfig) {
          s.activeOutputConfig = 'set';
          const dc = { codec: s.outConfig.codec, sampleRate: s.outConfig.rate, numberOfChannels: s.outConfig.channels };
          if (a.description) dc.description = new Uint8Array(a.description);
          meta.decoderConfig = dc;
        }
        s.callOutput(chunk, meta);
      };
      Object.defineProperty(this, '__output', { enumerable: false });
    }
    get state() { return codecOf(this, 'AudioEncoder').state; }
    get encodeQueueSize() { return codecOf(this, 'AudioEncoder').queueSize; }
    configure(config) {
      const where = "Failed to execute 'configure' on 'AudioEncoder'";
      const c = codecOf(this, 'AudioEncoder');
      const cfg = audioEncoderConfig(config, where);
      if (c.state === 'closed') throw fail(`${where}: The codec is closed.`, 'InvalidStateError');
      c.config = cfg;
      configureCodec(c, cfg, {
        kind: 'audio-encoder', codec: cfg.parsed ? cfg.parsed.codec : '', rate: cfg.rate, channels: cfg.channels,
        bitrate: cfg.bitrate, frameUs: cfg.opus.frameDuration || 20000, complexity: cfg.opus.complexity === undefined ? -1 : cfg.opus.complexity,
        constant: cfg.bitrateMode === 'constant', fec: !!cfg.opus.useinbandfec, dtx: !!cfg.opus.usedtx, loss: cfg.opus.packetlossperc || 0,
      });
      c.needKey = false;
    }
    encode(data) {
      const where = "Failed to execute 'encode' on 'AudioEncoder'";
      const c = codecOf(this, 'AudioEncoder');
      if (!(data instanceof AudioData)) throw new TypeError(`${where}: parameter 1 is not of type 'AudioData'.`);
      const s = AD.get(data);
      if (s.closed) throw new TypeError(`${where}: The AudioData is closed.`);
      if (c.state !== 'configured') throw fail(`${where}: The codec is not configured.`, 'InvalidStateError');
      if (s.channels !== c.config.channels || s.rate !== c.config.rate) {
        c.fatal('EncodingError', 'The AudioData does not match the configuration.');
        return;
      }
      c.queueSize++;
      if (c.job) {
        const samples = audioSamples(s);
        N.codecEncodeAudio(c.job, samples.buffer, s.timestamp);
      }
    }
    flush() { return flushCodec(codecOf(this, 'AudioEncoder'), "Failed to execute 'flush' on 'AudioEncoder'"); }
    reset() { codecOf(this, 'AudioEncoder').reset(fail('reset() was called.', 'AbortError')); }
    close() { codecOf(this, 'AudioEncoder').close(fail('close() was called.', 'AbortError')); }
    static isConfigSupported(config) {
      try {
        return support(audioEncoderConfig, config, AUDIO_ENCODER_KEYS, "Failed to execute 'isConfigSupported' on 'AudioEncoder'");
      } catch (e) { return Promise.reject(e); }
    }
  }
  handler(AudioEncoder.prototype, 'dequeue');
  tag(AudioEncoder, 'AudioEncoder');
  global('AudioEncoder', AudioEncoder);

  // ------------------------------------------------------------ ImageDecoder
  // https://w3c.github.io/webcodecs/#imagedecoder-interface
  // Images decode in the renderer as for <img> (its image decoders): the
  // still image, or every frame of an animation.
  const IMAGE_TYPES = ['image/png', 'image/jpeg', 'image/jpg', 'image/gif', 'image/webp', 'image/bmp', 'image/x-icon', 'image/vnd.microsoft.icon'];
  const ID = new WeakMap();
  const TRACKS = new WeakMap();
  class ImageTrack {
    constructor() { throw illegal(); }
    get animated() { return TRACKS.get(this).animated; }
    get frameCount() { return TRACKS.get(this).frameCount; }
    get repetitionCount() { return TRACKS.get(this).repetitionCount; }
    get selected() { return TRACKS.get(this).selected; }
    set selected(v) {
      const t = TRACKS.get(this);
      if (t.decoder.closed) return;
      const want = !!v;
      if (want === t.selected) return;
      t.selected = want;
      t.list.selectedIndexValue = want ? 0 : -1;
    }
  }
  tag(ImageTrack, 'ImageTrack');
  global('ImageTrack', ImageTrack);
  const TL = new WeakMap();
  class ImageTrackList {
    constructor() { throw illegal(); }
    get length() { return TL.get(this).tracks.length; }
    get selectedIndex() { return TL.get(this).selectedIndexValue; }
    get selectedTrack() { const l = TL.get(this); return l.selectedIndexValue < 0 ? null : l.tracks[l.selectedIndexValue]; }
    get ready() { return TL.get(this).ready; }
  }
  tag(ImageTrackList, 'ImageTrackList');
  global('ImageTrackList', ImageTrackList);
  const trackListProxy = (l) => new Proxy(l.obj, {
    get(target, prop, recv) {
      if (typeof prop === 'string' && /^\d+$/.test(prop)) return l.tracks[+prop];
      return Reflect.get(target, prop, target);
    },
    has(target, prop) {
      if (typeof prop === 'string' && /^\d+$/.test(prop)) return +prop < l.tracks.length;
      return Reflect.has(target, prop);
    },
  });
  class ImageDecoder {
    constructor(init) {
      const where = "Failed to construct 'ImageDecoder'";
      if (init === undefined || init === null || typeof init !== 'object') throw new TypeError(`${where}: 1 argument required, but only 0 present.`);
      const o = init;
      const colorSpaceConversion = o.colorSpaceConversion === undefined ? 'default' : enumOf(o.colorSpaceConversion, ['none', 'default'], where, 'ColorSpaceConversion');
      if (o.data === undefined) throw new TypeError(`${where}: required member data is undefined.`);
      const desiredHeight = o.desiredHeight === undefined ? undefined : enforce(o.desiredHeight, where, 'desiredHeight', 0, U32);
      const desiredWidth = o.desiredWidth === undefined ? undefined : enforce(o.desiredWidth, where, 'desiredWidth', 0, U32);
      const preferAnimation = o.preferAnimation === undefined ? undefined : !!o.preferAnimation;
      const transfer = checkTransfer(o.transfer, where);
      if (o.type === undefined) throw new TypeError(`${where}: required member type is undefined.`);
      const type = String(o.type);
      if (!/^[A-Za-z0-9!#$&^_.+-]+\/[A-Za-z0-9!#$&^_.+-]+$/.test(type)) throw new TypeError(`${where}: type is not a valid MIME type.`);
      const isStream = typeof G.ReadableStream === 'function' && o.data instanceof G.ReadableStream;
      if (!isStream && !isBufferSource(o.data)) throw new TypeError(`${where}: data is not a BufferSource or ReadableStream.`);
      if (!isStream && detachedSource(o.data)) throw new TypeError(`${where}: data is detached.`);
      if (!isStream && bytesOf(o.data).byteLength === 0) throw new TypeError(`${where}: data is empty.`);
      if ((desiredWidth === undefined) !== (desiredHeight === undefined)) throw new TypeError(`${where}: desiredWidth and desiredHeight must be given together.`);
      const s = {
        type, closed: false, complete: false, bytes: null, frames: null, error: null,
        colorSpaceConversion, desiredWidth, desiredHeight, preferAnimation,
      };
      ID.set(this, s);
      let completeResolve, completeReject;
      s.completed = new Promise((res, rej) => { completeResolve = res; completeReject = rej; });
      s.completed.catch(() => {});
      const list = { tracks: [], selectedIndexValue: -1, obj: Object.create(ImageTrackList.prototype) };
      let readyResolve, readyReject;
      list.ready = new Promise((res, rej) => { readyResolve = res; readyReject = rej; });
      list.ready.catch(() => {});
      TL.set(list.obj, list);
      s.list = list;
      s.tracksProxy = trackListProxy(list);
      const supportedType = IMAGE_TYPES.includes(type.toLowerCase());
      const finish = (bytes) => {
        if (s.closed) return;
        s.bytes = bytes;
        s.complete = true;
        if (!supportedType) {
          const e = fail(`The image type ${type} is not supported.`, 'NotSupportedError');
          s.error = e;
          readyReject(e); completeReject(e);
          return;
        }
        const raw = N.imageInfo(bytes.buffer, bytes.byteOffset, bytes.byteLength);
        const info = raw && { frames: raw[0], animated: raw[1], repetitions: raw[2], orientation: raw[3] };
        if (!info) {
          const e = fail('The image could not be decoded.', 'EncodingError');
          s.error = e;
          readyReject(e); completeReject(e);
          this.close();
          return;
        }
        const animated = info.frames > 1 || (info.animated && preferAnimation !== false);
        const track = Object.create(ImageTrack.prototype);
        TRACKS.set(track, { animated: info.animated, frameCount: info.frames, repetitionCount: info.repetitions, selected: true, decoder: s, list });
        list.tracks.push(track);
        list.selectedIndexValue = 0;
        s.info = info;
        void animated;
        readyResolve();
        completeResolve();
      };
      if (!isStream) {
        const bytes = copyBytes(o.data);
        detachAll(transfer);
        if (!supportedType) {
          queueTask(() => finish(bytes));
        } else {
          finish(bytes);
        }
      } else {
        const reader = o.data.getReader();
        const parts = [];
        const pump = () => reader.read().then(({ value, done }) => {
          if (s.closed) return;
          if (done) {
            let n = 0;
            for (const p of parts) n += p.byteLength;
            const all = new Uint8Array(n);
            let at = 0;
            for (const p of parts) { all.set(p, at); at += p.byteLength; }
            finish(all);
            return;
          }
          const b = bytesOf(value);
          if (!b) throw new TypeError('The stream gave a chunk that is not a BufferSource.');
          parts.push(b.slice());
          return pump();
        }).catch((e) => {
          if (s.closed) return;
          const err = fail('The stream failed.', 'NotReadableError');
          s.error = err;
          readyReject(err); completeReject(err);
        });
        pump();
      }
    }
    get type() { return ID.get(this).type; }
    get complete() { return ID.get(this).complete; }
    get completed() { return ID.get(this).completed; }
    get tracks() { return ID.get(this).tracksProxy; }
    decode(options) {
      const s = ID.get(this);
      const where = "Failed to execute 'decode' on 'ImageDecoder'";
      try {
        if (s.closed) throw fail(`${where}: The decoder is closed.`, 'InvalidStateError');
        const o = dict(options, where, 'ImageDecodeOptions');
        const completeFramesOnly = o.completeFramesOnly === undefined ? true : !!o.completeFramesOnly;
        const frameIndex = o.frameIndex === undefined ? 0 : enforce(o.frameIndex, where, 'frameIndex', 0, U32);
        void completeFramesOnly;
        if (s.complete && s.list.selectedIndexValue < 0) throw fail(`${where}: No track is selected.`, 'InvalidStateError');
        // Once the tracks are known.
        return s.list.ready.then(() => {
          if (s.closed) throw fail(`${where}: The decoder is closed.`, 'InvalidStateError');
          if (s.list.selectedIndexValue < 0) throw fail(`${where}: No track is selected.`, 'InvalidStateError');
          if (frameIndex >= s.info.frames) throw new RangeError(`${where}: frameIndex is out of range.`);
          const d = N.imageFrame(s.bytes.buffer, s.bytes.byteOffset, s.bytes.byteLength, frameIndex,
            s.desiredWidth || 0, s.desiredHeight || 0);
          if (!d) throw fail(`${where}: The image could not be decoded.`, 'EncodingError');
          const [buf, w, h, ts, dur] = d;
          const bytes = new Uint8Array(buf);
          const fmt = 'RGBA';
          // The EXIF orientation: turned clockwise, then mirrored.
          const [rotation, flip] = [[0, false], [0, false], [0, true], [180, false], [180, true], [90, true], [90, false], [270, true], [270, false]][s.info.orientation || 1];
          const frame = makeFrame({
            res: resource(fmt, w, h, bytes, null), format: fmt, visible: { x: 0, y: 0, width: w, height: h }, displayW: w, displayH: h,
            timestamp: ts, duration: s.info.animated ? dur : null, colorSpace: Object.assign({}, DEFAULT_CS.rgb), rotation, flip, metadata: {},
          });
          return { image: frame, complete: true };
        });
      } catch (e) { return Promise.reject(e); }
    }
    reset() {
      const s = ID.get(this);
      if (s.closed) throw fail("Failed to execute 'reset' on 'ImageDecoder': The decoder is closed.", 'InvalidStateError');
    }
    close() {
      const s = ID.get(this);
      if (s.closed) return;
      s.closed = true;
      const e = fail('close() was called.', 'AbortError');
      s.list.tracks.length = 0;
      s.list.selectedIndexValue = -1;
      if (!s.complete) s.completed.catch(() => {});
      void e;
    }
    static isTypeSupported(type) {
      const t = String(type);
      if (!/^[A-Za-z0-9!#$&^_.+-]+\/[A-Za-z0-9!#$&^_.+-]+$/.test(t)) return Promise.reject(new TypeError("Failed to execute 'isTypeSupported' on 'ImageDecoder': type is not a valid MIME type."));
      return Promise.resolve(IMAGE_TYPES.includes(t.toLowerCase()));
    }
  }
  tag(ImageDecoder, 'ImageDecoder');
  global('ImageDecoder', ImageDecoder);
})
