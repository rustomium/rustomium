//! Temporal.ZonedDateTime (Temporal proposal §6).

use oxide_js_vm::{CallCtx, JsResult, ObjRef, ObjectKind, PropertyKey, Value, Vm};
use temporal_rs::ZonedDateTime;
use temporal_rs::fields::ZonedDateTimeFields;
use temporal_rs::options::{DisplayOffset, DisplayTimeZone, OffsetDisambiguation, Unit};
use temporal_rs::parsed_intermediates::ParsedZonedDateTime;
use temporal_rs::partial::PartialZonedDateTime;
use temporal_rs::provider::TransitionDirection;

use super::*;

/// ToTemporalZonedDateTime(item, options).
pub(super) fn to_temporal_zoned(
    vm: &mut Vm,
    item: &Value,
    options: &Value,
) -> JsResult<ZonedDateTime> {
    if let Value::Object(o) = item {
        let o = *o;
        if let Some(z) = get_zoned(vm, item) {
            let opts = get_options_object(vm, options)?;
            get_disambiguation(vm, opts)?;
            get_offset_option(vm, opts, OffsetDisambiguation::Reject)?;
            get_overflow(vm, opts)?;
            return Ok(z);
        }
        let cal = calendar_with_iso_default(vm, o)?;
        let f = prepare_fields(
            vm,
            &cal,
            o,
            F_DATE | F_TIME | F_OFFSET | F_TIME_ZONE,
            Required::List(F_TIME_ZONE),
        )?;
        let opts = get_options_object(vm, options)?;
        let dis = get_disambiguation(vm, opts)?;
        let off = get_offset_option(vm, opts, OffsetDisambiguation::Reject)?;
        let overflow = get_overflow(vm, opts)?;
        let cf = f.calendar_fields(vm)?;
        let pt = f.full_time(vm, overflow)?;
        let mut p = PartialZonedDateTime::new()
            .with_calendar_fields(cf)
            .with_time(pt)
            .with_timezone(f.time_zone);
        p.calendar = cal;
        if let Some(offset) = f.offset {
            p = p.with_offset(offset);
        }
        return ZonedDateTime::from_partial(p, Some(overflow), Some(dis), Some(off)).or_throw(vm);
    }
    let Value::String(s) = item else {
        return Err(vm.type_error("cannot convert value to Temporal.ZonedDateTime"));
    };
    let s = s.to_rust_string();
    let parsed = ParsedZonedDateTime::from_utf8(s.as_bytes()).or_throw(vm)?;
    let opts = get_options_object(vm, options)?;
    let dis = get_disambiguation(vm, opts)?;
    let off = get_offset_option(vm, opts, OffsetDisambiguation::Reject)?;
    get_overflow(vm, opts)?;
    ZonedDateTime::from_parsed(parsed, dis, off).or_throw(vm)
}

fn ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Temporal.ZonedDateTime must be called with new"));
    };
    let b = vm.to_bigint(&c.arg(0))?;
    let ns = match bigint_to_i128(&b) {
        Some(ns) if ns.unsigned_abs() <= 8_640_000_000_000_000_000_000 => ns,
        _ => return Err(vm.range_error("epoch nanoseconds out of range")),
    };
    let Value::String(tz) = c.arg(1) else {
        return Err(vm.type_error("time zone must be a string"));
    };
    let tz = tz.to_rust_string();
    if tz.is_empty() || !tz.is_ascii() {
        return Err(vm.range_error("invalid time zone identifier"));
    }
    let tz = TimeZone::try_from_identifier_str(&tz).or_throw(vm)?;
    let cal = match c.arg(2) {
        Value::Undefined => Calendar::ISO,
        Value::String(s) => canonicalize_calendar(vm, &s.to_rust_string())?,
        _ => return Err(vm.type_error("calendar must be a string")),
    };
    let z = ZonedDateTime::try_new(ns, tz, cal).or_throw(vm)?;
    create_zoned(vm, &z, Some(nt))
}

fn zoned_to_string(vm: &mut Vm, z: &ZonedDateTime, options: &Value) -> JsResult<Value> {
    let opts = get_options_object(vm, options)?;
    let show = get_show_calendar(vm, opts)?;
    let precision = get_fractional_digits(vm, opts)?;
    let off = get_option_str(vm, opts, "offset", &["auto", "never"])?;
    let mode = get_rounding_mode(vm, opts, temporal_rs::options::RoundingMode::Trunc)?;
    let smallest = get_unit(vm, opts, "smallestUnit")?;
    let tzn = get_option_str(vm, opts, "timeZoneName", &["auto", "never", "critical"])?;
    let r = ToStringOpts {
        precision,
        mode,
        smallest,
    }
    .validate(vm)?;
    let off = if off.as_deref() == Some("never") {
        DisplayOffset::Never
    } else {
        DisplayOffset::Auto
    };
    let tzn = match tzn.as_deref() {
        Some("never") => DisplayTimeZone::Never,
        Some("critical") => DisplayTimeZone::Critical,
        _ => DisplayTimeZone::Auto,
    };
    let s = z.to_ixdtf_string(off, tzn, show, r).or_throw(vm)?;
    Ok(Value::str(&s))
}

fn difference(vm: &mut Vm, c: &CallCtx<'_>, since: bool) -> JsResult<Value> {
    let z = this_zoned(vm, &c.this)?;
    let other = to_temporal_zoned(vm, &c.arg(0), &Value::Undefined)?;
    if z.calendar().identifier() != other.calendar().identifier() {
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
        Unit::Hour,
    )?;
    let r = if since {
        z.since(&other, s)
    } else {
        z.until(&other, s)
    }
    .or_throw(vm)?;
    create_duration(vm, &r, None)
}

fn add_sub(vm: &mut Vm, c: &CallCtx<'_>, sub: bool) -> JsResult<Value> {
    let z = this_zoned(vm, &c.this)?;
    let dur = to_temporal_duration(vm, &c.arg(0))?;
    let overflow = overflow_from(vm, &c.arg(1))?;
    let r = if sub {
        z.subtract(&dur, Some(overflow))
    } else {
        z.add(&dur, Some(overflow))
    }
    .or_throw(vm)?;
    create_zoned(vm, &r, None)
}

pub(super) fn init(vm: &mut Vm, ns: ObjRef) {
    let (c, p) = make_class(
        vm,
        ns,
        "ZonedDateTime",
        2,
        ctor,
        P_ZONED,
        "Temporal.ZonedDateTime",
    );

    vm.define_method(c, "from", 1, |vm, c| {
        let z = to_temporal_zoned(vm, &c.arg(0), &c.arg(1))?;
        create_zoned(vm, &z, None)
    });
    vm.define_method(c, "compare", 2, |vm, c| {
        let a = to_temporal_zoned(vm, &c.arg(0), &Value::Undefined)?;
        let b = to_temporal_zoned(vm, &c.arg(1), &Value::Undefined)?;
        Ok(Value::Number(a.compare_instant(&b) as i8 as f64))
    });

    date_getters!(vm, p, this_zoned);
    time_getters!(vm, p, this_zoned);
    vm.define_getter(
        p,
        "timeZoneId",
        |vm, c| {
            let z = this_zoned(vm, &c.this)?;
            let id = z.time_zone().identifier().or_throw(vm)?;
            Ok(Value::str(&id))
        },
        None,
    );
    vm.define_getter(
        p,
        "epochMilliseconds",
        |vm, c| {
            let z = this_zoned(vm, &c.this)?;
            Ok(Value::Number(
                z.epoch_nanoseconds().as_i128().div_euclid(1_000_000) as f64,
            ))
        },
        None,
    );
    vm.define_getter(
        p,
        "epochNanoseconds",
        |vm, c| {
            let z = this_zoned(vm, &c.this)?;
            Ok(i128_to_bigint(z.epoch_nanoseconds().as_i128()))
        },
        None,
    );
    vm.define_getter(
        p,
        "hoursInDay",
        |vm, c| {
            let z = this_zoned(vm, &c.this)?;
            Ok(Value::Number(z.hours_in_day().or_throw(vm)?))
        },
        None,
    );
    vm.define_getter(
        p,
        "offsetNanoseconds",
        |vm, c| {
            let z = this_zoned(vm, &c.this)?;
            Ok(Value::Number(z.offset_nanoseconds() as f64))
        },
        None,
    );
    vm.define_getter(
        p,
        "offset",
        |vm, c| {
            let z = this_zoned(vm, &c.this)?;
            Ok(Value::str(&z.offset()))
        },
        None,
    );

    vm.define_method(p, "with", 1, |vm, c| {
        let z = this_zoned(vm, &c.this)?;
        let like = c.arg(0);
        if !is_partial_temporal_object(vm, &like)? {
            return Err(vm.type_error("with() argument must be a partial zoned date-time object"));
        }
        let Value::Object(o) = like else {
            return Err(vm.type_error("invalid argument"));
        };
        let cal = z.calendar().clone();
        let f = prepare_fields(vm, &cal, o, F_DATE | F_TIME | F_OFFSET, Required::Partial)?;
        let opts = get_options_object(vm, &c.arg(1))?;
        let dis = get_disambiguation(vm, opts)?;
        let off = get_offset_option(vm, opts, OffsetDisambiguation::Prefer)?;
        let overflow = get_overflow(vm, opts)?;
        let mut fields = ZonedDateTimeFields::new();
        fields.calendar_fields = f.calendar_fields(vm)?;
        fields.time = f.partial_time(vm, overflow)?;
        fields.offset = f.offset;
        let r = z
            .with(fields, Some(dis), Some(off), Some(overflow))
            .or_throw(vm)?;
        create_zoned(vm, &r, None)
    });
    vm.define_method(p, "withPlainTime", 0, |vm, c| {
        let z = this_zoned(vm, &c.this)?;
        let t = to_time_or_midnight(vm, &c.arg(0))?;
        let r = z.with_plain_time(t).or_throw(vm)?;
        create_zoned(vm, &r, None)
    });
    vm.define_method(p, "withTimeZone", 1, |vm, c| {
        let z = this_zoned(vm, &c.this)?;
        let tz = to_time_zone_identifier(vm, &c.arg(0))?;
        let r = z.with_timezone(tz).or_throw(vm)?;
        create_zoned(vm, &r, None)
    });
    vm.define_method(p, "withCalendar", 1, |vm, c| {
        let z = this_zoned(vm, &c.this)?;
        let cal = to_calendar_identifier(vm, &c.arg(0))?;
        create_zoned(vm, &z.with_calendar(cal), None)
    });
    vm.define_method(p, "add", 1, |vm, c| add_sub(vm, c, false));
    vm.define_method(p, "subtract", 1, |vm, c| add_sub(vm, c, true));
    vm.define_method(p, "until", 1, |vm, c| difference(vm, c, false));
    vm.define_method(p, "since", 1, |vm, c| difference(vm, c, true));
    vm.define_method(p, "round", 1, |vm, c| {
        let z = this_zoned(vm, &c.this)?;
        let o = round_to_options(vm, &c.arg(0))?;
        let (inc, mode, smallest) = read_round_opts(vm, o)?;
        validate_unit(vm, Some(smallest), UnitGroup::Time, &[Unit::Day])?;
        if smallest == Unit::Day {
            validate_increment(vm, inc, 1, true)?;
        } else if let Some(max) = max_increment(smallest) {
            validate_increment(vm, inc, max, false)?;
        }
        let ro = rounding_options(vm, None, Some(smallest), mode, inc)?;
        let r = z.round(ro).or_throw(vm)?;
        create_zoned(vm, &r, None)
    });
    vm.define_method(p, "equals", 1, |vm, c| {
        let z = this_zoned(vm, &c.this)?;
        let o = to_temporal_zoned(vm, &c.arg(0), &Value::Undefined)?;
        let eq = z.equals(&o).or_throw(vm)?;
        Ok(Value::Bool(eq))
    });
    vm.define_method(p, "startOfDay", 0, |vm, c| {
        let z = this_zoned(vm, &c.this)?;
        let r = z.start_of_day().or_throw(vm)?;
        create_zoned(vm, &r, None)
    });
    vm.define_method(p, "getTimeZoneTransition", 1, |vm, c| {
        let z = this_zoned(vm, &c.this)?;
        let arg = c.arg(0);
        let o = match &arg {
            Value::Undefined => {
                return Err(vm.type_error("getTimeZoneTransition requires a direction"));
            }
            Value::String(_) => {
                let o = vm.new_object_with(None, ObjectKind::Ordinary);
                vm.create_data_property_or_throw(
                    o,
                    PropertyKey::from_static("direction"),
                    arg.clone(),
                )?;
                o
            }
            Value::Object(o) => *o,
            _ => return Err(vm.type_error("direction must be an object or string")),
        };
        let dir = get_option_str(vm, Some(o), "direction", &["next", "previous"])?;
        let dir = match dir.as_deref() {
            Some("next") => TransitionDirection::Next,
            Some(_) => TransitionDirection::Previous,
            None => return Err(vm.range_error("direction is required")),
        };
        match z.get_time_zone_transition(dir).or_throw(vm)? {
            Some(r) => create_zoned(vm, &r, None),
            None => Ok(Value::Null),
        }
    });
    vm.define_method(p, "toInstant", 0, |vm, c| {
        let z = this_zoned(vm, &c.this)?;
        create_instant(vm, &z.to_instant(), None)
    });
    vm.define_method(p, "toPlainDate", 0, |vm, c| {
        let z = this_zoned(vm, &c.this)?;
        create_date(vm, &z.to_plain_date(), None)
    });
    vm.define_method(p, "toPlainTime", 0, |vm, c| {
        let z = this_zoned(vm, &c.this)?;
        create_time(vm, &z.to_plain_time(), None)
    });
    vm.define_method(p, "toPlainDateTime", 0, |vm, c| {
        let z = this_zoned(vm, &c.this)?;
        create_datetime(vm, &z.to_plain_date_time(), None)
    });
    vm.define_method(p, "toString", 0, |vm, c| {
        let z = this_zoned(vm, &c.this)?;
        zoned_to_string(vm, &z, &c.arg(0))
    });
    vm.define_method(p, "toJSON", 0, |vm, c| {
        let z = this_zoned(vm, &c.this)?;
        zoned_to_string(vm, &z, &Value::Undefined)
    });
    #[cfg(feature = "intl")]
    vm.define_method(p, "toLocaleString", 0, |vm, c| {
        let z = this_zoned(vm, &c.this)?;
        let tz = z
            .time_zone()
            .identifier()
            .unwrap_or_else(|_| "UTC".to_string());
        let cal = z.calendar().identifier().to_string();
        crate::intl::datetimeformat::zoned_to_locale_string(
            vm,
            z.epoch_nanoseconds().as_i128(),
            &tz,
            &cal,
            &c.arg(0),
            &c.arg(1),
        )
    });
    #[cfg(not(feature = "intl"))]
    crate::util::define_locale_fallback(vm, p, "toLocaleString", "toString");
    define_value_of(vm, p);
}
