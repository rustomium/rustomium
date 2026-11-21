//! Temporal.Duration (Temporal proposal §7).

use oxide_js_vm::{CallCtx, JsResult, ObjRef, ObjectKind, PropertyKey, Value, Vm};
use temporal_rs::options::{
    Disambiguation, OffsetDisambiguation, Overflow, RelativeTo, RoundingMode, Unit,
};
use temporal_rs::partial::PartialZonedDateTime;
use temporal_rs::{Duration, ZonedDateTime};

use super::*;

const FIELDS: [&str; 10] = [
    "years",
    "months",
    "weeks",
    "days",
    "hours",
    "minutes",
    "seconds",
    "milliseconds",
    "microseconds",
    "nanoseconds",
];

/// Alphabetical reading order of the duration properties (indices into
/// [`FIELDS`]).
const READ_ORDER: [usize; 10] = [3, 4, 8, 7, 5, 1, 9, 6, 2, 0];

fn make_duration(vm: &mut Vm, f: &[f64; 10]) -> JsResult<Duration> {
    Duration::new(
        f[0] as i64,
        f[1] as i64,
        f[2] as i64,
        f[3] as i64,
        f[4] as i64,
        f[5] as i64,
        f[6] as i64,
        f[7] as i64,
        f[8] as i128,
        f[9] as i128,
    )
    .or_throw(vm)
}

fn fields_of(d: &Duration) -> [f64; 10] {
    [
        d.years() as f64,
        d.months() as f64,
        d.weeks() as f64,
        d.days() as f64,
        d.hours() as f64,
        d.minutes() as f64,
        d.seconds() as f64,
        d.milliseconds() as f64,
        d.microseconds() as f64,
        d.nanoseconds() as f64,
    ]
}

/// ToTemporalPartialDurationRecord.
fn to_partial_duration(vm: &mut Vm, v: &Value) -> JsResult<[Option<f64>; 10]> {
    let Value::Object(o) = v else {
        return Err(vm.type_error("duration-like must be an object"));
    };
    let o = *o;
    let mut out = [None; 10];
    let mut any = false;
    for &i in &READ_ORDER {
        let val = vm.get_prop(o, PropertyKey::from_static(FIELDS[i]))?;
        if !val.is_undefined() {
            any = true;
            out[i] = Some(to_integer_if_integral(vm, &val)?);
        }
    }
    if !any {
        return Err(vm.type_error("duration-like object has no duration properties"));
    }
    Ok(out)
}

/// ToTemporalDuration.
pub(super) fn to_temporal_duration(vm: &mut Vm, item: &Value) -> JsResult<Duration> {
    if let Some(d) = get_duration(vm, item) {
        return Ok(d);
    }
    match item {
        Value::Object(_) => {
            let p = to_partial_duration(vm, item)?;
            let f = p.map(|x| x.unwrap_or(0.0));
            make_duration(vm, &f)
        }
        Value::String(s) => {
            let s = s.to_rust_string();
            if !s.is_ascii() {
                return Err(vm.range_error("invalid duration string"));
            }
            Duration::from_utf8(s.as_bytes()).or_throw(vm)
        }
        _ => Err(vm.type_error("cannot convert value to Temporal.Duration")),
    }
}

/// GetTemporalRelativeToOption.
pub(super) fn relative_to_option(
    vm: &mut Vm,
    opts: Option<ObjRef>,
) -> JsResult<Option<RelativeTo>> {
    let Some(o) = opts else { return Ok(None) };
    let v = vm.get_prop(o, "relativeTo")?;
    match &v {
        Value::Undefined => Ok(None),
        Value::Object(item) => {
            let item = *item;
            if let Some(z) = get_zoned(vm, &v) {
                return Ok(Some(RelativeTo::ZonedDateTime(z)));
            }
            if let Some(d) = get_date(vm, &v) {
                return Ok(Some(RelativeTo::PlainDate(d)));
            }
            if let Some(dt) = get_datetime(vm, &v) {
                return Ok(Some(RelativeTo::PlainDate(dt.to_plain_date())));
            }
            let cal = calendar_with_iso_default(vm, item)?;
            let f = prepare_fields(
                vm,
                &cal,
                item,
                F_DATE | F_TIME | F_OFFSET | F_TIME_ZONE,
                Required::List(0),
            )?;
            match f.time_zone {
                None => {
                    // InterpretTemporalDateTimeFields: the combined date-time
                    // is not range-checked, only the date is.
                    let cf = f.calendar_fields(vm)?;
                    let d = cal.date_from_fields(cf, Overflow::Constrain).or_throw(vm)?;
                    Ok(Some(RelativeTo::PlainDate(d)))
                }
                Some(tz) => {
                    let cf = f.calendar_fields(vm)?;
                    let pt = f.full_time(vm, Overflow::Constrain)?;
                    let mut p = PartialZonedDateTime::new()
                        .with_calendar_fields(cf)
                        .with_time(pt)
                        .with_timezone(Some(tz));
                    p.calendar = cal;
                    if let Some(off) = f.offset {
                        p = p.with_offset(off);
                    }
                    let z = ZonedDateTime::from_partial(
                        p,
                        Some(Overflow::Constrain),
                        Some(Disambiguation::Compatible),
                        Some(OffsetDisambiguation::Reject),
                    )
                    .or_throw(vm)?;
                    Ok(Some(RelativeTo::ZonedDateTime(z)))
                }
            }
        }
        Value::String(s) => {
            let s = s.to_rust_string();
            if !s.is_ascii() {
                return Err(vm.range_error("invalid relativeTo string"));
            }
            Ok(Some(RelativeTo::try_from_str(&s).or_throw(vm)?))
        }
        _ => Err(vm.type_error("relativeTo must be an object or string")),
    }
}

fn ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Temporal.Duration must be called with new"));
    };
    let mut f = [0.0; 10];
    for (i, slot) in f.iter_mut().enumerate() {
        let a = c.arg(i);
        if !a.is_undefined() {
            *slot = to_integer_if_integral(vm, &a)?;
        }
    }
    let d = make_duration(vm, &f)?;
    create_duration(vm, &d, Some(nt))
}

fn duration_to_string(vm: &mut Vm, d: &Duration, options: &Value) -> JsResult<Value> {
    let opts = get_options_object(vm, options)?;
    let o = read_to_string_opts(vm, opts)?;
    if o.smallest == Some(Unit::Minute) {
        validate_unit(vm, o.smallest, UnitGroup::Time, &[])?;
        return Err(vm.range_error("smallestUnit must not be minute"));
    }
    let r = o.validate(vm)?;
    let s = d.as_temporal_string(r).or_throw(vm)?;
    Ok(Value::str(&s))
}

pub(super) fn init(vm: &mut Vm, ns: ObjRef) {
    let (c, p) = make_class(vm, ns, "Duration", 0, ctor, P_DURATION, "Temporal.Duration");

    vm.define_method(c, "from", 1, |vm, c| {
        let d = to_temporal_duration(vm, &c.arg(0))?;
        create_duration(vm, &d, None)
    });
    vm.define_method(c, "compare", 2, |vm, c| {
        let one = to_temporal_duration(vm, &c.arg(0))?;
        let two = to_temporal_duration(vm, &c.arg(1))?;
        let opts = get_options_object(vm, &c.arg(2))?;
        let rel = relative_to_option(vm, opts)?;
        let r = one.compare(&two, rel).or_throw(vm)?;
        Ok(Value::Number(r as i8 as f64))
    });

    macro_rules! field_getter {
        ($($name:literal => $i:expr),*) => {
            $(vm.define_getter(p, $name, |vm, c| {
                let Some(s) = slots_with(vm, &c.this, TAG_DURATION) else {
                    return Err(vm.type_error("this is not a Temporal.Duration"));
                };
                Ok(s.get($i).cloned().unwrap_or(Value::Number(0.0)))
            }, None);)*
        };
    }
    field_getter!("years" => 0, "months" => 1, "weeks" => 2, "days" => 3, "hours" => 4,
        "minutes" => 5, "seconds" => 6, "milliseconds" => 7, "microseconds" => 8,
        "nanoseconds" => 9);
    vm.define_getter(
        p,
        "sign",
        |vm, c| {
            let d = this_duration(vm, &c.this)?;
            Ok(Value::Number(d.sign() as i8 as f64))
        },
        None,
    );
    vm.define_getter(
        p,
        "blank",
        |vm, c| {
            let d = this_duration(vm, &c.this)?;
            Ok(Value::Bool(d.is_zero()))
        },
        None,
    );

    vm.define_method(p, "with", 1, |vm, c| {
        let d = this_duration(vm, &c.this)?;
        let partial = to_partial_duration(vm, &c.arg(0))?;
        let cur = fields_of(&d);
        let mut f = [0.0; 10];
        for i in 0..10 {
            f[i] = partial[i].unwrap_or(cur[i]);
        }
        let r = make_duration(vm, &f)?;
        create_duration(vm, &r, None)
    });
    vm.define_method(p, "negated", 0, |vm, c| {
        let d = this_duration(vm, &c.this)?;
        create_duration(vm, &d.negated(), None)
    });
    vm.define_method(p, "abs", 0, |vm, c| {
        let d = this_duration(vm, &c.this)?;
        create_duration(vm, &d.abs(), None)
    });
    vm.define_method(p, "add", 1, |vm, c| {
        let d = this_duration(vm, &c.this)?;
        let other = to_temporal_duration(vm, &c.arg(0))?;
        let r = d.add(&other).or_throw(vm)?;
        create_duration(vm, &r, None)
    });
    vm.define_method(p, "subtract", 1, |vm, c| {
        let d = this_duration(vm, &c.this)?;
        let other = to_temporal_duration(vm, &c.arg(0))?;
        let r = d.subtract(&other).or_throw(vm)?;
        create_duration(vm, &r, None)
    });
    vm.define_method(p, "round", 1, |vm, c| {
        let d = this_duration(vm, &c.this)?;
        let o = round_to_options(vm, &c.arg(0))?;
        let largest = get_unit(vm, Some(o), "largestUnit")?;
        let rel = relative_to_option(vm, Some(o))?;
        let inc = get_rounding_increment(vm, Some(o))?;
        let mode = get_rounding_mode(vm, Some(o), RoundingMode::HalfExpand)?;
        let smallest = get_unit(vm, Some(o), "smallestUnit")?;
        validate_unit(vm, smallest, UnitGroup::DateTime, &[])?;
        validate_unit(vm, largest, UnitGroup::DateTime, &[Unit::Auto])?;
        if smallest.is_none() && largest.is_none() {
            return Err(vm.range_error("either smallestUnit or largestUnit is required"));
        }
        let ro = rounding_options(vm, largest, smallest, mode, inc)?;
        let r = d.round(ro, rel).or_throw(vm)?;
        create_duration(vm, &r, None)
    });
    vm.define_method(p, "total", 1, |vm, c| {
        let d = this_duration(vm, &c.this)?;
        let arg = c.arg(0);
        let o = match &arg {
            Value::Undefined => return Err(vm.type_error("total requires an argument")),
            Value::String(_) => {
                let o = vm.new_object_with(None, ObjectKind::Ordinary);
                vm.create_data_property_or_throw(o, PropertyKey::from_static("unit"), arg.clone())?;
                o
            }
            Value::Object(o) => *o,
            _ => return Err(vm.type_error("total argument must be an object or string")),
        };
        let rel = relative_to_option(vm, Some(o))?;
        let unit = get_unit(vm, Some(o), "unit")?;
        let Some(unit) = unit else {
            return Err(vm.range_error("unit is required"));
        };
        validate_unit(vm, Some(unit), UnitGroup::DateTime, &[])?;
        let r = d.total(unit, rel).or_throw(vm)?;
        Ok(Value::Number(r.as_inner()))
    });
    vm.define_method(p, "toString", 0, |vm, c| {
        let d = this_duration(vm, &c.this)?;
        duration_to_string(vm, &d, &c.arg(0))
    });
    vm.define_method(p, "toJSON", 0, |vm, c| {
        let d = this_duration(vm, &c.this)?;
        duration_to_string(vm, &d, &Value::Undefined)
    });
    #[cfg(feature = "intl")]
    vm.define_method(p, "toLocaleString", 0, |vm, c| {
        let d = this_duration(vm, &c.this)?;
        let rec = [
            d.years() as f64,
            d.months() as f64,
            d.weeks() as f64,
            d.days() as f64,
            d.hours() as f64,
            d.minutes() as f64,
            d.seconds() as f64,
            d.milliseconds() as f64,
            d.microseconds() as f64,
            d.nanoseconds() as f64,
        ];
        crate::intl::durationformat::duration_to_locale_string(vm, rec, &c.arg(0), &c.arg(1))
    });
    #[cfg(not(feature = "intl"))]
    crate::util::define_locale_fallback(vm, p, "toLocaleString", "toString");
    define_value_of(vm, p);
}
