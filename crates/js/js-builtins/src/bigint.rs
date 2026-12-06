//! BigInt objects ([§21.2](https://tc39.es/ecma262/#sec-bigint-objects)).

use std::rc::Rc;

use oxide_js_vm::bigint::BigInt;
use oxide_js_vm::conv::Hint;
use oxide_js_vm::{CallCtx, JsResult, JsStr, ObjectKind, Value, Vm};

use crate::util::{make_ctor, to_string_tag};

pub(crate) fn init(vm: &mut Vm) {
    let op = vm.intrinsics().object_prototype;
    let proto = vm.new_object_with(Some(op), ObjectKind::Ordinary);
    vm.intrinsics_mut().bigint_prototype = proto;
    let ctor = make_ctor(vm, "BigInt", 1, bigint_ctor, proto);
    vm.define_method(ctor, "asIntN", 2, |vm, c| {
        let bits = vm.to_index(&c.arg(0))? as u64;
        let b = vm.to_bigint(&c.arg(1))?;
        as_n(vm, &b, bits, true)
    });
    vm.define_method(ctor, "asUintN", 2, |vm, c| {
        let bits = vm.to_index(&c.arg(0))? as u64;
        let b = vm.to_bigint(&c.arg(1))?;
        as_n(vm, &b, bits, false)
    });
    #[cfg(feature = "intl")]
    vm.define_method(proto, "toLocaleString", 0, |vm, c| {
        let b = this_bigint(vm, &c.this)?;
        crate::intl::numberformat::to_locale_string(
            vm,
            crate::intl::decimal::from_string(&b.to_string_radix(10)),
            &c.arg(0),
            &c.arg(1),
        )
    });
    #[cfg(not(feature = "intl"))]
    crate::util::define_locale_fallback(vm, proto, "toLocaleString", "toString");
    vm.define_method(proto, "toString", 0, |vm, c| {
        let b = this_bigint(vm, &c.this)?;
        let r = if c.arg(0).is_undefined() {
            10.0
        } else {
            vm.to_integer_or_infinity(&c.arg(0))?
        };
        if !(2.0..=36.0).contains(&r) {
            return Err(vm.range_error("toString() radix must be between 2 and 36"));
        }
        Ok(Value::String(JsStr::from(b.to_string_radix(r as u32))))
    });
    vm.define_method(proto, "valueOf", 0, |vm, c| {
        Ok(Value::BigInt(this_bigint(vm, &c.this)?))
    });
    to_string_tag(vm, proto, "BigInt");
}

/// thisBigIntValue ([§21.2.3.4.1](https://tc39.es/ecma262/#sec-thisbigintvalue)).
fn this_bigint(vm: &mut Vm, v: &Value) -> JsResult<Rc<BigInt>> {
    match v {
        Value::BigInt(b) => Ok(b.clone()),
        Value::Object(o) => match &vm.obj_for_kind(*o).kind {
            ObjectKind::BigInt(b) => Ok(b.clone()),
            _ => Err(vm.type_error("BigInt.prototype method called on incompatible receiver")),
        },
        _ => Err(vm.type_error("BigInt.prototype method called on incompatible receiver")),
    }
}

/// BigInt ( value ) ([§21.2.1.1](https://tc39.es/ecma262/#sec-bigint-constructor-number-value)).
fn bigint_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if c.new_target.is_some() {
        return Err(vm.type_error("BigInt is not a constructor"));
    }
    let prim = vm.to_primitive(&c.arg(0), Hint::Number)?;
    if let Value::Number(n) = prim {
        // NumberToBigInt (§21.2.1.1.1).
        return match BigInt::from_f64(n) {
            Some(b) => Ok(Value::BigInt(Rc::new(b))),
            None => Err(vm.range_error(
                "The number cannot be converted to a BigInt because it is not an integer",
            )),
        };
    }
    Ok(Value::BigInt(vm.to_bigint(&prim)?))
}

/// BigInt.asIntN / BigInt.asUintN (§21.2.2.1, §21.2.2.2).
fn as_n(vm: &mut Vm, b: &Rc<BigInt>, bits: u64, signed: bool) -> JsResult<Value> {
    if bits == 0 {
        return Ok(Value::BigInt(Rc::new(BigInt::zero())));
    }
    // Values that already fit are returned unchanged (avoids allocating
    // `bits` worth of limbs for huge bit counts).
    let fits = if signed {
        let s = b.shr(&BigInt::from_u64(bits - 1)).unwrap_or_default();
        s.is_zero() || s == BigInt::from_i64(-1)
    } else {
        !b.is_negative() && b.shr(&BigInt::from_u64(bits)).unwrap_or_default().is_zero()
    };
    if fits {
        return Ok(Value::BigInt(b.clone()));
    }
    if bits > 1 << 30 {
        return Err(vm.range_error("Maximum BigInt size exceeded"));
    }
    let r = if signed {
        b.as_int_n(bits)
    } else {
        b.as_uint_n(bits)
    };
    Ok(Value::BigInt(Rc::new(r)))
}
