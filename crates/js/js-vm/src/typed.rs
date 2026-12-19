//! TypedArray exotic object element access
//! ([§10.4.5](https://tc39.es/ecma262/#sec-typedarray-exotic-objects)).

use std::rc::Rc;

use crate::bigint::BigInt;
use crate::object::{ObjectKind, TypedKind};
use crate::props::PropertyDescriptor;
use crate::value::{ObjRef, Value};
use crate::vm::{JsResult, Vm};

/// Converts an f64 to IEEE half precision bits (round to nearest, ties to even).
pub fn f64_to_f16_bits(v: f64) -> u16 {
    let sign = if v.is_sign_negative() { 0x8000u16 } else { 0 };
    if v.is_nan() {
        return 0x7e00;
    }
    let a = v.abs();
    if a.is_infinite() {
        return sign | 0x7c00;
    }
    let raw_exp = ((a.to_bits() >> 52) & 0x7ff) as i32;
    if raw_exp == 0 {
        return sign;
    }
    let mut e = (raw_exp - 1023).max(-14);
    // Exact: dividing by a power of two.
    let q = 2f64.powi(e - 10);
    let mut m = (a / q).round_ties_even();
    if e == -14 && m < 1024.0 {
        return sign | m as u16;
    }
    if m >= 2048.0 {
        m /= 2.0;
        e += 1;
    }
    if e > 15 {
        return sign | 0x7c00;
    }
    sign | (((e + 15) as u16) << 10) | ((m as u16) - 1024)
}

/// Converts half precision bits to f64.
pub fn f16_bits_to_f64(h: u16) -> f64 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = (h >> 10) & 0x1f;
    let mant = f64::from(h & 0x3ff);
    if exp == 0 {
        sign * mant * 2f64.powi(-24)
    } else if exp == 31 {
        if mant == 0.0 {
            sign * f64::INFINITY
        } else {
            f64::NAN
        }
    } else {
        sign * (1.0 + mant / 1024.0) * 2f64.powi(i32::from(exp) - 15)
    }
}

impl Vm {
    fn ta_info(&self, o: ObjRef) -> Option<(TypedKind, ObjRef, usize, Option<usize>)> {
        match &self.obj_for_kind(o).kind {
            ObjectKind::TypedArray(t) => Some((t.kind, t.buffer, t.offset, t.length)),
            _ => None,
        }
    }

    /// Byte length of an ArrayBuffer (`None` if detached).
    pub fn buffer_len(&self, b: ObjRef) -> Option<usize> {
        match &self.obj_for_kind(b).kind {
            ObjectKind::ArrayBuffer(d) => d.bytes.get().map(<[u8]>::len),
            _ => None,
        }
    }

    /// Current length of a typed array (`None` if out of bounds / detached).
    pub fn typed_array_length(&self, o: ObjRef) -> Option<usize> {
        let (kind, buf, offset, length) = self.ta_info(o)?;
        let blen = self.buffer_len(buf)?;
        match length {
            Some(l) => (offset + l * kind.size() <= blen).then_some(l),
            None => (offset <= blen).then(|| (blen - offset) / kind.size()),
        }
    }

    /// `o.length` for a typed array `o` when the lookup provably finds the
    /// built-in getter of `%TypedArray.prototype%` (what it returns: 0
    /// when out of bounds or detached): `o` has no own `length`, its
    /// prototype has no own `length` and inherits from this realm's
    /// `%TypedArray.prototype%`, whose `length` is still the built-in
    /// getter ([`crate::guard::TYPED_ARRAY_PROTO`]). `None` otherwise (the
    /// caller does the ordinary lookup).
    pub(crate) fn typed_length_fast(&mut self, o: ObjRef) -> Option<usize> {
        let ob = self.obj_for_kind(o);
        if !matches!(ob.kind, ObjectKind::TypedArray(_)) {
            return None;
        }
        let p = ob.proto?;
        if !self.no_own_length(o) {
            return None;
        }
        let ta = self.guard(crate::guard::TYPED_ARRAY_PROTO).obj()?;
        if self.obj_for_kind(p).proto != Some(ta)
            || !self.no_own_length(p)
            || !self.guard_intact(crate::guard::TYPED_ARRAY_PROTO)
        {
            return None;
        }
        Some(self.typed_array_length(o).unwrap_or(0))
    }

    /// Whether `o` (a slot-table object; `false` for a compact one) has
    /// no own `length`, through
    /// the cache of shapes without one.
    fn no_own_length(&mut self, o: ObjRef) -> bool {
        let Some(h) = self.fat_of(o) else {
            return false;
        };
        let crate::heap::Cell::Object(ob) = self.heap.get(h) else {
            return false;
        };
        let props = &ob.props;
        let shape = props.shape();
        if let Some(s) = shape
            && self.no_length_shapes[s as usize & 7] == s
        {
            return true;
        }
        if props.get(&self.shapes, &self.keys.length).is_some() {
            return false;
        }
        if let Some(s) = shape {
            self.no_length_shapes[s as usize & 7] = s;
        }
        true
    }

    pub(crate) fn typed_array_is_fixed_length(&self, o: ObjRef) -> bool {
        match self.ta_info(o) {
            Some((_, buf, _, length)) => {
                length.is_some()
                    && !matches!(&self.obj_for_kind(buf).kind, ObjectKind::ArrayBuffer(d) if d.max_len.is_some() && !d.shared)
            }
            None => true,
        }
    }

    fn valid_index(&self, o: ObjRef, idx: f64) -> Option<usize> {
        if idx.fract() != 0.0 || (idx == 0.0 && idx.is_sign_negative()) || idx < 0.0 {
            return None;
        }
        let len = self.typed_array_length(o)?;
        ((idx as usize) < len && idx < 9007199254740992.0).then_some(idx as usize)
    }

    /// Reads element `i` (raw).
    pub fn typed_array_read(&self, o: ObjRef, i: usize) -> Option<Value> {
        let (kind, buf, offset, _) = self.ta_info(o)?;
        let ObjectKind::ArrayBuffer(d) = &self.obj_for_kind(buf).kind else {
            return None;
        };
        let bytes = d.bytes.get()?;
        let at = offset + i * kind.size();
        let b = bytes.get(at..at + kind.size())?;
        Some(raw_to_value(kind, b))
    }

    /// Writes element `i` from an already converted numeric value.
    pub fn typed_array_write(&mut self, o: ObjRef, i: usize, v: &Value) {
        let Some((kind, buf, offset, _)) = self.ta_info(o) else {
            return;
        };
        let mut bytes = [0u8; 8];
        encode_value(kind, v, &mut bytes);
        if let ObjectKind::ArrayBuffer(d) = &mut self.obj_mut(buf).kind
            && let Some(data) = d.bytes.get_mut()
        {
            let at = offset + i * kind.size();
            if let Some(dst) = data.get_mut(at..at + kind.size()) {
                dst.copy_from_slice(&bytes[..kind.size()]);
            }
        }
    }

    /// Interpreter fast path: element `i` of typed array `o`, if `o` is a
    /// typed array and `i` is in bounds.
    #[inline]
    pub(crate) fn typed_get_fast(&self, o: &crate::object::JsObject, i: usize) -> Option<Value> {
        let ObjectKind::TypedArray(t) = &o.kind else {
            return None;
        };
        let ObjectKind::ArrayBuffer(d) = &self.try_obj(t.buffer)?.kind else {
            return None;
        };
        let bytes = d.bytes.get()?;
        let size = t.kind.size();
        let len = match t.length {
            Some(l) if t.offset + l * size <= bytes.len() => l,
            Some(_) => return None,
            None => bytes.len().checked_sub(t.offset)? / size,
        };
        if i >= len {
            return None;
        }
        let at = t.offset + i * size;
        Some(raw_to_value(t.kind, bytes.get(at..at + size)?))
    }

    /// Interpreter fast path: stores Number `n` at in-bounds element `i` of
    /// typed array `o` (not BigInt kinds). Returns false when not
    /// applicable.
    #[inline]
    pub(crate) fn typed_set_fast(&mut self, o: ObjRef, i: usize, n: f64) -> bool {
        let (kind, buf, offset, length) = match &self.obj_for_kind(o).kind {
            ObjectKind::TypedArray(t) if !t.kind.is_bigint() => {
                (t.kind, t.buffer, t.offset, t.length)
            }
            _ => return false,
        };
        let size = kind.size();
        let ObjectKind::ArrayBuffer(d) = &mut self.obj_mut(buf).kind else {
            return false;
        };
        let Some(bytes) = d.bytes.get_mut() else {
            return false;
        };
        let len = match length {
            Some(l) if offset + l * size <= bytes.len() => l,
            Some(_) => return false,
            None => match bytes.len().checked_sub(offset) {
                Some(b) => b / size,
                None => return false,
            },
        };
        if i >= len {
            return false;
        }
        let at = offset + i * size;
        let mut raw = [0u8; 8];
        encode_number(kind, n, &mut raw);
        match bytes.get_mut(at..at + size) {
            Some(dst) => {
                dst.copy_from_slice(&raw[..size]);
                true
            }
            None => false,
        }
    }

    /// The element kind of a typed array.
    pub fn typed_array_kind(&self, o: ObjRef) -> Option<TypedKind> {
        self.ta_info(o).map(|t| t.0)
    }

    pub(crate) fn typed_array_get(&self, o: ObjRef, idx: f64) -> Option<Value> {
        let i = self.valid_index(o, idx)?;
        self.typed_array_read(o, i)
    }

    /// Converts a value to the element type (ToNumber / ToBigInt).
    pub fn typed_array_coerce(&mut self, kind: TypedKind, v: &Value) -> JsResult<Value> {
        if kind.is_bigint() {
            Ok(Value::BigInt(self.to_bigint(v)?))
        } else {
            Ok(Value::Number(self.to_number(v)?))
        }
    }

    pub(crate) fn typed_array_set(&mut self, o: ObjRef, idx: f64, v: &Value) -> JsResult<()> {
        let Some(kind) = self.typed_array_kind(o) else {
            return Ok(());
        };
        let nv = self.typed_array_coerce(kind, v)?;
        if let Some(i) = self.valid_index(o, idx) {
            self.typed_array_write(o, i, &nv);
        }
        Ok(())
    }

    pub(crate) fn typed_array_define(
        &mut self,
        o: ObjRef,
        idx: f64,
        desc: PropertyDescriptor,
    ) -> JsResult<bool> {
        if self.valid_index(o, idx).is_none() {
            return Ok(false);
        }
        if desc.configurable == Some(false)
            || desc.enumerable == Some(false)
            || desc.is_accessor()
            || desc.writable == Some(false)
        {
            return Ok(false);
        }
        if let Some(v) = desc.value {
            self.typed_array_set(o, idx, &v)?;
        }
        Ok(true)
    }
}

/// Decodes raw little-endian element bytes.
pub fn raw_to_value(kind: TypedKind, b: &[u8]) -> Value {
    let n = match kind {
        TypedKind::Int8 => f64::from(b[0] as i8),
        TypedKind::Uint8 | TypedKind::Uint8Clamped => f64::from(b[0]),
        TypedKind::Int16 => f64::from(i16::from_le_bytes([b[0], b[1]])),
        TypedKind::Uint16 => f64::from(u16::from_le_bytes([b[0], b[1]])),
        TypedKind::Int32 => f64::from(i32::from_le_bytes([b[0], b[1], b[2], b[3]])),
        TypedKind::Uint32 => f64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]])),
        TypedKind::Float16 => f16_bits_to_f64(u16::from_le_bytes([b[0], b[1]])),
        TypedKind::Float32 => f64::from(f32::from_le_bytes([b[0], b[1], b[2], b[3]])),
        TypedKind::Float64 => f64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
        TypedKind::BigInt64 => {
            let v = i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
            return Value::BigInt(Rc::new(BigInt::from_i64(v)));
        }
        TypedKind::BigUint64 => {
            let v = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
            return Value::BigInt(Rc::new(BigInt::from_u64(v)));
        }
    };
    Value::Number(n)
}

/// Encodes a numeric value (Number or BigInt per kind) to little-endian bytes.
pub fn value_to_raw(kind: TypedKind, v: &Value) -> Vec<u8> {
    let mut b = [0u8; 8];
    encode_value(kind, v, &mut b);
    b[..kind.size()].to_vec()
}

/// Encodes a numeric value into the first `kind.size()` bytes of `dst`.
fn encode_value(kind: TypedKind, v: &Value, dst: &mut [u8; 8]) {
    if kind.is_bigint() {
        let b = match v {
            Value::BigInt(b) => b.to_i64_wrapping(),
            _ => 0,
        };
        *dst = b.to_le_bytes();
        return;
    }
    let n = match v {
        Value::Number(n) => *n,
        _ => 0.0,
    };
    encode_number(kind, n, dst);
}

/// Encodes Number `n` (not BigInt kinds) into the first `kind.size()`
/// bytes of `dst`.
#[inline]
fn encode_number(kind: TypedKind, n: f64, dst: &mut [u8; 8]) {
    match kind {
        TypedKind::Int8 => dst[0] = crate::conv::f64_to_int32(n) as i8 as u8,
        TypedKind::Uint8 => dst[0] = crate::conv::f64_to_uint32(n) as u8,
        TypedKind::Uint8Clamped => {
            let c = if n.is_nan() {
                0.0
            } else {
                let c = n.clamp(0.0, 255.0);
                // Round half to even.
                let f = c.floor();
                let d = c - f;
                if d > 0.5 || (d == 0.5 && f % 2.0 != 0.0) {
                    f + 1.0
                } else {
                    f
                }
            };
            dst[0] = c as u8;
        }
        TypedKind::Int16 => {
            dst[..2].copy_from_slice(&(crate::conv::f64_to_int32(n) as i16).to_le_bytes());
        }
        TypedKind::Uint16 => {
            dst[..2].copy_from_slice(&(crate::conv::f64_to_uint32(n) as u16).to_le_bytes());
        }
        TypedKind::Int32 => dst[..4].copy_from_slice(&crate::conv::f64_to_int32(n).to_le_bytes()),
        TypedKind::Uint32 => {
            dst[..4].copy_from_slice(&crate::conv::f64_to_uint32(n).to_le_bytes());
        }
        TypedKind::Float16 => dst[..2].copy_from_slice(&f64_to_f16_bits(n).to_le_bytes()),
        TypedKind::Float32 => dst[..4].copy_from_slice(&(n as f32).to_le_bytes()),
        TypedKind::Float64 => *dst = n.to_le_bytes(),
        TypedKind::BigInt64 | TypedKind::BigUint64 => *dst = [0; 8],
    }
}
