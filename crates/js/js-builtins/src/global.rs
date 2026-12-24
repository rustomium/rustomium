//! Global object value and function properties ([§19](https://tc39.es/ecma262/#sec-global-object)).

use oxide_js_vm::conv::{is_js_whitespace, string_to_number};
use oxide_js_vm::shape::attrs;
use oxide_js_vm::{CallCtx, ErrorType, JsResult, JsStr, Value, Vm};

use crate::util::define_global;

pub(crate) fn init(vm: &mut Vm) {
    let g = vm.current_realm().global;
    vm.define_value(g, "globalThis", Value::Object(g), attrs::WC);
    vm.define_value(g, "NaN", Value::Number(f64::NAN), 0);
    vm.define_value(g, "Infinity", Value::Number(f64::INFINITY), 0);
    vm.define_value(g, "undefined", Value::Undefined, 0);
    let eval = vm.new_native("eval", 1, |vm, c| vm.indirect_eval(&c.arg(0)), false);
    define_global(vm, "eval", Value::Object(eval));
    vm.intrinsics_mut().eval = eval;
    let f = vm.define_method(g, "isNaN", 1, |vm, c| {
        Ok(Value::Bool(vm.to_number(&c.arg(0))?.is_nan()))
    });
    vm.set_native_special(
        f,
        oxide_js_vm::object::NativeSpecial::Pure(oxide_js_vm::object::PureNative::IsNaN),
    );
    let f = vm.define_method(g, "isFinite", 1, |vm, c| {
        Ok(Value::Bool(vm.to_number(&c.arg(0))?.is_finite()))
    });
    vm.set_native_special(
        f,
        oxide_js_vm::object::NativeSpecial::Pure(oxide_js_vm::object::PureNative::IsFinite),
    );
    let pf = vm.define_method(g, "parseFloat", 1, parse_float);
    vm.intrinsics_mut().extra.insert("parseFloat", pf);
    let pi = vm.define_method(g, "parseInt", 2, parse_int);
    vm.intrinsics_mut().extra.insert("parseInt", pi);
    if let Some(n) = vm.intrinsic("Number") {
        vm.define_value(n, "parseFloat", Value::Object(pf), attrs::WC);
        vm.define_value(n, "parseInt", Value::Object(pi), attrs::WC);
    }
    vm.define_method(g, "encodeURI", 1, |vm, c| encode(vm, c, ";/?:@&=+$,#"));
    vm.define_method(g, "encodeURIComponent", 1, |vm, c| encode(vm, c, ""));
    vm.define_method(g, "decodeURI", 1, |vm, c| decode(vm, c, ";/?:@&=+$,#"));
    vm.define_method(g, "decodeURIComponent", 1, |vm, c| decode(vm, c, ""));
    vm.define_method(g, "escape", 1, escape);
    vm.define_method(g, "unescape", 1, unescape);
}

fn parse_float(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = vm.to_string(&c.arg(0))?;
    let u = s.units();
    let start = u
        .iter()
        .position(|&c| !is_js_whitespace(c))
        .unwrap_or(u.len());
    let t: String = u[start..]
        .iter()
        .take_while(|&&c| c < 0x80)
        .map(|&c| c as u8 as char)
        .collect();
    // Longest prefix that is a StrDecimalLiteral.
    let b = t.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    if t[i..].starts_with("Infinity") {
        let neg = b.first() == Some(&b'-');
        return Ok(Value::Number(if neg {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        }));
    }
    let digits_start = i;
    let mut nd = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
        nd += 1;
    }
    if i < b.len() && b[i] == b'.' {
        let save = i;
        i += 1;
        let mut fd = 0;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
            fd += 1;
        }
        nd += fd;
        if nd == 0 {
            i = save;
        }
    }
    if nd == 0 {
        return Ok(Value::Number(f64::NAN));
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let save = i;
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        let es = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == es {
            i = save;
        }
    }
    let _ = digits_start;
    let text = &t[..i];
    let text = text.strip_suffix('.').unwrap_or(text);
    Ok(Value::Number(text.parse::<f64>().unwrap_or(f64::NAN)))
}

fn parse_int(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = vm.to_string(&c.arg(0))?;
    let mut r = vm.to_int32(&c.arg(1))?;
    let u = s.units();
    let mut i = u
        .iter()
        .position(|&c| !is_js_whitespace(c))
        .unwrap_or(u.len());
    let mut sign = 1.0;
    if i < u.len() && (u[i] == u16::from(b'+') || u[i] == u16::from(b'-')) {
        if u[i] == u16::from(b'-') {
            sign = -1.0;
        }
        i += 1;
    }
    let mut strip = true;
    if r != 0 {
        if !(2..=36).contains(&r) {
            return Ok(Value::Number(f64::NAN));
        }
        if r != 16 {
            strip = false;
        }
    } else {
        r = 10;
    }
    if strip && i + 1 < u.len() && u[i] == u16::from(b'0') && (u[i + 1] | 0x20) == u16::from(b'x') {
        i += 2;
        r = 16;
    }
    let start = i;
    while i < u.len()
        && char::from_u32(u32::from(u[i]))
            .and_then(|ch| ch.to_digit(r as u32))
            .is_some()
    {
        i += 1;
    }
    if i == start {
        return Ok(Value::Number(f64::NAN));
    }
    let digits: String = u[start..i].iter().map(|&c| c as u8 as char).collect();
    let v = if r == 10 {
        // Decimal: use exact parsing (precision matters for > 20 digits).
        digits.parse::<f64>().unwrap_or(f64::NAN)
    } else {
        match oxide_js_vm::bigint::BigInt::parse_digits(&digits, r as u32) {
            Some(b) => b.to_f64(),
            None => f64::NAN,
        }
    };
    let _ = string_to_number;
    Ok(Value::Number(sign * v))
}

fn uri_error(vm: &mut Vm) -> oxide_js_vm::Throw {
    vm.throw_error(ErrorType::Uri, "URI malformed")
}

fn encode(vm: &mut Vm, c: &CallCtx<'_>, extra: &str) -> JsResult<Value> {
    let s = vm.to_string(&c.arg(0))?;
    let u = s.units();
    let unreserved = |ch: u16| -> bool {
        ch < 128 && {
            let b = ch as u8;
            b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) || extra.as_bytes().contains(&b)
        }
    };
    let mut out = String::new();
    let mut k = 0;
    while k < u.len() {
        let ch = u[k];
        if unreserved(ch) {
            out.push(ch as u8 as char);
            k += 1;
            continue;
        }
        let cp = if (0xD800..0xDC00).contains(&ch) {
            if k + 1 >= u.len() || !(0xDC00..0xE000).contains(&u[k + 1]) {
                return Err(uri_error(vm));
            }
            let cp = 0x10000 + ((u32::from(ch) - 0xD800) << 10) + (u32::from(u[k + 1]) - 0xDC00);
            k += 1;
            cp
        } else if (0xDC00..0xE000).contains(&ch) {
            return Err(uri_error(vm));
        } else {
            u32::from(ch)
        };
        let mut buf = [0u8; 4];
        let enc = char::from_u32(cp)
            .map(|c| c.encode_utf8(&mut buf).len())
            .unwrap_or(0);
        for b in &buf[..enc] {
            out.push_str(&format!("%{b:02X}"));
        }
        k += 1;
    }
    Ok(Value::str(&out))
}

fn hex(u: u16) -> Option<u8> {
    char::from_u32(u32::from(u))
        .and_then(|c| c.to_digit(16))
        .map(|d| d as u8)
}

fn decode(vm: &mut Vm, c: &CallCtx<'_>, reserved: &str) -> JsResult<Value> {
    let s = vm.to_string(&c.arg(0))?;
    let u = s.units();
    let mut out: Vec<u16> = Vec::new();
    let mut k = 0;
    while k < u.len() {
        if u[k] != u16::from(b'%') {
            out.push(u[k]);
            k += 1;
            continue;
        }
        let start = k;
        let byte =
            |k: usize| -> Option<u8> { Some(hex(*u.get(k + 1)?)? * 16 + hex(*u.get(k + 2)?)?) };
        let Some(b) = byte(k) else {
            return Err(uri_error(vm));
        };
        k += 3;
        if b < 0x80 {
            let ch = b as char;
            if reserved.contains(ch) {
                out.extend_from_slice(&u[start..k]);
            } else {
                out.push(u16::from(b));
            }
            continue;
        }
        let n = if b & 0xE0 == 0xC0 {
            2
        } else if b & 0xF0 == 0xE0 {
            3
        } else if b & 0xF8 == 0xF0 {
            4
        } else {
            return Err(uri_error(vm));
        };
        let mut bytes = vec![b];
        for _ in 1..n {
            if k >= u.len() || u[k] != u16::from(b'%') {
                return Err(uri_error(vm));
            }
            let Some(b2) = byte(k) else {
                return Err(uri_error(vm));
            };
            if b2 & 0xC0 != 0x80 {
                return Err(uri_error(vm));
            }
            bytes.push(b2);
            k += 3;
        }
        let Ok(st) = std::str::from_utf8(&bytes) else {
            return Err(uri_error(vm));
        };
        out.extend(st.encode_utf16());
    }
    Ok(Value::String(JsStr::from_vec(out)))
}

fn escape(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = vm.to_string(&c.arg(0))?;
    let mut out = String::new();
    for &ch in s.units() {
        if ch < 128 && ((ch as u8).is_ascii_alphanumeric() || b"@*_+-./".contains(&(ch as u8))) {
            out.push(ch as u8 as char);
        } else if ch < 256 {
            out.push_str(&format!("%{ch:02X}"));
        } else {
            out.push_str(&format!("%u{ch:04X}"));
        }
    }
    Ok(Value::str(&out))
}

fn unescape(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = vm.to_string(&c.arg(0))?;
    let u = s.units();
    let mut out = Vec::new();
    let mut k = 0;
    while k < u.len() {
        let ch = u[k];
        if ch == u16::from(b'%') {
            if k + 6 <= u.len() && u[k + 1] == u16::from(b'u') {
                let h: Option<Vec<u8>> = u[k + 2..k + 6].iter().map(|&x| hex(x)).collect();
                if let Some(h) = h {
                    out.push(h.iter().fold(0u16, |a, &d| a * 16 + u16::from(d)));
                    k += 6;
                    continue;
                }
            }
            if k + 3 <= u.len()
                && let (Some(a), Some(b)) = (hex(u[k + 1]), hex(u[k + 2]))
            {
                out.push(u16::from(a * 16 + b));
                k += 3;
                continue;
            }
        }
        out.push(ch);
        k += 1;
    }
    Ok(Value::String(JsStr::from_vec(out)))
}
