//! Temporal.Instant (Temporal proposal §8) and
//! `Date.prototype.toTemporalInstant`.

use oxide_js_vm::{CallCtx, JsResult, ObjRef, ObjectKind, Value, Vm};
use temporal_rs::Instant;
use temporal_rs::options::Unit;

use super::*;

const NS_MAX: i128 = 8_640_000_000_000_000_000_000;

fn ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Temporal.Instant must be called with new"));
    };
    let b = vm.to_bigint(&c.arg(0))?;
    let i = instant_from_bigint(vm, &b)?;
    create_instant(vm, &i, Some(nt))
}

fn instant_from_bigint(vm: &mut Vm, b: &BigInt) -> JsResult<Instant> {
    match bigint_to_i128(b) {
        Some(ns) if (-NS_MAX..=NS_MAX).contains(&ns) => Instant::try_new(ns).or_throw(vm),
        _ => Err(vm.range_error("epoch nanoseconds out of range")),
    }
}

/// Instant from epoch milliseconds (NumberToBigInt + range check).
pub(super) fn instant_from_ms(vm: &mut Vm, ms: f64) -> JsResult<Instant> {
    if !ms.is_finite() || ms.trunc() != ms {
        return Err(vm.range_error("epoch milliseconds must be an integer"));
    }
    if ms.abs() > 8.64e15 {
        return Err(vm.range_error("epoch milliseconds out of range"));
    }
    Instant::from_epoch_milliseconds(ms as i64).or_throw(vm)
}

fn instant_to_string(vm: &mut Vm, i: &Instant, options: &Value) -> JsResult<Value> {
    let opts = get_options_object(vm, options)?;
    let o = read_to_string_opts(vm, opts)?;
    let tz = match opts {
        Some(op) => vm.get_prop(op, "timeZone")?,
        None => Value::Undefined,
    };
    let r = o.validate(vm)?;
    let tz = if tz.is_undefined() {
        None
    } else {
        Some(to_time_zone_identifier(vm, &tz)?)
    };
    let s = i.to_ixdtf_string(tz, r).or_throw(vm)?;
    Ok(Value::str(&s))
}

fn difference(vm: &mut Vm, c: &CallCtx<'_>, since: bool) -> JsResult<Value> {
    let i = this_instant(vm, &c.this)?;
    let other = to_temporal_instant(vm, &c.arg(0))?;
    let opts = get_options_object(vm, &c.arg(1))?;
    let s = difference_settings(
        vm,
        opts,
        UnitGroup::Time,
        &[],
        Unit::Nanosecond,
        Unit::Second,
    )?;
    let r = if since {
        i.since(&other, s)
    } else {
        i.until(&other, s)
    }
    .or_throw(vm)?;
    create_duration(vm, &r, None)
}

/// Nanoseconds in one `unit` (time units only).
pub(super) fn unit_ns(u: Unit) -> u64 {
    match u {
        Unit::Day => 86_400_000_000_000,
        Unit::Hour => 3_600_000_000_000,
        Unit::Minute => 60_000_000_000,
        Unit::Second => 1_000_000_000,
        Unit::Millisecond => 1_000_000,
        Unit::Microsecond => 1_000,
        _ => 1,
    }
}

pub(super) fn init(vm: &mut Vm, ns: ObjRef) {
    let (c, p) = make_class(vm, ns, "Instant", 1, ctor, P_INSTANT, "Temporal.Instant");

    vm.define_method(c, "from", 1, |vm, c| {
        let i = to_temporal_instant(vm, &c.arg(0))?;
        create_instant(vm, &i, None)
    });
    vm.define_method(c, "fromEpochMilliseconds", 1, |vm, c| {
        let ms = vm.to_number(&c.arg(0))?;
        let i = instant_from_ms(vm, ms)?;
        create_instant(vm, &i, None)
    });
    vm.define_method(c, "fromEpochNanoseconds", 1, |vm, c| {
        let b = vm.to_bigint(&c.arg(0))?;
        let i = instant_from_bigint(vm, &b)?;
        create_instant(vm, &i, None)
    });
    vm.define_method(c, "compare", 2, |vm, c| {
        let a = to_temporal_instant(vm, &c.arg(0))?;
        let b = to_temporal_instant(vm, &c.arg(1))?;
        Ok(Value::Number(a.as_i128().cmp(&b.as_i128()) as i8 as f64))
    });

    vm.define_getter(
        p,
        "epochMilliseconds",
        |vm, c| {
            let i = this_instant(vm, &c.this)?;
            Ok(Value::Number(i.as_i128().div_euclid(1_000_000) as f64))
        },
        None,
    );
    vm.define_getter(
        p,
        "epochNanoseconds",
        |vm, c| {
            let i = this_instant(vm, &c.this)?;
            Ok(i128_to_bigint(i.as_i128()))
        },
        None,
    );
    vm.define_method(p, "add", 1, |vm, c| {
        let i = this_instant(vm, &c.this)?;
        let d = to_temporal_duration(vm, &c.arg(0))?;
        let r = i.add(&d).or_throw(vm)?;
        create_instant(vm, &r, None)
    });
    vm.define_method(p, "subtract", 1, |vm, c| {
        let i = this_instant(vm, &c.this)?;
        let d = to_temporal_duration(vm, &c.arg(0))?;
        let r = i.subtract(&d).or_throw(vm)?;
        create_instant(vm, &r, None)
    });
    vm.define_method(p, "until", 1, |vm, c| difference(vm, c, false));
    vm.define_method(p, "since", 1, |vm, c| difference(vm, c, true));
    vm.define_method(p, "round", 1, |vm, c| {
        let i = this_instant(vm, &c.this)?;
        let o = round_to_options(vm, &c.arg(0))?;
        let (inc, mode, smallest) = read_round_opts(vm, o)?;
        validate_unit(vm, Some(smallest), UnitGroup::Time, &[])?;
        let max = 86_400_000_000_000 / unit_ns(smallest);
        if u64::from(inc) > max || !max.is_multiple_of(u64::from(inc)) {
            return Err(vm.range_error("invalid roundingIncrement for this unit"));
        }
        let ro = rounding_options(vm, None, Some(smallest), mode, inc)?;
        let r = i.round(ro).or_throw(vm)?;
        create_instant(vm, &r, None)
    });
    vm.define_method(p, "equals", 1, |vm, c| {
        let i = this_instant(vm, &c.this)?;
        let o = to_temporal_instant(vm, &c.arg(0))?;
        Ok(Value::Bool(i.as_i128() == o.as_i128()))
    });
    vm.define_method(p, "toString", 0, |vm, c| {
        let i = this_instant(vm, &c.this)?;
        instant_to_string(vm, &i, &c.arg(0))
    });
    vm.define_method(p, "toJSON", 0, |vm, c| {
        let i = this_instant(vm, &c.this)?;
        instant_to_string(vm, &i, &Value::Undefined)
    });
    #[cfg(feature = "intl")]
    vm.define_method(p, "toLocaleString", 0, |vm, c| {
        this_instant(vm, &c.this)?;
        use crate::intl::datetimeformat::{Defaults, Required, temporal_to_locale_string};
        temporal_to_locale_string(
            vm,
            &c.this,
            &c.arg(0),
            &c.arg(1),
            Required::Any,
            Defaults::All,
        )
    });
    #[cfg(not(feature = "intl"))]
    crate::util::define_locale_fallback(vm, p, "toLocaleString", "toString");
    define_value_of(vm, p);
    vm.define_method(p, "toZonedDateTimeISO", 1, |vm, c| {
        let i = this_instant(vm, &c.this)?;
        let tz = to_time_zone_identifier(vm, &c.arg(0))?;
        let r = i.to_zoned_date_time_iso(tz).or_throw(vm)?;
        create_zoned(vm, &r, None)
    });

    // Date.prototype.toTemporalInstant (Temporal proposal §14.1).
    let dp = vm.intrinsics().date_prototype;
    vm.define_method(dp, "toTemporalInstant", 0, |vm, c| {
        let t = match &c.this {
            Value::Object(o) => match vm.obj_for_kind(*o).kind {
                ObjectKind::Date(t) => Some(t),
                _ => None,
            },
            _ => None,
        };
        let Some(t) = t else {
            return Err(vm.type_error("this is not a Date object"));
        };
        let i = instant_from_ms(vm, t)?;
        create_instant(vm, &i, None)
    });
}
