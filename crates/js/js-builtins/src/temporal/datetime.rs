//! Temporal.PlainDateTime (Temporal proposal §5).

use oxide_js_vm::{CallCtx, JsResult, ObjRef, Value, Vm};
use temporal_rs::PlainDateTime;
use temporal_rs::fields::DateTimeFields;
use temporal_rs::options::Unit;

use super::*;

fn ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Temporal.PlainDateTime must be called with new"));
    };
    let y = to_integer_with_truncation(vm, &c.arg(0))?;
    let m = to_integer_with_truncation(vm, &c.arg(1))?;
    let d = to_integer_with_truncation(vm, &c.arg(2))?;
    let mut t = [0.0; 6];
    for (i, slot) in t.iter_mut().enumerate() {
        let a = c.arg(3 + i);
        if !a.is_undefined() {
            *slot = to_integer_with_truncation(vm, &a)?;
        }
    }
    let cal = match c.arg(9) {
        Value::Undefined => Calendar::ISO,
        Value::String(s) => canonicalize_calendar(vm, &s.to_rust_string())?,
        _ => return Err(vm.type_error("calendar must be a string")),
    };
    if !(1.0..=12.0).contains(&m) || !(1.0..=31.0).contains(&d) || y.abs() > 1e6 {
        return Err(vm.range_error("invalid ISO date"));
    }
    let time = super::time::iso_time(vm, &t)?;
    let r = PlainDateTime::try_new(
        y as i32,
        m as u8,
        d as u8,
        time.hour(),
        time.minute(),
        time.second(),
        time.millisecond(),
        time.microsecond(),
        time.nanosecond(),
        cal,
    )
    .or_throw(vm)?;
    create_datetime(vm, &r, Some(nt))
}

fn dt_to_string(vm: &mut Vm, d: &PlainDateTime, options: &Value) -> JsResult<Value> {
    let opts = get_options_object(vm, options)?;
    let show = get_show_calendar(vm, opts)?;
    let o = read_to_string_opts(vm, opts)?;
    let r = o.validate(vm)?;
    let s = d.to_ixdtf_string(r, show).or_throw(vm)?;
    Ok(Value::str(&s))
}

fn difference(vm: &mut Vm, c: &CallCtx<'_>, since: bool) -> JsResult<Value> {
    let d = this_datetime(vm, &c.this)?;
    let other = to_temporal_datetime(vm, &c.arg(0), &Value::Undefined)?;
    if d.calendar().identifier() != other.calendar().identifier() {
        return Err(
            vm.range_error("cannot compute difference between dates of different calendars")
        );
    }
    let opts = get_options_object(vm, &c.arg(1))?;
    let s = difference_settings(
        vm,
        opts,
        UnitGroup::DateTime,
        &[],
        Unit::Nanosecond,
        Unit::Day,
    )?;
    let r = if since {
        d.since(&other, s)
    } else {
        d.until(&other, s)
    }
    .or_throw(vm)?;
    create_duration(vm, &r, None)
}

fn add_sub(vm: &mut Vm, c: &CallCtx<'_>, sub: bool) -> JsResult<Value> {
    let d = this_datetime(vm, &c.this)?;
    let dur = to_temporal_duration(vm, &c.arg(0))?;
    let overflow = overflow_from(vm, &c.arg(1))?;
    let r = if sub {
        d.subtract(&dur, Some(overflow))
    } else {
        d.add(&dur, Some(overflow))
    }
    .or_throw(vm)?;
    create_datetime(vm, &r, None)
}

pub(super) fn init(vm: &mut Vm, ns: ObjRef) {
    let (c, p) = make_class(
        vm,
        ns,
        "PlainDateTime",
        3,
        ctor,
        P_DATETIME,
        "Temporal.PlainDateTime",
    );

    vm.define_method(c, "from", 1, |vm, c| {
        let d = to_temporal_datetime(vm, &c.arg(0), &c.arg(1))?;
        create_datetime(vm, &d, None)
    });
    vm.define_method(c, "compare", 2, |vm, c| {
        let a = to_temporal_datetime(vm, &c.arg(0), &Value::Undefined)?;
        let b = to_temporal_datetime(vm, &c.arg(1), &Value::Undefined)?;
        Ok(Value::Number(a.compare_iso(&b) as i8 as f64))
    });

    date_getters!(vm, p, this_datetime);
    time_getters!(vm, p, this_datetime);

    vm.define_method(p, "with", 1, |vm, c| {
        let d = this_datetime(vm, &c.this)?;
        let like = c.arg(0);
        if !is_partial_temporal_object(vm, &like)? {
            return Err(vm.type_error("with() argument must be a partial date-time object"));
        }
        let Value::Object(o) = like else {
            return Err(vm.type_error("invalid argument"));
        };
        let cal = d.calendar().clone();
        let f = prepare_fields(vm, &cal, o, F_DATE | F_TIME, Required::Partial)?;
        let overflow = overflow_from(vm, &c.arg(1))?;
        let cf = f.calendar_fields(vm)?;
        let pt = f.partial_time(vm, overflow)?;
        let fields = DateTimeFields::new()
            .with_partial_date(cf)
            .with_partial_time(pt);
        let r = d.with(fields, Some(overflow)).or_throw(vm)?;
        create_datetime(vm, &r, None)
    });
    vm.define_method(p, "withPlainTime", 0, |vm, c| {
        let d = this_datetime(vm, &c.this)?;
        let t = to_time_or_midnight(vm, &c.arg(0))?;
        let r = d.with_time(t).or_throw(vm)?;
        create_datetime(vm, &r, None)
    });
    vm.define_method(p, "withCalendar", 1, |vm, c| {
        let d = this_datetime(vm, &c.this)?;
        let cal = to_calendar_identifier(vm, &c.arg(0))?;
        create_datetime(vm, &d.with_calendar(cal), None)
    });
    vm.define_method(p, "add", 1, |vm, c| add_sub(vm, c, false));
    vm.define_method(p, "subtract", 1, |vm, c| add_sub(vm, c, true));
    vm.define_method(p, "until", 1, |vm, c| difference(vm, c, false));
    vm.define_method(p, "since", 1, |vm, c| difference(vm, c, true));
    vm.define_method(p, "round", 1, |vm, c| {
        let d = this_datetime(vm, &c.this)?;
        let o = round_to_options(vm, &c.arg(0))?;
        let (inc, mode, smallest) = read_round_opts(vm, o)?;
        validate_unit(vm, Some(smallest), UnitGroup::Time, &[Unit::Day])?;
        if smallest == Unit::Day {
            validate_increment(vm, inc, 1, true)?;
        } else if let Some(max) = max_increment(smallest) {
            validate_increment(vm, inc, max, false)?;
        }
        let ro = rounding_options(vm, None, Some(smallest), mode, inc)?;
        let r = d.round(ro).or_throw(vm)?;
        create_datetime(vm, &r, None)
    });
    vm.define_method(p, "equals", 1, |vm, c| {
        let d = this_datetime(vm, &c.this)?;
        let o = to_temporal_datetime(vm, &c.arg(0), &Value::Undefined)?;
        Ok(Value::Bool(
            d.compare_iso(&o) as i8 == 0 && d.calendar().identifier() == o.calendar().identifier(),
        ))
    });
    vm.define_method(p, "toZonedDateTime", 1, |vm, c| {
        let d = this_datetime(vm, &c.this)?;
        let tz = to_time_zone_identifier(vm, &c.arg(0))?;
        let opts = get_options_object(vm, &c.arg(1))?;
        let dis = get_disambiguation(vm, opts)?;
        let r = d.to_zoned_date_time(tz, dis).or_throw(vm)?;
        create_zoned(vm, &r, None)
    });
    vm.define_method(p, "toPlainDate", 0, |vm, c| {
        let d = this_datetime(vm, &c.this)?;
        create_date(vm, &d.to_plain_date(), None)
    });
    vm.define_method(p, "toPlainTime", 0, |vm, c| {
        let d = this_datetime(vm, &c.this)?;
        create_time(vm, &d.to_plain_time(), None)
    });
    vm.define_method(p, "toString", 0, |vm, c| {
        let d = this_datetime(vm, &c.this)?;
        dt_to_string(vm, &d, &c.arg(0))
    });
    vm.define_method(p, "toJSON", 0, |vm, c| {
        let d = this_datetime(vm, &c.this)?;
        dt_to_string(vm, &d, &Value::Undefined)
    });
    #[cfg(feature = "intl")]
    vm.define_method(p, "toLocaleString", 0, |vm, c| {
        this_datetime(vm, &c.this)?;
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
}
