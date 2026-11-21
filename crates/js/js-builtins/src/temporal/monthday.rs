//! Temporal.PlainMonthDay (Temporal proposal §10).

use oxide_js_vm::{CallCtx, JsResult, ObjRef, Value, Vm};
use temporal_rs::PlainMonthDay;
use temporal_rs::options::Overflow;
use temporal_rs::partial::PartialDate;

use super::*;

/// ToTemporalMonthDay(item, options).
pub(super) fn to_temporal_monthday(
    vm: &mut Vm,
    item: &Value,
    options: &Value,
) -> JsResult<PlainMonthDay> {
    if let Value::Object(o) = item {
        let o = *o;
        if let Some(y) = get_monthday(vm, item) {
            overflow_from(vm, options)?;
            return Ok(y);
        }
        let cal = calendar_with_iso_default(vm, o)?;
        let f = prepare_fields(vm, &cal, o, F_DATE, Required::List(0))?;
        let overflow = overflow_from(vm, options)?;
        let cf = f.calendar_fields(vm)?;
        let p = PartialDate::new().with_calendar(cal);
        let p = PartialDate {
            calendar_fields: cf,
            ..p
        };
        return PlainMonthDay::from_partial(p, Some(overflow)).or_throw(vm);
    }
    let Value::String(s) = item else {
        return Err(vm.type_error("cannot convert value to Temporal.PlainMonthDay"));
    };
    let s = s.to_rust_string();
    let r = PlainMonthDay::from_utf8(s.as_bytes()).or_throw(vm)?;
    overflow_from(vm, options)?;
    Ok(r)
}

fn ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Temporal.PlainMonthDay must be called with new"));
    };
    let m = to_integer_with_truncation(vm, &c.arg(0))?;
    let d = to_integer_with_truncation(vm, &c.arg(1))?;
    let cal = match c.arg(2) {
        Value::Undefined => Calendar::ISO,
        Value::String(s) => canonicalize_calendar(vm, &s.to_rust_string())?,
        _ => return Err(vm.type_error("calendar must be a string")),
    };
    let r = c.arg(3);
    let y = if r.is_undefined() {
        1972.0
    } else {
        to_integer_with_truncation(vm, &r)?
    };
    if !(1.0..=12.0).contains(&m) || !(1.0..=31.0).contains(&d) || y.abs() > 1e6 {
        return Err(vm.range_error("invalid ISO date"));
    }
    // CreateTemporalMonthDay requires ISODateWithinLimits.
    PlainDate::try_new(y as i32, m as u8, d as u8, Calendar::ISO).or_throw(vm)?;
    let md =
        PlainMonthDay::new_with_overflow(m as u8, d as u8, cal, Overflow::Reject, Some(y as i32))
            .or_throw(vm)?;
    create_monthday(vm, &md, Some(nt))
}

fn md_to_string(vm: &mut Vm, d: &PlainMonthDay, options: &Value) -> JsResult<Value> {
    let opts = get_options_object(vm, options)?;
    let show = get_show_calendar(vm, opts)?;
    Ok(Value::str(&d.to_ixdtf_string(show)))
}

pub(super) fn init(vm: &mut Vm, ns: ObjRef) {
    let (c, p) = make_class(
        vm,
        ns,
        "PlainMonthDay",
        2,
        ctor,
        P_MONTHDAY,
        "Temporal.PlainMonthDay",
    );

    vm.define_method(c, "from", 1, |vm, c| {
        let d = to_temporal_monthday(vm, &c.arg(0), &c.arg(1))?;
        create_monthday(vm, &d, None)
    });

    vm.define_getter(
        p,
        "calendarId",
        |vm, c| Ok(cal_id(this_monthday(vm, &c.this)?.calendar())),
        None,
    );
    vm.define_getter(
        p,
        "monthCode",
        |vm, c| {
            Ok(Value::str(
                this_monthday(vm, &c.this)?.month_code().as_str(),
            ))
        },
        None,
    );
    vm.define_getter(
        p,
        "day",
        |vm, c| Ok(Value::Number(this_monthday(vm, &c.this)?.day().into())),
        None,
    );

    vm.define_method(p, "with", 1, |vm, c| {
        let d = this_monthday(vm, &c.this)?;
        let like = c.arg(0);
        if !is_partial_temporal_object(vm, &like)? {
            return Err(vm.type_error("with() argument must be a partial month-day object"));
        }
        let Value::Object(o) = like else {
            return Err(vm.type_error("invalid argument"));
        };
        let cal = d.calendar().clone();
        let f = prepare_fields(vm, &cal, o, F_DATE, Required::Partial)?;
        let overflow = overflow_from(vm, &c.arg(1))?;
        let cf = f.calendar_fields(vm)?;
        let r = d.with(cf, Some(overflow)).or_throw(vm)?;
        create_monthday(vm, &r, None)
    });
    vm.define_method(p, "equals", 1, |vm, c| {
        let d = this_monthday(vm, &c.this)?;
        let o = to_temporal_monthday(vm, &c.arg(0), &Value::Undefined)?;
        Ok(Value::Bool(
            d.iso == o.iso && d.calendar().identifier() == o.calendar().identifier(),
        ))
    });
    vm.define_method(p, "toPlainDate", 1, |vm, c| {
        let d = this_monthday(vm, &c.this)?;
        let Value::Object(o) = c.arg(0) else {
            return Err(vm.type_error("toPlainDate argument must be an object"));
        };
        let cal = d.calendar().clone();
        let f = prepare_fields(vm, &cal, o, F_YEAR, Required::List(0))?;
        let cf = f.calendar_fields(vm)?;
        let r = d.to_plain_date(Some(cf)).or_throw(vm)?;
        create_date(vm, &r, None)
    });
    vm.define_method(p, "toString", 0, |vm, c| {
        let d = this_monthday(vm, &c.this)?;
        md_to_string(vm, &d, &c.arg(0))
    });
    vm.define_method(p, "toJSON", 0, |vm, c| {
        let d = this_monthday(vm, &c.this)?;
        md_to_string(vm, &d, &Value::Undefined)
    });
    #[cfg(feature = "intl")]
    vm.define_method(p, "toLocaleString", 0, |vm, c| {
        this_monthday(vm, &c.this)?;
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
