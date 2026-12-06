//! Uint8Array base64 / hex conversions
//! ([§23.3](https://tc39.es/ecma262/#sec-uint8array-objects)):
//! `Uint8Array.fromBase64`, `Uint8Array.fromHex` and
//! `Uint8Array.prototype.{toBase64, toHex, setFromBase64, setFromHex}`.

use oxide_js_vm::object::TypedKind;
use oxide_js_vm::{
    CallCtx, ErrorType, JsResult, JsStr, ObjRef, ObjectKind, PropertyKey, Value, Vm,
};

use crate::buffer::{bytes, bytes_mut, is_immutable};

type R = JsResult<Value>;

pub(crate) fn init(vm: &mut Vm, ctor: ObjRef, proto: ObjRef) {
    vm.define_method(ctor, "fromBase64", 1, from_base64);
    vm.define_method(ctor, "fromHex", 1, from_hex);
    vm.define_method(proto, "setFromBase64", 1, set_from_base64);
    vm.define_method(proto, "setFromHex", 1, set_from_hex);
    vm.define_method(proto, "toBase64", 0, to_base64);
    vm.define_method(proto, "toHex", 0, to_hex);
}

const STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

#[derive(Clone, Copy, PartialEq, Eq)]
enum LastChunk {
    Loose,
    Strict,
    StopBeforePartial,
}

/// ValidateUint8Array: (object, buffer, byte offset).
fn validate_u8(vm: &mut Vm, v: &Value, method: &str) -> JsResult<(ObjRef, ObjRef, usize)> {
    if let Value::Object(o) = v
        && let ObjectKind::TypedArray(t) = &vm.obj_for_kind(*o).kind
        && t.kind == TypedKind::Uint8
    {
        return Ok((*o, t.buffer, t.offset));
    }
    Err(vm.type_error(&format!(
        "Uint8Array.prototype.{method} called on incompatible receiver"
    )))
}

/// GetOptionsObject.
fn options_object(vm: &mut Vm, v: &Value) -> JsResult<Option<ObjRef>> {
    match v {
        Value::Undefined => Ok(None),
        Value::Object(o) => Ok(Some(*o)),
        _ => Err(vm.type_error("options must be an object")),
    }
}

fn get_opt(vm: &mut Vm, o: Option<ObjRef>, name: &str) -> R {
    match o {
        Some(o) => vm.get(o, &PropertyKey::from_static(name), &Value::Object(o)),
        None => Ok(Value::Undefined),
    }
}

/// Reads the `alphabet` option: true for base64url.
fn alphabet(vm: &mut Vm, o: Option<ObjRef>) -> JsResult<bool> {
    match get_opt(vm, o, "alphabet")? {
        Value::Undefined => Ok(false),
        Value::String(s) if s.eq_str("base64") => Ok(false),
        Value::String(s) if s.eq_str("base64url") => Ok(true),
        _ => Err(vm.type_error("alphabet must be \"base64\" or \"base64url\"")),
    }
}

fn last_chunk(vm: &mut Vm, o: Option<ObjRef>) -> JsResult<LastChunk> {
    match get_opt(vm, o, "lastChunkHandling")? {
        Value::Undefined => Ok(LastChunk::Loose),
        Value::String(s) if s.eq_str("loose") => Ok(LastChunk::Loose),
        Value::String(s) if s.eq_str("strict") => Ok(LastChunk::Strict),
        Value::String(s) if s.eq_str("stop-before-partial") => Ok(LastChunk::StopBeforePartial),
        _ => Err(vm.type_error(
            "lastChunkHandling must be \"loose\", \"strict\" or \"stop-before-partial\"",
        )),
    }
}

/// Result of FromBase64 / FromHex: (read, bytes, error message).
type Decoded = (usize, Vec<u8>, Option<&'static str>);

fn is_ascii_ws(c: u16) -> bool {
    matches!(c, 0x09 | 0x0A | 0x0C | 0x0D | 0x20)
}

fn skip_ws(s: &[u16], mut i: usize) -> usize {
    while i < s.len() && is_ascii_ws(s[i]) {
        i += 1;
    }
    i
}

fn b64_value(c: u16) -> Option<u32> {
    let c = u8::try_from(c).ok()?;
    STD.iter().position(|&x| x == c).map(|p| p as u32)
}

/// DecodeBase64Chunk: `Err` when extra bits are set and must be rejected.
fn decode_chunk(chunk: &[u32], throw_on_extra_bits: bool) -> Result<Vec<u8>, ()> {
    let n = chunk.len();
    let mut v = [0u32; 4];
    v[..n].copy_from_slice(chunk);
    let word = (v[0] << 18) | (v[1] << 12) | (v[2] << 6) | v[3];
    let b = [(word >> 16) as u8, (word >> 8) as u8, word as u8];
    match n {
        2 => {
            if throw_on_extra_bits && b[1] != 0 {
                return Err(());
            }
            Ok(vec![b[0]])
        }
        3 => {
            if throw_on_extra_bits && b[2] != 0 {
                return Err(());
            }
            Ok(vec![b[0], b[1]])
        }
        _ => Ok(b.to_vec()),
    }
}

/// FromBase64 ([§23.3.3.5](https://tc39.es/ecma262/#sec-frombase64)).
fn decode_base64(s: &[u16], url: bool, lch: LastChunk, max: usize) -> Decoded {
    const BAD: Option<&str> = Some("invalid base64 string");
    let mut bytes = Vec::new();
    if max == 0 {
        return (0, bytes, None);
    }
    let mut read = 0;
    let mut chunk: Vec<u32> = Vec::with_capacity(4);
    let mut index = 0;
    let len = s.len();
    loop {
        index = skip_ws(s, index);
        if index == len {
            if !chunk.is_empty() {
                match lch {
                    LastChunk::StopBeforePartial => return (read, bytes, None),
                    LastChunk::Loose => {
                        if chunk.len() == 1 {
                            return (read, bytes, BAD);
                        }
                        bytes.extend(decode_chunk(&chunk, false).unwrap_or_default());
                    }
                    LastChunk::Strict => return (read, bytes, BAD),
                }
            }
            return (len, bytes, None);
        }
        let mut ch = s[index];
        index += 1;
        if ch == u16::from(b'=') {
            if chunk.len() < 2 {
                return (read, bytes, BAD);
            }
            index = skip_ws(s, index);
            if chunk.len() == 2 {
                if index == len {
                    if lch == LastChunk::StopBeforePartial {
                        return (read, bytes, None);
                    }
                    return (read, bytes, BAD);
                }
                if s[index] == u16::from(b'=') {
                    index = skip_ws(s, index + 1);
                }
            }
            if index < len {
                return (read, bytes, BAD);
            }
            match decode_chunk(&chunk, lch == LastChunk::Strict) {
                Ok(b) => bytes.extend(b),
                Err(()) => return (read, bytes, BAD),
            }
            return (len, bytes, None);
        }
        if url {
            if ch == u16::from(b'+') || ch == u16::from(b'/') {
                return (read, bytes, BAD);
            } else if ch == u16::from(b'-') {
                ch = u16::from(b'+');
            } else if ch == u16::from(b'_') {
                ch = u16::from(b'/');
            }
        }
        let Some(val) = b64_value(ch) else {
            return (read, bytes, BAD);
        };
        let remaining = max - bytes.len();
        if (remaining == 1 && chunk.len() == 2) || (remaining == 2 && chunk.len() == 3) {
            return (read, bytes, None);
        }
        chunk.push(val);
        if chunk.len() == 4 {
            bytes.extend(decode_chunk(&chunk, false).unwrap_or_default());
            chunk.clear();
            read = index;
            if bytes.len() == max {
                return (read, bytes, None);
            }
        }
    }
}

/// FromHex ([§23.3.3.6](https://tc39.es/ecma262/#sec-fromhex)).
fn decode_hex(s: &[u16], max: usize) -> Decoded {
    let mut bytes = Vec::new();
    let mut read = 0;
    if !s.len().is_multiple_of(2) {
        return (read, bytes, Some("hex string must have an even length"));
    }
    let hex = |c: u16| char::from_u32(u32::from(c)).and_then(|c| c.to_digit(16));
    while read < s.len() && bytes.len() < max {
        let (Some(a), Some(b)) = (hex(s[read]), hex(s[read + 1])) else {
            return (read, bytes, Some("invalid hex string"));
        };
        read += 2;
        bytes.push((a * 16 + b) as u8);
    }
    (read, bytes, None)
}

fn syntax_error(vm: &mut Vm, msg: &str) -> oxide_js_vm::Throw {
    vm.throw_error(ErrorType::Syntax, msg)
}

/// A new Uint8Array (current realm) holding `data`.
fn new_u8(vm: &mut Vm, data: &[u8]) -> R {
    let ctor = vm
        .intrinsic("Uint8Array")
        .unwrap_or(vm.intrinsics().typed_array);
    let r = vm.construct(
        &Value::Object(ctor),
        &[Value::Number(data.len() as f64)],
        None,
    )?;
    if let Value::Object(o) = r
        && let ObjectKind::TypedArray(t) = &vm.obj_for_kind(o).kind
    {
        let (b, off) = (t.buffer, t.offset);
        if let Some(d) = bytes_mut(vm, b)
            && let Some(dst) = d.get_mut(off..off + data.len())
        {
            dst.copy_from_slice(data);
        }
    }
    Ok(r)
}

fn require_string(vm: &mut Vm, v: &Value) -> JsResult<JsStr> {
    match v {
        Value::String(s) => Ok(s.clone()),
        _ => Err(vm.type_error("argument must be a string")),
    }
}

/// Uint8Array.fromBase64 ( string [ , options ] )
fn from_base64(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let s = require_string(vm, &c.arg(0))?;
    let opts = options_object(vm, &c.arg(1))?;
    let url = alphabet(vm, opts)?;
    let lch = last_chunk(vm, opts)?;
    let (_, data, err) = decode_base64(s.units(), url, lch, usize::MAX);
    if let Some(e) = err {
        return Err(syntax_error(vm, e));
    }
    new_u8(vm, &data)
}

/// Uint8Array.fromHex ( string )
fn from_hex(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let s = require_string(vm, &c.arg(0))?;
    let (_, data, err) = decode_hex(s.units(), usize::MAX);
    if let Some(e) = err {
        return Err(syntax_error(vm, e));
    }
    new_u8(vm, &data)
}

/// Writes decoded bytes into the target and builds `{ read, written }`.
fn finish_set(vm: &mut Vm, o: ObjRef, b: ObjRef, off: usize, dec: Decoded) -> R {
    let (read, data, err) = dec;
    let avail = vm.typed_array_length(o).unwrap_or(0);
    let n = data.len().min(avail);
    if let Some(d) = bytes_mut(vm, b)
        && let Some(dst) = d.get_mut(off..off + n)
    {
        dst.copy_from_slice(&data[..n]);
    }
    if let Some(e) = err {
        return Err(syntax_error(vm, e));
    }
    let r = vm.new_object();
    vm.create_data_property_or_throw(
        r,
        PropertyKey::from_static("read"),
        Value::Number(read as f64),
    )?;
    vm.create_data_property_or_throw(
        r,
        PropertyKey::from_static("written"),
        Value::Number(n as f64),
    )?;
    Ok(Value::Object(r))
}

/// Uint8Array.prototype.setFromBase64 ( string [ , options ] )
fn set_from_base64(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, b, off) = validate_u8(vm, &c.this, "setFromBase64")?;
    if is_immutable(vm, b) {
        return Err(vm.type_error("Uint8Array is backed by an immutable buffer"));
    }
    let s = require_string(vm, &c.arg(0))?;
    let opts = options_object(vm, &c.arg(1))?;
    let url = alphabet(vm, opts)?;
    let lch = last_chunk(vm, opts)?;
    let Some(len) = vm.typed_array_length(o) else {
        return Err(vm.type_error("typed array is detached or out of bounds"));
    };
    let dec = decode_base64(s.units(), url, lch, len);
    finish_set(vm, o, b, off, dec)
}

/// Uint8Array.prototype.setFromHex ( string )
fn set_from_hex(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, b, off) = validate_u8(vm, &c.this, "setFromHex")?;
    if is_immutable(vm, b) {
        return Err(vm.type_error("Uint8Array is backed by an immutable buffer"));
    }
    let s = require_string(vm, &c.arg(0))?;
    let Some(len) = vm.typed_array_length(o) else {
        return Err(vm.type_error("typed array is detached or out of bounds"));
    };
    let dec = decode_hex(s.units(), len);
    finish_set(vm, o, b, off, dec)
}

/// GetUint8ArrayBytes.
fn u8_bytes(vm: &mut Vm, o: ObjRef, b: ObjRef, off: usize) -> JsResult<Vec<u8>> {
    let Some(len) = vm.typed_array_length(o) else {
        return Err(vm.type_error("typed array is detached or out of bounds"));
    };
    Ok(bytes(vm, b)
        .and_then(|d| d.get(off..off + len))
        .map(<[u8]>::to_vec)
        .unwrap_or_default())
}

/// Uint8Array.prototype.toBase64 ( [ options ] )
fn to_base64(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, b, off) = validate_u8(vm, &c.this, "toBase64")?;
    let opts = options_object(vm, &c.arg(0))?;
    let url = alphabet(vm, opts)?;
    let omit = get_opt(vm, opts, "omitPadding")?.to_boolean();
    let data = u8_bytes(vm, o, b, off)?;
    let table = if url { URL } else { STD };
    let mut out: Vec<u16> = Vec::with_capacity(data.len().div_ceil(3) * 4);
    for ch in data.chunks(3) {
        let w = (u32::from(ch[0]) << 16)
            | (u32::from(ch.get(1).copied().unwrap_or(0)) << 8)
            | u32::from(ch.get(2).copied().unwrap_or(0));
        let idx = [(w >> 18) & 63, (w >> 12) & 63, (w >> 6) & 63, w & 63];
        let n = ch.len() + 1;
        for (i, &x) in idx.iter().enumerate() {
            if i < n {
                out.push(u16::from(table[x as usize]));
            } else if !omit {
                out.push(u16::from(b'='));
            }
        }
    }
    Ok(Value::String(JsStr::from_vec(out)))
}

/// Uint8Array.prototype.toHex ( )
fn to_hex(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, b, off) = validate_u8(vm, &c.this, "toHex")?;
    let data = u8_bytes(vm, o, b, off)?;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out: Vec<u16> = Vec::with_capacity(data.len() * 2);
    for x in data {
        out.push(u16::from(HEX[usize::from(x >> 4)]));
        out.push(u16::from(HEX[usize::from(x & 15)]));
    }
    Ok(Value::String(JsStr::from_vec(out)))
}
