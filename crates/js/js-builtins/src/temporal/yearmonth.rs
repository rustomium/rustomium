//! Temporal.PlainYearMonth (Temporal proposal §9).

use oxide_js_vm::{CallCtx, JsResult, ObjRef, Value, Vm};
use temporal_rs::PlainYearMonth;
use temporal_rs::fields::YearMonthCalendarFields;
use temporal_rs::options::Unit;
use temporal_rs::partial::PartialYearMonth;

use super::*;

fn ym_fields(cf: CalendarFields) -> YearMonthCalendarFields {
    let mut y = YearMonthCalendarFields::new();
    y.year = cf.year;
    y.month = cf.month;
    y.month_code = cf.month_code;
    y.era = cf.era;
    y.era_year = cf.era_year;
    y
}

/// ToTemporalYearMonth(item, options).
pub(super) fn to_temporal_yearmonth(
    vm: &mut Vm,
    item: &Value,
    options: &Value,
) -> JsResult<PlainYearMonth> {
    if let Value::Object(o) = item {
        let o = *o;
        if let Some(y) = get_yearmonth(vm, item) {
            overflow_from(vm, options)?;
            return Ok(y);
        }
        let cal = calendar_with_iso_default(vm, o)?;
        let f = prepare_fields(
            vm,
            &cal,
            o,
            F_YEAR | F_MONTH | F_MONTH_CODE,
            Required::List(0),
        )?;
        let overflow = overflow_from(vm, options)?;
        let cf = f.calendar_fields(vm)?;
        let p = PartialYearMonth {
            calendar_fields: ym_fields(cf),
            calendar: cal,
        };
        return PlainYearMonth::from_partial(p, Some(overflow)).or_throw(vm);
    }
    let Value::String(s) = item else {
        return Err(vm.type_error("cannot convert value to Temporal.PlainYearMonth"));
    };
    let s = s.to_rust_string();
    let r = PlainYearMonth::from_utf8(s.as_bytes()).or_throw(vm)?;
    overflow_from(vm, options)?;
    Ok(r)
}

fn ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Temporal.PlainYearMonth must be called with new"));
    };
    let y = to_integer_with_truncation(vm, &c.arg(0))?;
    let m = to_integer_with_truncation(vm, &c.arg(1))?;
    let cal = match c.arg(2) {
        Value::Undefined => Calendar::ISO,
        Value::String(s) => canonicalize_calendar(vm, &s.to_rust_string())?,
        _ => return Err(vm.type_error("calendar must be a string")),
    };
    let r = c.arg(3);
    let d = if r.is_undefined() {
        1.0
    } else {
        to_integer_with_truncation(vm, &r)?
    };
    if !(1.0..=12.0).contains(&m) || !(1.0..=31.0).contains(&d) || y.abs() > 1e6 {
        return Err(vm.range_error("invalid ISO date"));
    }
    let ym = PlainYearMonth::try_new(y as i32, m as u8, Some(d as u8), cal).or_throw(vm)?;
    create_yearmonth(vm, &ym, Some(nt))
}

fn ym_to_string(vm: &mut Vm, d: &PlainYearMonth, options: &Value) -> JsResult<Value> {
    let opts = get_options_object(vm, options)?;
    let show = get_show_calendar(vm, opts)?;
    Ok(Value::str(&d.to_ixdtf_string(show)))
}

fn difference(vm: &mut Vm, c: &CallCtx<'_>, since: bool) -> JsResult<Value> {
    let d = this_yearmonth(vm, &c.this)?;
    let other = to_temporal_yearmonth(vm, &c.arg(0), &Value::Undefined)?;
    if d.calendar().identifier() != other.calendar().identifier() {
        return Err(
            vm.range_error("cannot compute difference between dates of different calendars")
        );
    }
    let opts = get_options_object(vm, &c.arg(1))?;
    let s = difference_settings(
        vm,
        opts,
        UnitGroup::Date,
        &[Unit::Week, Unit::Day],
        Unit::Month,
        Unit::Year,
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
    let d = this_yearmonth(vm, &c.this)?;
    let dur = to_temporal_duration(vm, &c.arg(0))?;
    let overflow = overflow_from(vm, &c.arg(1))?;
    let r = if sub {
        d.subtract(&dur, overflow)
    } else {
        d.add(&dur, overflow)
    }
    .or_throw(vm)?;
    create_yearmonth(vm, &r, None)
}

pub(super) fn init(vm: &mut Vm, ns: ObjRef) {
    let (c, p) = make_class(
        vm,
        ns,
        "PlainYearMonth",
        2,
        ctor,
        P_YEARMONTH,
        "Temporal.PlainYearMonth",
    );

    vm.define_method(c, "from", 1, |vm, c| {
        let d = to_temporal_yearmonth(vm, &c.arg(0), &c.arg(1))?;
        create_yearmonth(vm, &d, None)
    });
    vm.define_method(c, "compare", 2, |vm, c| {
        let a = to_temporal_yearmonth(vm, &c.arg(0), &Value::Undefined)?;
        let b = to_temporal_yearmonth(vm, &c.arg(1), &Value::Undefined)?;
        Ok(Value::Number(a.compare_iso(&b) as i8 as f64))
    });

    year_month_getters!(vm, p, this_yearmonth);

    vm.define_method(p, "with", 1, |vm, c| {
        let d = this_yearmonth(vm, &c.this)?;
        let like = c.arg(0);
        if !is_partial_temporal_object(vm, &like)? {
            return Err(vm.type_error("with() argument must be a partial year-month object"));
        }
        let Value::Object(o) = like else {
            return Err(vm.type_error("invalid argument"));
        };
        let cal = d.calendar().clone();
        let f = prepare_fields(
            vm,
            &cal,
            o,
            F_YEAR | F_MONTH | F_MONTH_CODE,
            Required::Partial,
        )?;
        let overflow = overflow_from(vm, &c.arg(1))?;
        let cf = f.calendar_fields(vm)?;
        let r = d.with(ym_fields(cf), Some(overflow)).or_throw(vm)?;
        create_yearmonth(vm, &r, None)
    });
    vm.define_method(p, "add", 1, |vm, c| add_sub(vm, c, false));
    vm.define_method(p, "subtract", 1, |vm, c| add_sub(vm, c, true));
    vm.define_method(p, "until", 1, |vm, c| difference(vm, c, false));
    vm.define_method(p, "since", 1, |vm, c| difference(vm, c, true));
    vm.define_method(p, "equals", 1, |vm, c| {
        let d = this_yearmonth(vm, &c.this)?;
        let o = to_temporal_yearmonth(vm, &c.arg(0), &Value::Undefined)?;
        Ok(Value::Bool(
            d.compare_iso(&o) as i8 == 0 && d.calendar().identifier() == o.calendar().identifier(),
        ))
    });
    vm.define_method(p, "toPlainDate", 1, |vm, c| {
        let d = this_yearmonth(vm, &c.this)?;
        let Value::Object(o) = c.arg(0) else {
            return Err(vm.type_error("toPlainDate argument must be an object"));
        };
        let cal = d.calendar().clone();
        let f = prepare_fields(vm, &cal, o, F_DAY, Required::List(0))?;
        let cf = f.calendar_fields(vm)?;
        let r = d.to_plain_date(Some(cf)).or_throw(vm)?;
        create_date(vm, &r, None)
    });
    vm.define_method(p, "toString", 0, |vm, c| {
        let d = this_yearmonth(vm, &c.this)?;
        ym_to_string(vm, &d, &c.arg(0))
    });
    vm.define_method(p, "toJSON", 0, |vm, c| {
        let d = this_yearmonth(vm, &c.this)?;
        ym_to_string(vm, &d, &Value::Undefined)
    });
    #[cfg(feature = "intl")]
    vm.define_method(p, "toLocaleString", 0, |vm, c| {
        this_yearmonth(vm, &c.this)?;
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
