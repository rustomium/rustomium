//! The natives behind `TextDecoder` and `TextEncoder` (the classes are in
//! `prelude.js`, which also keeps what a `{ stream: true }` call leaves
//! undecoded): pages decode every `fetch()` body and WebAssembly string
//! with them.

use oxide_js::vm::object::ObjectKind;
use oxide_js::vm::value::JsStr;
use oxide_js::vm::{CallCtx, JsResult, Value, Vm};

/// Flags of `N.decodeText`.
const FATAL: u32 = 1;
const STRIP_BOM: u32 = 2;

fn number(v: &Value) -> usize {
    match v {
        Value::Number(n) => *n as usize,
        _ => 0,
    }
}

const REPLACEMENT: u16 = 0xfffd;

/// UTF-8 `bytes` as UTF-16; `None` when `fatal` and not valid.
fn decode_utf8(mut bytes: &[u8], fatal: bool) -> Option<Vec<u16>> {
    let mut out = Vec::with_capacity(bytes.len());
    loop {
        let (valid, bad) = match std::str::from_utf8(bytes) {
            Ok(s) => (s, None),
            Err(e) => {
                if fatal {
                    return None;
                }
                let end = e.valid_up_to();
                let valid = std::str::from_utf8(&bytes[..end]).unwrap_or_default();
                (
                    valid,
                    Some(end + e.error_len().unwrap_or(bytes.len() - end)),
                )
            }
        };
        if valid.is_ascii() {
            out.extend(valid.bytes().map(u16::from));
        } else {
            out.extend(valid.encode_utf16());
        }
        let Some(next) = bad else { return Some(out) };
        out.push(REPLACEMENT);
        bytes = &bytes[next..];
    }
}

/// UTF-16 `bytes` in either byte order; `None` when `fatal` and not valid.
fn decode_utf16(bytes: &[u8], little: bool, fatal: bool) -> Option<Vec<u16>> {
    let (pairs, rest) = bytes.as_chunks::<2>();
    let odd = !rest.is_empty();
    let units = pairs.iter().map(|&p| {
        if little {
            u16::from_le_bytes(p)
        } else {
            u16::from_be_bytes(p)
        }
    });
    let mut out = Vec::with_capacity(bytes.len() / 2 + 1);
    let mut valid = !odd;
    for c in char::decode_utf16(units) {
        match c {
            Ok(c) => out.extend_from_slice(c.encode_utf16(&mut [0; 2])),
            Err(_) => {
                valid = false;
                out.push(REPLACEMENT);
            }
        }
    }
    if odd {
        out.push(REPLACEMENT);
    }
    (valid || !fatal).then_some(out)
}

/// `N.decodeText(buffer, offset, length, encoding, flags)`: the text of
/// those bytes of an `ArrayBuffer`, or `null` when they are not valid and
/// the flags say `FATAL`.
fn n_decode_text(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let (offset, len) = (number(&c.arg(1)), number(&c.arg(2)));
    let encoding = number(&c.arg(3));
    let flags = number(&c.arg(4)) as u32;
    let (bytes, shared) = match &c.arg(0) {
        Value::Object(o) => match &vm.obj_for_kind(*o).kind {
            ObjectKind::ArrayBuffer(b) => (b.bytes.get(), b.shared),
            _ => (None, false),
        },
        _ => (None, false),
    };
    // (A detached buffer has no bytes.)
    let bytes = bytes
        .and_then(|b| b.get(offset..offset.checked_add(len)?))
        .unwrap_or_default();
    // Another thread may write shared memory meanwhile: a copy is what was
    // checked.
    let copy = shared.then(|| bytes.to_vec());
    let bytes = copy.as_deref().unwrap_or(bytes);
    let mark: &[u8] = match encoding {
        0 => b"\xef\xbb\xbf",
        1 => b"\xff\xfe",
        _ => b"\xfe\xff",
    };
    let bytes = match bytes.strip_prefix(mark) {
        Some(rest) if flags & STRIP_BOM != 0 => rest,
        _ => bytes,
    };
    let fatal = flags & FATAL != 0;
    let text = match encoding {
        0 => decode_utf8(bytes, fatal),
        e => decode_utf16(bytes, e == 1, fatal),
    };
    Ok(text.map_or(Value::Null, |t| Value::String(JsStr::from_vec(t))))
}

/// `N.encodeText(text)`: its UTF-8 bytes in a new `ArrayBuffer` (unpaired
/// surrogates become U+FFFD).
fn n_encode_text(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let bytes = vm.to_string(&c.arg(0))?.to_rust_string().into_bytes();
    Ok(crate::new_array_buffer(vm, bytes))
}

pub(crate) const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("decodeText", 5, n_decode_text),
    ("encodeText", 1, n_encode_text),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn utf8(b: &[u8]) -> String {
        String::from_utf16(&decode_utf8(b, false).expect("not fatal")).expect("no surrogates")
    }

    #[test]
    fn invalid_utf8_is_replaced_by_maximal_subparts() {
        for b in [
            &b"plain"[..],
            "h\u{e9}\u{20ac}\u{1f600}".as_bytes(),
            b"a\xff\xc0\x80b\xe2\x82c\xf0\x9f\x98",
            b"\xed\xa0\x80\xf4\x90\x80\x80\xc3",
        ] {
            assert_eq!(utf8(b), String::from_utf8_lossy(b));
            assert_eq!(
                decode_utf8(b, true).is_some(),
                std::str::from_utf8(b).is_ok()
            );
        }
    }

    #[test]
    fn utf16_in_both_orders() {
        let b = [0x3d, 0xd8, 0x00, 0xde, 0x00, 0xdc, 0x41];
        assert_eq!(
            decode_utf16(&b, true, false),
            Some(vec![0xd83d, 0xde00, 0xfffd, 0xfffd])
        );
        assert_eq!(decode_utf16(&b, true, true), None);
        assert_eq!(decode_utf16(&[0, 0x68], false, true), Some(vec![0x68]));
    }
}
