//! Temporal.PlainTime (Temporal proposal §4).

use oxide_js_vm::{CallCtx, JsResult, ObjRef, Value, Vm};
use temporal_rs::PlainTime;
use temporal_rs::options::Unit;

use super::*;

pub(super) fn time_key(t: &PlainTime) -> (u8, u8, u8, u16, u16, u16) {
    (
        t.hour(),
        t.minute(),
        t.second(),
        t.millisecond(),
        t.microsecond(),
        t.nanosecond(),
    )
}

fn ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Temporal.PlainTime must be called with new"));
    };
    let mut f = [0.0; 6];
    for (i, slot) in f.iter_mut().enumerate() {
        let a = c.arg(i);
        if !a.is_undefined() {
            *slot = to_integer_with_truncation(vm, &a)?;
        }
    }
    let t = iso_time(vm, &f)?;
    create_time(vm, &t, Some(nt))
}

/// IsValidTime + creation from Number fields.
pub(super) fn iso_time(vm: &mut Vm, f: &[f64; 6]) -> JsResult<PlainTime> {
    let maxes = [23.0, 59.0, 59.0, 999.0, 999.0, 999.0];
    for i in 0..6 {
        if !(0.0..=maxes[i]).contains(&f[i]) {
            return Err(vm.range_error("invalid time"));
        }
    }
    PlainTime::try_new(
        f[0] as u8,
        f[1] as u8,
        f[2] as u8,
        f[3] as u16,
        f[4] as u16,
        f[5] as u16,
    )
    .or_throw(vm)
}

fn time_to_string(vm: &mut Vm, t: &PlainTime, options: &Value) -> JsResult<Value> {
    let opts = get_options_object(vm, options)?;
    let o = read_to_string_opts(vm, opts)?;
    let r = o.validate(vm)?;
    let s = t.to_ixdtf_string(r).or_throw(vm)?;
    Ok(Value::str(&s))
}

fn difference(vm: &mut Vm, c: &CallCtx<'_>, since: bool) -> JsResult<Value> {
    let t = this_time(vm, &c.this)?;
    let other = to_temporal_time(vm, &c.arg(0), &Value::Undefined)?;
    let opts = get_options_object(vm, &c.arg(1))?;
    let s = difference_settings(vm, opts, UnitGroup::Time, &[], Unit::Nanosecond, Unit::Hour)?;
    let r = if since {
        t.since(&other, s)
    } else {
        t.until(&other, s)
    }
    .or_throw(vm)?;
    create_duration(vm, &r, None)
}

pub(super) fn init(vm: &mut Vm, ns: ObjRef) {
    let (c, p) = make_class(vm, ns, "PlainTime", 0, ctor, P_TIME, "Temporal.PlainTime");

    vm.define_method(c, "from", 1, |vm, c| {
        let t = to_temporal_time(vm, &c.arg(0), &c.arg(1))?;
        create_time(vm, &t, None)
    });
    vm.define_method(c, "compare", 2, |vm, c| {
        let a = to_temporal_time(vm, &c.arg(0), &Value::Undefined)?;
        let b = to_temporal_time(vm, &c.arg(1), &Value::Undefined)?;
        Ok(Value::Number(time_key(&a).cmp(&time_key(&b)) as i8 as f64))
    });

    time_getters!(vm, p, this_time);

    vm.define_method(p, "add", 1, |vm, c| {
        let t = this_time(vm, &c.this)?;
        let d = to_temporal_duration(vm, &c.arg(0))?;
        let r = t.add(&d).or_throw(vm)?;
        create_time(vm, &r, None)
    });
    vm.define_method(p, "subtract", 1, |vm, c| {
        let t = this_time(vm, &c.this)?;
        let d = to_temporal_duration(vm, &c.arg(0))?;
        let r = t.subtract(&d).or_throw(vm)?;
        create_time(vm, &r, None)
    });
    vm.define_method(p, "with", 1, |vm, c| {
        let t = this_time(vm, &c.this)?;
        let like = c.arg(0);
        if !is_partial_temporal_object(vm, &like)? {
            return Err(vm.type_error("with() argument must be a partial time object"));
        }
        let Value::Object(o) = like else {
            return Err(vm.type_error("invalid argument"));
        };
        let f = to_time_record(vm, o)?;
        let overflow = overflow_from(vm, &c.arg(1))?;
        let pt = f.partial_time(vm, overflow)?;
        let r = t.with(pt, Some(overflow)).or_throw(vm)?;
        create_time(vm, &r, None)
    });
    vm.define_method(p, "until", 1, |vm, c| difference(vm, c, false));
    vm.define_method(p, "since", 1, |vm, c| difference(vm, c, true));
    vm.define_method(p, "round", 1, |vm, c| {
        let t = this_time(vm, &c.this)?;
        let o = round_to_options(vm, &c.arg(0))?;
        let (inc, mode, smallest) = read_round_opts(vm, o)?;
        validate_unit(vm, Some(smallest), UnitGroup::Time, &[])?;
        if let Some(max) = max_increment(smallest) {
            validate_increment(vm, inc, max, false)?;
        }
        let ro = rounding_options(vm, None, Some(smallest), mode, inc)?;
        let r = t.round(ro).or_throw(vm)?;
        create_time(vm, &r, None)
    });
    vm.define_method(p, "equals", 1, |vm, c| {
        let t = this_time(vm, &c.this)?;
        let o = to_temporal_time(vm, &c.arg(0), &Value::Undefined)?;
        Ok(Value::Bool(time_key(&t) == time_key(&o)))
    });
    vm.define_method(p, "toString", 0, |vm, c| {
        let t = this_time(vm, &c.this)?;
        time_to_string(vm, &t, &c.arg(0))
    });
    vm.define_method(p, "toJSON", 0, |vm, c| {
        let t = this_time(vm, &c.this)?;
        time_to_string(vm, &t, &Value::Undefined)
    });
    #[cfg(feature = "intl")]
    vm.define_method(p, "toLocaleString", 0, |vm, c| {
        this_time(vm, &c.this)?;
        use crate::intl::datetimeformat::{Defaults, Required, temporal_to_locale_string};
        temporal_to_locale_string(
            vm,
            &c.this,
            &c.arg(0),
            &c.arg(1),
            Required::Time,
            Defaults::Time,
        )
    });
    #[cfg(not(feature = "intl"))]
    crate::util::define_locale_fallback(vm, p, "toLocaleString", "toString");
    define_value_of(vm, p);
}
