//! Temporal.PlainDate (Temporal proposal §3).

use oxide_js_vm::{CallCtx, JsResult, ObjRef, Value, Vm};
use temporal_rs::PlainDate;
use temporal_rs::options::Unit;

use super::*;

fn ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Temporal.PlainDate must be called with new"));
    };
    let y = to_integer_with_truncation(vm, &c.arg(0))?;
    let m = to_integer_with_truncation(vm, &c.arg(1))?;
    let d = to_integer_with_truncation(vm, &c.arg(2))?;
    let cal = match c.arg(3) {
        Value::Undefined => Calendar::ISO,
        Value::String(s) => canonicalize_calendar(vm, &s.to_rust_string())?,
        _ => return Err(vm.type_error("calendar must be a string")),
    };
    let r = iso_date(vm, y, m, d, cal)?;
    create_date(vm, &r, Some(nt))
}

/// IsValidISODate + CreateTemporalDate from Number fields.
pub(super) fn iso_date(vm: &mut Vm, y: f64, m: f64, d: f64, cal: Calendar) -> JsResult<PlainDate> {
    if !(1.0..=12.0).contains(&m) || !(1.0..=31.0).contains(&d) || y.abs() > 1e6 {
        return Err(vm.range_error("invalid ISO date"));
    }
    PlainDate::try_new(y as i32, m as u8, d as u8, cal).or_throw(vm)
}

fn compare_dates(a: &PlainDate, b: &PlainDate) -> f64 {
    a.compare_iso(b) as i8 as f64
}

fn date_to_string(vm: &mut Vm, d: &PlainDate, options: &Value) -> JsResult<Value> {
    let opts = get_options_object(vm, options)?;
    let show = get_show_calendar(vm, opts)?;
    Ok(Value::str(&d.to_ixdtf_string(show)))
}

fn difference(vm: &mut Vm, c: &CallCtx<'_>, since: bool) -> JsResult<Value> {
    let d = this_date(vm, &c.this)?;
    let other = to_temporal_date(vm, &c.arg(0), &Value::Undefined)?;
    if d.calendar().identifier() != other.calendar().identifier() {
        return Err(
            vm.range_error("cannot compute difference between dates of different calendars")
        );
    }
    let opts = get_options_object(vm, &c.arg(1))?;
    let s = difference_settings(vm, opts, UnitGroup::Date, &[], Unit::Day, Unit::Day)?;
    let r = if since {
        d.since(&other, s)
    } else {
        d.until(&other, s)
    }
    .or_throw(vm)?;
    create_duration(vm, &r, None)
}

fn add_sub(vm: &mut Vm, c: &CallCtx<'_>, sub: bool) -> JsResult<Value> {
    let d = this_date(vm, &c.this)?;
    let dur = to_temporal_duration(vm, &c.arg(0))?;
    let overflow = overflow_from(vm, &c.arg(1))?;
    let r = if sub {
        d.subtract(&dur, Some(overflow))
    } else {
        d.add(&dur, Some(overflow))
    }
    .or_throw(vm)?;
    create_date(vm, &r, None)
}

pub(super) fn init(vm: &mut Vm, ns: ObjRef) {
    let (c, p) = make_class(vm, ns, "PlainDate", 3, ctor, P_DATE, "Temporal.PlainDate");

    vm.define_method(c, "from", 1, |vm, c| {
        let d = to_temporal_date(vm, &c.arg(0), &c.arg(1))?;
        create_date(vm, &d, None)
    });
    vm.define_method(c, "compare", 2, |vm, c| {
        let a = to_temporal_date(vm, &c.arg(0), &Value::Undefined)?;
        let b = to_temporal_date(vm, &c.arg(1), &Value::Undefined)?;
        Ok(Value::Number(compare_dates(&a, &b)))
    });

    date_getters!(vm, p, this_date);

    vm.define_method(p, "toPlainYearMonth", 0, |vm, c| {
        let d = this_date(vm, &c.this)?;
        let r = d.to_plain_year_month().or_throw(vm)?;
        create_yearmonth(vm, &r, None)
    });
    vm.define_method(p, "toPlainMonthDay", 0, |vm, c| {
        let d = this_date(vm, &c.this)?;
        let r = d.to_plain_month_day().or_throw(vm)?;
        create_monthday(vm, &r, None)
    });
    vm.define_method(p, "add", 1, |vm, c| add_sub(vm, c, false));
    vm.define_method(p, "subtract", 1, |vm, c| add_sub(vm, c, true));
    vm.define_method(p, "with", 1, |vm, c| {
        let d = this_date(vm, &c.this)?;
        let like = c.arg(0);
        if !is_partial_temporal_object(vm, &like)? {
            return Err(vm.type_error("with() argument must be a partial date object"));
        }
        let Value::Object(o) = like else {
            return Err(vm.type_error("invalid argument"));
        };
        let cal = d.calendar().clone();
        let f = prepare_fields(vm, &cal, o, F_DATE, Required::Partial)?;
        let overflow = overflow_from(vm, &c.arg(1))?;
        let cf = f.calendar_fields(vm)?;
        let r = d.with(cf, Some(overflow)).or_throw(vm)?;
        create_date(vm, &r, None)
    });
    vm.define_method(p, "withCalendar", 1, |vm, c| {
        let d = this_date(vm, &c.this)?;
        let cal = to_calendar_identifier(vm, &c.arg(0))?;
        create_date(vm, &d.with_calendar(cal), None)
    });
    vm.define_method(p, "until", 1, |vm, c| difference(vm, c, false));
    vm.define_method(p, "since", 1, |vm, c| difference(vm, c, true));
    vm.define_method(p, "equals", 1, |vm, c| {
        let d = this_date(vm, &c.this)?;
        let o = to_temporal_date(vm, &c.arg(0), &Value::Undefined)?;
        Ok(Value::Bool(
            compare_dates(&d, &o) == 0.0 && d.calendar().identifier() == o.calendar().identifier(),
        ))
    });
    vm.define_method(p, "toPlainDateTime", 0, |vm, c| {
        let d = this_date(vm, &c.this)?;
        let t = to_time_or_midnight(vm, &c.arg(0))?;
        let r = d.to_plain_date_time(t).or_throw(vm)?;
        create_datetime(vm, &r, None)
    });
    vm.define_method(p, "toZonedDateTime", 1, |vm, c| {
        let d = this_date(vm, &c.this)?;
        let item = c.arg(0);
        let (tz, time) = if let Value::Object(o) = &item {
            let tzl = vm.get_prop(*o, "timeZone")?;
            if tzl.is_undefined() {
                (to_time_zone_identifier(vm, &item)?, Value::Undefined)
            } else {
                let tz = to_time_zone_identifier(vm, &tzl)?;
                let t = vm.get_prop(*o, "plainTime")?;
                (tz, t)
            }
        } else {
            (to_time_zone_identifier(vm, &item)?, Value::Undefined)
        };
        let t = to_time_or_midnight(vm, &time)?;
        let r = d.to_zoned_date_time(tz, t).or_throw(vm)?;
        create_zoned(vm, &r, None)
    });
    vm.define_method(p, "toString", 0, |vm, c| {
        let d = this_date(vm, &c.this)?;
        date_to_string(vm, &d, &c.arg(0))
    });
    vm.define_method(p, "toJSON", 0, |vm, c| {
        let d = this_date(vm, &c.this)?;
        date_to_string(vm, &d, &Value::Undefined)
    });
    #[cfg(feature = "intl")]
    vm.define_method(p, "toLocaleString", 0, |vm, c| {
        this_date(vm, &c.this)?;
        use crate::intl::datetimeformat::{Defaults, Required, temporal_to_locale_string};
        temporal_to_locale_string(
            vm,
            &c.this,
            &c.arg(0),
            &c.arg(1),
            Required::Date,
            Defaults::Date,
        )
    });
    #[cfg(not(feature = "intl"))]
    crate::util::define_locale_fallback(vm, p, "toLocaleString", "toString");
    define_value_of(vm, p);
}
