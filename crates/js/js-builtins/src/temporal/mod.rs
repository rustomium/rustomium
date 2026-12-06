//! The `Temporal` namespace (Temporal proposal, ECMA-262 + ECMA-402
//! integration as tested by test262).
//!
//! Calendar, time-zone and date arithmetic is delegated to the
//! `temporal_rs` crate (project decision D-06); this module implements the
//! JS-facing layer: constructors, prototypes, argument conversion and the
//! observable order of property reads mandated by the specification.
//!
//! Temporal objects are `ObjectKind::Slots(tag, values)` objects with the
//! tags below; the `temporal_rs` value is re-derived from the stored fields
//! on every use:
//!
//! | tag | kind            | slots                                              |
//! |-----|-----------------|----------------------------------------------------|
//! | 200 | Instant         | `[epochNs: BigInt]`                                |
//! | 201 | PlainDate       | `[isoYear, isoMonth, isoDay, calendarId]`          |
//! | 202 | PlainTime       | `[h, min, s, ms, us, ns]`                          |
//! | 203 | PlainDateTime   | `[isoYear, isoMonth, isoDay, h, …, ns, calendarId]`|
//! | 204 | PlainYearMonth  | `[isoYear, isoMonth, isoDay, calendarId]`          |
//! | 205 | PlainMonthDay   | `[isoYear, isoMonth, isoDay, calendarId]`          |
//! | 206 | Duration        | `[years, …, nanoseconds]` (10 Numbers)             |
//! | 207 | ZonedDateTime   | `[epochNs: BigInt, timeZoneId, calendarId]`        |

/// Defines the calendar-dependent getters shared by PlainDate,
/// PlainDateTime and ZonedDateTime (`$this` extracts the receiver).
macro_rules! date_getters {
    ($vm:expr, $p:expr, $this:ident) => {{
        year_month_getters!($vm, $p, $this);
        $vm.define_getter(
            $p,
            "day",
            |vm, c| Ok(Value::Number($this(vm, &c.this)?.day().into())),
            None,
        );
        $vm.define_getter(
            $p,
            "dayOfWeek",
            |vm, c| Ok(Value::Number($this(vm, &c.this)?.day_of_week().into())),
            None,
        );
        $vm.define_getter(
            $p,
            "dayOfYear",
            |vm, c| Ok(Value::Number($this(vm, &c.this)?.day_of_year().into())),
            None,
        );
        $vm.define_getter(
            $p,
            "weekOfYear",
            |vm, c| {
                Ok($this(vm, &c.this)?
                    .week_of_year()
                    .map_or(Value::Undefined, |w| Value::Number(w.into())))
            },
            None,
        );
        $vm.define_getter(
            $p,
            "yearOfWeek",
            |vm, c| {
                Ok($this(vm, &c.this)?
                    .year_of_week()
                    .map_or(Value::Undefined, |w| Value::Number(w.into())))
            },
            None,
        );
        $vm.define_getter(
            $p,
            "daysInWeek",
            |vm, c| Ok(Value::Number($this(vm, &c.this)?.days_in_week().into())),
            None,
        );
    }};
}

/// Getters shared by all calendar-carrying types with a year and month.
macro_rules! year_month_getters {
    ($vm:expr, $p:expr, $this:ident) => {{
        $vm.define_getter(
            $p,
            "calendarId",
            |vm, c| Ok(cal_id($this(vm, &c.this)?.calendar())),
            None,
        );
        $vm.define_getter(
            $p,
            "era",
            |vm, c| {
                Ok($this(vm, &c.this)?
                    .era()
                    .map_or(Value::Undefined, |e| Value::str(e.as_str())))
            },
            None,
        );
        $vm.define_getter(
            $p,
            "eraYear",
            |vm, c| {
                Ok($this(vm, &c.this)?
                    .era_year()
                    .map_or(Value::Undefined, |e| Value::Number(e.into())))
            },
            None,
        );
        $vm.define_getter(
            $p,
            "year",
            |vm, c| Ok(Value::Number($this(vm, &c.this)?.year().into())),
            None,
        );
        $vm.define_getter(
            $p,
            "month",
            |vm, c| Ok(Value::Number($this(vm, &c.this)?.month().into())),
            None,
        );
        $vm.define_getter(
            $p,
            "monthCode",
            |vm, c| Ok(Value::str($this(vm, &c.this)?.month_code().as_str())),
            None,
        );
        $vm.define_getter(
            $p,
            "daysInMonth",
            |vm, c| Ok(Value::Number($this(vm, &c.this)?.days_in_month().into())),
            None,
        );
        $vm.define_getter(
            $p,
            "daysInYear",
            |vm, c| Ok(Value::Number($this(vm, &c.this)?.days_in_year().into())),
            None,
        );
        $vm.define_getter(
            $p,
            "monthsInYear",
            |vm, c| Ok(Value::Number($this(vm, &c.this)?.months_in_year().into())),
            None,
        );
        $vm.define_getter(
            $p,
            "inLeapYear",
            |vm, c| Ok(Value::Bool($this(vm, &c.this)?.in_leap_year())),
            None,
        );
    }};
}

/// hour … nanosecond getters.
macro_rules! time_getters {
    ($vm:expr, $p:expr, $this:ident) => {{
        $vm.define_getter(
            $p,
            "hour",
            |vm, c| Ok(Value::Number($this(vm, &c.this)?.hour().into())),
            None,
        );
        $vm.define_getter(
            $p,
            "minute",
            |vm, c| Ok(Value::Number($this(vm, &c.this)?.minute().into())),
            None,
        );
        $vm.define_getter(
            $p,
            "second",
            |vm, c| Ok(Value::Number($this(vm, &c.this)?.second().into())),
            None,
        );
        $vm.define_getter(
            $p,
            "millisecond",
            |vm, c| Ok(Value::Number($this(vm, &c.this)?.millisecond().into())),
            None,
        );
        $vm.define_getter(
            $p,
            "microsecond",
            |vm, c| Ok(Value::Number($this(vm, &c.this)?.microsecond().into())),
            None,
        );
        $vm.define_getter(
            $p,
            "nanosecond",
            |vm, c| Ok(Value::Number($this(vm, &c.this)?.nanosecond().into())),
            None,
        );
    }};
}

mod date;
mod datetime;
mod duration;
mod instant;
mod monthday;
mod now;
mod time;
mod yearmonth;
mod zoned;

use std::rc::Rc;

use oxide_js_vm::bigint::BigInt;
use oxide_js_vm::conv::Hint;
use oxide_js_vm::shape::attrs;
use oxide_js_vm::{
    JsObject, JsResult, NativeFn, ObjRef, ObjectKind, PropertyKey, Throw, Value, Vm,
};
use temporal_rs::error::ErrorKind;
use temporal_rs::fields::CalendarFields;
use temporal_rs::options::{
    DifferenceSettings, Disambiguation, DisplayCalendar, OffsetDisambiguation, Overflow,
    RoundingIncrement, RoundingMode, Unit,
};
use temporal_rs::parsers::Precision;
use temporal_rs::partial::PartialTime;
use temporal_rs::{
    Calendar, Duration, Instant, MonthCode, PlainDate, PlainDateTime, PlainMonthDay, PlainTime,
    PlainYearMonth, TemporalError, TimeZone, TinyAsciiStr, UtcOffset, ZonedDateTime,
};

use crate::util::{define_global, to_string_tag};

// ---------------------------------------------------------------- tags

pub(super) const TAG_INSTANT: u32 = 200;
pub(super) const TAG_DATE: u32 = 201;
pub(super) const TAG_TIME: u32 = 202;
pub(super) const TAG_DATETIME: u32 = 203;
pub(super) const TAG_YEARMONTH: u32 = 204;
pub(super) const TAG_MONTHDAY: u32 = 205;
pub(super) const TAG_DURATION: u32 = 206;
pub(super) const TAG_ZONED: u32 = 207;

pub(super) const P_INSTANT: &str = "Temporal.Instant.prototype";
pub(super) const P_DATE: &str = "Temporal.PlainDate.prototype";
pub(super) const P_TIME: &str = "Temporal.PlainTime.prototype";
pub(super) const P_DATETIME: &str = "Temporal.PlainDateTime.prototype";
pub(super) const P_YEARMONTH: &str = "Temporal.PlainYearMonth.prototype";
pub(super) const P_MONTHDAY: &str = "Temporal.PlainMonthDay.prototype";
pub(super) const P_DURATION: &str = "Temporal.Duration.prototype";
pub(super) const P_ZONED: &str = "Temporal.ZonedDateTime.prototype";

/// Installs `Temporal` on the global object.
pub(crate) fn init(vm: &mut Vm) {
    let t = vm.new_object();
    to_string_tag(vm, t, "Temporal");
    define_global(vm, "Temporal", Value::Object(t));
    vm.intrinsics_mut().extra.insert("Temporal", t);
    instant::init(vm, t);
    datetime::init(vm, t);
    date::init(vm, t);
    time::init(vm, t);
    yearmonth::init(vm, t);
    monthday::init(vm, t);
    duration::init(vm, t);
    zoned::init(vm, t);
    now::init(vm, t);
}

/// Creates constructor `name` with prototype `proto` and defines it on the
/// `Temporal` namespace object `ns`.
pub(super) fn make_class(
    vm: &mut Vm,
    ns: ObjRef,
    name: &'static str,
    length: u32,
    f: NativeFn,
    proto_name: &'static str,
    tag: &str,
) -> (ObjRef, ObjRef) {
    let proto = vm.new_object();
    vm.intrinsics_mut().extra.insert(proto_name, proto);
    let c = vm.new_native(name, length, f, true);
    vm.define_value(c, "prototype", Value::Object(proto), 0);
    vm.define_value(proto, "constructor", Value::Object(c), attrs::WC);
    vm.define_value(ns, name, Value::Object(c), attrs::WC);
    to_string_tag(vm, proto, tag);
    (c, proto)
}

/// Defines the `valueOf` method that always throws (all Temporal types).
pub(super) fn define_value_of(vm: &mut Vm, proto: ObjRef) {
    vm.define_method(proto, "valueOf", 0, |vm, _| {
        Err(vm.type_error(
            "Temporal objects cannot be converted to primitives; use compare() or equals()",
        ))
    });
}

// ---------------------------------------------------------------- errors

/// Converts a `temporal_rs` error into a JS exception.
pub(super) fn terr(vm: &mut Vm, e: TemporalError) -> Throw {
    let msg = e.to_string();
    match e.kind() {
        ErrorKind::Type => vm.type_error(&msg),
        ErrorKind::Syntax | ErrorKind::Range | ErrorKind::Generic | ErrorKind::Assert => {
            vm.range_error(&msg)
        }
    }
}

/// `TemporalResult` → `JsResult` adapter.
pub(super) trait OrThrow<T> {
    fn or_throw(self, vm: &mut Vm) -> JsResult<T>;
}

impl<T> OrThrow<T> for Result<T, TemporalError> {
    fn or_throw(self, vm: &mut Vm) -> JsResult<T> {
        self.map_err(|e| terr(vm, e))
    }
}

// ---------------------------------------------------------------- slots

fn num(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => *n,
        _ => 0.0,
    }
}

fn text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.to_rust_string(),
        _ => String::new(),
    }
}

fn bigint_to_i128(b: &BigInt) -> Option<i128> {
    b.to_string_radix(10).parse::<i128>().ok()
}

pub(super) fn i128_to_bigint(v: i128) -> Value {
    let mag = BigInt::parse_digits(&v.unsigned_abs().to_string(), 10).unwrap_or_else(BigInt::zero);
    let b = if v < 0 { mag.neg() } else { mag };
    Value::BigInt(Rc::new(b))
}

/// The slot values of a Temporal object with tag `tag`.
pub(super) fn slots_with(vm: &Vm, v: &Value, tag: u32) -> Option<Vec<Value>> {
    let Value::Object(o) = v else { return None };
    match &vm.obj_for_kind(*o).kind {
        ObjectKind::Slots(t, vals) if *t == tag => Some(vals.to_vec()),
        _ => None,
    }
}

/// The Temporal tag of `v` (200..=207), if any.
pub(super) fn temporal_tag(vm: &Vm, v: &Value) -> Option<u32> {
    let Value::Object(o) = v else { return None };
    match &vm.obj_for_kind(*o).kind {
        ObjectKind::Slots(t, _) if (TAG_INSTANT..=TAG_ZONED).contains(t) => Some(*t),
        _ => None,
    }
}

pub(super) fn cal_from_id(id: &str) -> Calendar {
    Calendar::try_from_utf8(id.as_bytes()).unwrap_or_default()
}

pub(super) fn tz_from_id(id: &str) -> Option<TimeZone> {
    TimeZone::try_from_identifier_str(id).ok()
}

pub(super) fn cal_id(c: &Calendar) -> Value {
    Value::str(c.identifier())
}

fn u8c(v: f64) -> u8 {
    v.clamp(0.0, 255.0) as u8
}

fn u16c(v: f64) -> u16 {
    v.clamp(0.0, 65535.0) as u16
}

pub(super) fn get_instant(vm: &Vm, v: &Value) -> Option<Instant> {
    let s = slots_with(vm, v, TAG_INSTANT)?;
    let Some(Value::BigInt(b)) = s.first() else {
        return None;
    };
    Instant::try_new(bigint_to_i128(b)?).ok()
}

pub(super) fn get_date(vm: &Vm, v: &Value) -> Option<PlainDate> {
    let s = slots_with(vm, v, TAG_DATE)?;
    PlainDate::try_new(
        num(s.first()) as i32,
        u8c(num(s.get(1))),
        u8c(num(s.get(2))),
        cal_from_id(&text(s.get(3))),
    )
    .ok()
}

pub(super) fn get_time(vm: &Vm, v: &Value) -> Option<PlainTime> {
    let s = slots_with(vm, v, TAG_TIME)?;
    PlainTime::try_new(
        u8c(num(s.first())),
        u8c(num(s.get(1))),
        u8c(num(s.get(2))),
        u16c(num(s.get(3))),
        u16c(num(s.get(4))),
        u16c(num(s.get(5))),
    )
    .ok()
}

pub(super) fn get_datetime(vm: &Vm, v: &Value) -> Option<PlainDateTime> {
    let s = slots_with(vm, v, TAG_DATETIME)?;
    PlainDateTime::try_new(
        num(s.first()) as i32,
        u8c(num(s.get(1))),
        u8c(num(s.get(2))),
        u8c(num(s.get(3))),
        u8c(num(s.get(4))),
        u8c(num(s.get(5))),
        u16c(num(s.get(6))),
        u16c(num(s.get(7))),
        u16c(num(s.get(8))),
        cal_from_id(&text(s.get(9))),
    )
    .ok()
}

pub(super) fn get_yearmonth(vm: &Vm, v: &Value) -> Option<PlainYearMonth> {
    let s = slots_with(vm, v, TAG_YEARMONTH)?;
    PlainYearMonth::try_new(
        num(s.first()) as i32,
        u8c(num(s.get(1))),
        Some(u8c(num(s.get(2)))),
        cal_from_id(&text(s.get(3))),
    )
    .ok()
}

pub(super) fn get_monthday(vm: &Vm, v: &Value) -> Option<PlainMonthDay> {
    let s = slots_with(vm, v, TAG_MONTHDAY)?;
    PlainMonthDay::new_with_overflow(
        u8c(num(s.get(1))),
        u8c(num(s.get(2))),
        cal_from_id(&text(s.get(3))),
        Overflow::Reject,
        Some(num(s.first()) as i32),
    )
    .ok()
}

pub(super) fn get_duration(vm: &Vm, v: &Value) -> Option<Duration> {
    let s = slots_with(vm, v, TAG_DURATION)?;
    let f = |i: usize| num(s.get(i));
    Duration::new(
        f(0) as i64,
        f(1) as i64,
        f(2) as i64,
        f(3) as i64,
        f(4) as i64,
        f(5) as i64,
        f(6) as i64,
        f(7) as i64,
        f(8) as i128,
        f(9) as i128,
    )
    .ok()
}

pub(super) fn get_zoned(vm: &Vm, v: &Value) -> Option<ZonedDateTime> {
    let s = slots_with(vm, v, TAG_ZONED)?;
    let Some(Value::BigInt(b)) = s.first() else {
        return None;
    };
    let ns = bigint_to_i128(b)?;
    let tz = tz_from_id(&text(s.get(1)))?;
    ZonedDateTime::try_new(ns, tz, cal_from_id(&text(s.get(2)))).ok()
}

macro_rules! this_getter {
    ($name:ident, $get:ident, $ty:ty, $what:literal) => {
        pub(super) fn $name(vm: &mut Vm, v: &Value) -> JsResult<$ty> {
            match $get(vm, v) {
                Some(x) => Ok(x),
                None => Err(vm.type_error(concat!("this is not a Temporal.", $what))),
            }
        }
    };
}
this_getter!(this_instant, get_instant, Instant, "Instant");
this_getter!(this_date, get_date, PlainDate, "PlainDate");
this_getter!(this_time, get_time, PlainTime, "PlainTime");
this_getter!(this_datetime, get_datetime, PlainDateTime, "PlainDateTime");
this_getter!(
    this_yearmonth,
    get_yearmonth,
    PlainYearMonth,
    "PlainYearMonth"
);
this_getter!(this_monthday, get_monthday, PlainMonthDay, "PlainMonthDay");
this_getter!(this_duration, get_duration, Duration, "Duration");
this_getter!(this_zoned, get_zoned, ZonedDateTime, "ZonedDateTime");

fn new_temporal(
    vm: &mut Vm,
    nt: Option<ObjRef>,
    proto_name: &'static str,
    tag: u32,
    vals: Vec<Value>,
) -> JsResult<Value> {
    let proto = match nt {
        Some(nt) => vm.get_prototype_from_constructor_named(nt, proto_name)?,
        None => match vm.intrinsic(proto_name) {
            Some(p) => p,
            None => vm.intrinsics().object_prototype,
        },
    };
    let vals = vm.slot_values_from(vals);
    Ok(Value::Object(vm.alloc(JsObject::new(
        Some(proto),
        ObjectKind::Slots(tag, vals),
    ))))
}

/// `(year, month, day)` of the proleptic Gregorian date `days` days after
/// 1970-01-01.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn iso_from_epoch_ns(ns: i128) -> (f64, f64, f64) {
    let days = ns.div_euclid(86_400_000_000_000) as i64;
    let (y, m, d) = civil_from_days(days);
    (y as f64, m as f64, d as f64)
}

pub(super) fn create_instant(vm: &mut Vm, i: &Instant, nt: Option<ObjRef>) -> JsResult<Value> {
    let ns = i128_to_bigint(i.as_i128());
    new_temporal(vm, nt, P_INSTANT, TAG_INSTANT, vec![ns])
}

pub(super) fn create_date(vm: &mut Vm, d: &PlainDate, nt: Option<ObjRef>) -> JsResult<Value> {
    let (y, m, dd) = iso_from_epoch_ns(d.epoch_ns_for_utc().as_i128());
    let vals = vec![
        Value::Number(y),
        Value::Number(m),
        Value::Number(dd),
        cal_id(d.calendar()),
    ];
    new_temporal(vm, nt, P_DATE, TAG_DATE, vals)
}

pub(super) fn create_time(vm: &mut Vm, t: &PlainTime, nt: Option<ObjRef>) -> JsResult<Value> {
    let vals = vec![
        Value::Number(t.hour().into()),
        Value::Number(t.minute().into()),
        Value::Number(t.second().into()),
        Value::Number(t.millisecond().into()),
        Value::Number(t.microsecond().into()),
        Value::Number(t.nanosecond().into()),
    ];
    new_temporal(vm, nt, P_TIME, TAG_TIME, vals)
}

pub(super) fn create_datetime(
    vm: &mut Vm,
    t: &PlainDateTime,
    nt: Option<ObjRef>,
) -> JsResult<Value> {
    let vals = vec![
        Value::Number(t.iso_year().into()),
        Value::Number(t.iso_month().into()),
        Value::Number(t.iso_day().into()),
        Value::Number(t.hour().into()),
        Value::Number(t.minute().into()),
        Value::Number(t.second().into()),
        Value::Number(t.millisecond().into()),
        Value::Number(t.microsecond().into()),
        Value::Number(t.nanosecond().into()),
        cal_id(t.calendar()),
    ];
    new_temporal(vm, nt, P_DATETIME, TAG_DATETIME, vals)
}

pub(super) fn create_yearmonth(
    vm: &mut Vm,
    t: &PlainYearMonth,
    nt: Option<ObjRef>,
) -> JsResult<Value> {
    let (y, m, d) = iso_from_epoch_ns(t.epoch_ns_for_utc().as_i128());
    let vals = vec![
        Value::Number(y),
        Value::Number(m),
        Value::Number(d),
        cal_id(t.calendar()),
    ];
    new_temporal(vm, nt, P_YEARMONTH, TAG_YEARMONTH, vals)
}

pub(super) fn create_monthday(
    vm: &mut Vm,
    t: &PlainMonthDay,
    nt: Option<ObjRef>,
) -> JsResult<Value> {
    let vals = vec![
        Value::Number(t.iso.year.into()),
        Value::Number(t.iso.month.into()),
        Value::Number(t.iso.day.into()),
        cal_id(t.calendar()),
    ];
    new_temporal(vm, nt, P_MONTHDAY, TAG_MONTHDAY, vals)
}

pub(super) fn create_duration(vm: &mut Vm, d: &Duration, nt: Option<ObjRef>) -> JsResult<Value> {
    let z = |v: f64| Value::Number(if v == 0.0 { 0.0 } else { v });
    let vals = vec![
        z(d.years() as f64),
        z(d.months() as f64),
        z(d.weeks() as f64),
        z(d.days() as f64),
        z(d.hours() as f64),
        z(d.minutes() as f64),
        z(d.seconds() as f64),
        z(d.milliseconds() as f64),
        z(d.microseconds() as f64),
        z(d.nanoseconds() as f64),
    ];
    new_temporal(vm, nt, P_DURATION, TAG_DURATION, vals)
}

pub(super) fn create_zoned(vm: &mut Vm, z: &ZonedDateTime, nt: Option<ObjRef>) -> JsResult<Value> {
    let ns = i128_to_bigint(z.epoch_nanoseconds().as_i128());
    let tz = z.time_zone().identifier().or_throw(vm)?;
    let vals = vec![ns, Value::str(&tz), cal_id(z.calendar())];
    new_temporal(vm, nt, P_ZONED, TAG_ZONED, vals)
}

// ---------------------------------------------------------------- conversions

/// ToIntegerWithTruncation.
pub(super) fn to_integer_with_truncation(vm: &mut Vm, v: &Value) -> JsResult<f64> {
    let n = vm.to_number(v)?;
    if !n.is_finite() {
        return Err(vm.range_error("value must be a finite number"));
    }
    let t = n.trunc();
    Ok(if t == 0.0 { 0.0 } else { t })
}

/// ToPositiveIntegerWithTruncation.
pub(super) fn to_positive_integer_with_truncation(vm: &mut Vm, v: &Value) -> JsResult<f64> {
    let n = to_integer_with_truncation(vm, v)?;
    if n <= 0.0 {
        return Err(vm.range_error("value must be a positive integer"));
    }
    Ok(n)
}

/// ToIntegerIfIntegral.
pub(super) fn to_integer_if_integral(vm: &mut Vm, v: &Value) -> JsResult<f64> {
    let n = vm.to_number(v)?;
    if !n.is_finite() || n.trunc() != n {
        return Err(vm.range_error("value must be an integer"));
    }
    Ok(if n == 0.0 { 0.0 } else { n })
}

pub(super) fn js_string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

/// CanonicalizeCalendar (identifier only).
pub(super) fn canonicalize_calendar(vm: &mut Vm, id: &str) -> JsResult<Calendar> {
    if id.is_empty() || !id.is_ascii() {
        return Err(vm.range_error(&format!("unknown calendar {id}")));
    }
    check_calendar_id(vm, id)?;
    Calendar::try_from_utf8(id.as_bytes()).or_throw(vm)
}

/// Calendar identifiers accepted by Temporal (AvailableCalendars plus
/// aliases); notably excludes `islamic` and `islamic-rgsa`, which only
/// Intl.DateTimeFormat accepts.
fn check_calendar_id(vm: &mut Vm, id: &str) -> JsResult<()> {
    const IDS: &[&str] = &[
        "buddhist",
        "chinese",
        "coptic",
        "dangi",
        "ethioaa",
        "ethiopic",
        "ethiopic-amete-alem",
        "gregory",
        "hebrew",
        "indian",
        "islamic-civil",
        "islamicc",
        "islamic-tbla",
        "islamic-umalqura",
        "iso8601",
        "japanese",
        "persian",
        "roc",
    ];
    if IDS.contains(&id.to_ascii_lowercase().as_str()) {
        Ok(())
    } else {
        Err(vm.range_error(&format!("unknown calendar {id}")))
    }
}

/// The `[[Calendar]]` slot of a Temporal object, if it has one.
pub(super) fn calendar_slot(vm: &Vm, v: &Value) -> Option<Calendar> {
    let tag = temporal_tag(vm, v)?;
    let s = slots_with(vm, v, tag)?;
    let id = match tag {
        TAG_DATE | TAG_YEARMONTH | TAG_MONTHDAY => text(s.get(3)),
        TAG_DATETIME => text(s.get(9)),
        TAG_ZONED => text(s.get(2)),
        _ => return None,
    };
    Some(cal_from_id(&id))
}

/// ToTemporalCalendarIdentifier.
pub(super) fn to_calendar_identifier(vm: &mut Vm, v: &Value) -> JsResult<Calendar> {
    if let Some(c) = calendar_slot(vm, v) {
        return Ok(c);
    }
    let Value::String(s) = v else {
        return Err(vm.type_error("calendar must be a string"));
    };
    let s = s.to_rust_string();
    if s.is_empty() || !s.is_ascii() {
        return Err(vm.range_error(&format!("invalid calendar {s}")));
    }
    match temporal_rs::parsers::parse_allowed_calendar_formats(s.as_bytes()) {
        Some([]) => Ok(Calendar::ISO),
        Some(id) => {
            let id = String::from_utf8_lossy(id).into_owned();
            canonicalize_calendar(vm, &id)
        }
        None => canonicalize_calendar(vm, &s),
    }
}

/// GetTemporalCalendarIdentifierWithISODefault.
pub(super) fn calendar_with_iso_default(vm: &mut Vm, item: ObjRef) -> JsResult<Calendar> {
    if let Some(c) = calendar_slot(vm, &Value::Object(item)) {
        return Ok(c);
    }
    let c = vm.get_prop(item, "calendar")?;
    if c.is_undefined() {
        return Ok(Calendar::ISO);
    }
    to_calendar_identifier(vm, &c)
}

/// ToTemporalTimeZoneIdentifier.
pub(super) fn to_time_zone_identifier(vm: &mut Vm, v: &Value) -> JsResult<TimeZone> {
    if let Some(z) = get_zoned(vm, v) {
        return Ok(*z.time_zone());
    }
    let Value::String(s) = v else {
        return Err(vm.type_error("time zone must be a string"));
    };
    let s = s.to_rust_string();
    if s.is_empty() || !s.is_ascii() {
        return Err(vm.range_error(&format!("invalid time zone {s}")));
    }
    TimeZone::try_from_str(&s).or_throw(vm)
}

/// IsPartialTemporalObject.
pub(super) fn is_partial_temporal_object(vm: &mut Vm, v: &Value) -> JsResult<bool> {
    let Value::Object(o) = v else {
        return Ok(false);
    };
    if let Some(t) = temporal_tag(vm, v)
        && t != TAG_INSTANT
        && t != TAG_DURATION
    {
        return Ok(false);
    }
    let o = *o;
    let c = vm.get_prop(o, "calendar")?;
    if !c.is_undefined() {
        return Ok(false);
    }
    let z = vm.get_prop(o, "timeZone")?;
    Ok(z.is_undefined())
}

// ---------------------------------------------------------------- options

/// GetOptionsObject: `None` stands for an empty options object.
pub(super) fn get_options_object(vm: &mut Vm, v: &Value) -> JsResult<Option<ObjRef>> {
    match v {
        Value::Undefined => Ok(None),
        Value::Object(o) => Ok(Some(*o)),
        _ => Err(vm.type_error("options must be an object or undefined")),
    }
}

/// GetOption(options, key, string, allowed, undefined).
pub(super) fn get_option_str(
    vm: &mut Vm,
    opts: Option<ObjRef>,
    key: &str,
    allowed: &[&str],
) -> JsResult<Option<String>> {
    let Some(o) = opts else { return Ok(None) };
    let v = vm.get_prop(o, PropertyKey::from_static(key))?;
    if v.is_undefined() {
        return Ok(None);
    }
    let s = js_string(vm, &v)?;
    if !allowed.is_empty() && !allowed.contains(&s.as_str()) {
        return Err(vm.range_error(&format!("{s} is not a valid value for {key}")));
    }
    Ok(Some(s))
}

/// GetTemporalOverflowOption.
pub(super) fn get_overflow(vm: &mut Vm, opts: Option<ObjRef>) -> JsResult<Overflow> {
    Ok(
        match get_option_str(vm, opts, "overflow", &["constrain", "reject"])?.as_deref() {
            Some("reject") => Overflow::Reject,
            _ => Overflow::Constrain,
        },
    )
}

/// GetOptionsObject + GetTemporalOverflowOption.
pub(super) fn overflow_from(vm: &mut Vm, options: &Value) -> JsResult<Overflow> {
    let o = get_options_object(vm, options)?;
    get_overflow(vm, o)
}

/// GetTemporalDisambiguationOption.
pub(super) fn get_disambiguation(vm: &mut Vm, opts: Option<ObjRef>) -> JsResult<Disambiguation> {
    let s = get_option_str(
        vm,
        opts,
        "disambiguation",
        &["compatible", "earlier", "later", "reject"],
    )?;
    Ok(match s.as_deref() {
        Some("earlier") => Disambiguation::Earlier,
        Some("later") => Disambiguation::Later,
        Some("reject") => Disambiguation::Reject,
        _ => Disambiguation::Compatible,
    })
}

/// GetTemporalOffsetOption.
pub(super) fn get_offset_option(
    vm: &mut Vm,
    opts: Option<ObjRef>,
    default: OffsetDisambiguation,
) -> JsResult<OffsetDisambiguation> {
    let s = get_option_str(vm, opts, "offset", &["prefer", "use", "ignore", "reject"])?;
    Ok(match s.as_deref() {
        Some("prefer") => OffsetDisambiguation::Prefer,
        Some("use") => OffsetDisambiguation::Use,
        Some("ignore") => OffsetDisambiguation::Ignore,
        Some("reject") => OffsetDisambiguation::Reject,
        _ => default,
    })
}

/// GetRoundingModeOption.
pub(super) fn get_rounding_mode(
    vm: &mut Vm,
    opts: Option<ObjRef>,
    default: RoundingMode,
) -> JsResult<RoundingMode> {
    let s = get_option_str(
        vm,
        opts,
        "roundingMode",
        &[
            "ceil",
            "floor",
            "expand",
            "trunc",
            "halfCeil",
            "halfFloor",
            "halfExpand",
            "halfTrunc",
            "halfEven",
        ],
    )?;
    Ok(match s {
        Some(s) => s.parse::<RoundingMode>().unwrap_or(default),
        None => default,
    })
}

/// GetRoundingIncrementOption.
pub(super) fn get_rounding_increment(vm: &mut Vm, opts: Option<ObjRef>) -> JsResult<u32> {
    let Some(o) = opts else { return Ok(1) };
    let v = vm.get_prop(o, "roundingIncrement")?;
    if v.is_undefined() {
        return Ok(1);
    }
    let n = to_integer_with_truncation(vm, &v)?;
    if !(1.0..=1e9).contains(&n) {
        return Err(vm.range_error("roundingIncrement must be between 1 and 1e9"));
    }
    Ok(n as u32)
}

const UNIT_NAMES: &[(&str, Unit)] = &[
    ("year", Unit::Year),
    ("month", Unit::Month),
    ("week", Unit::Week),
    ("day", Unit::Day),
    ("hour", Unit::Hour),
    ("minute", Unit::Minute),
    ("second", Unit::Second),
    ("millisecond", Unit::Millisecond),
    ("microsecond", Unit::Microsecond),
    ("nanosecond", Unit::Nanosecond),
    ("years", Unit::Year),
    ("months", Unit::Month),
    ("weeks", Unit::Week),
    ("days", Unit::Day),
    ("hours", Unit::Hour),
    ("minutes", Unit::Minute),
    ("seconds", Unit::Second),
    ("milliseconds", Unit::Millisecond),
    ("microseconds", Unit::Microsecond),
    ("nanoseconds", Unit::Nanosecond),
    ("auto", Unit::Auto),
];

/// GetTemporalUnitValuedOption (`None` = unset).
pub(super) fn get_unit(vm: &mut Vm, opts: Option<ObjRef>, key: &str) -> JsResult<Option<Unit>> {
    let Some(o) = opts else { return Ok(None) };
    let v = vm.get_prop(o, PropertyKey::from_static(key))?;
    if v.is_undefined() {
        return Ok(None);
    }
    let s = js_string(vm, &v)?;
    match UNIT_NAMES.iter().find(|(n, _)| *n == s) {
        Some((_, u)) => Ok(Some(*u)),
        None => Err(vm.range_error(&format!("{s} is not a valid value for {key}"))),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum UnitGroup {
    Date,
    Time,
    DateTime,
}

/// ValidateTemporalUnitValue.
pub(super) fn validate_unit(
    vm: &mut Vm,
    u: Option<Unit>,
    group: UnitGroup,
    extra: &[Unit],
) -> JsResult<()> {
    let Some(u) = u else { return Ok(()) };
    if extra.contains(&u) {
        return Ok(());
    }
    let ok = match u {
        Unit::Auto => false,
        _ if u.is_date_unit() => group != UnitGroup::Time,
        _ => group != UnitGroup::Date,
    };
    if ok {
        Ok(())
    } else {
        Err(vm.range_error(&format!("{u} is not a valid unit here")))
    }
}

/// MaximumTemporalDurationRoundingIncrement.
pub(super) fn max_increment(u: Unit) -> Option<u32> {
    match u {
        Unit::Hour => Some(24),
        Unit::Minute | Unit::Second => Some(60),
        Unit::Millisecond | Unit::Microsecond | Unit::Nanosecond => Some(1000),
        _ => None,
    }
}

/// ValidateTemporalRoundingIncrement.
pub(super) fn validate_increment(
    vm: &mut Vm,
    inc: u32,
    dividend: u32,
    inclusive: bool,
) -> JsResult<()> {
    let max = if inclusive {
        dividend
    } else {
        dividend.saturating_sub(1)
    };
    if inc > max || !dividend.is_multiple_of(inc) {
        return Err(vm.range_error("invalid roundingIncrement for this unit"));
    }
    Ok(())
}

pub(super) fn increment(vm: &mut Vm, inc: u32) -> JsResult<RoundingIncrement> {
    RoundingIncrement::try_new(inc).or_throw(vm)
}

/// GetDifferenceSettings. Returns settings with the *unnegated* rounding
/// mode (temporal_rs negates it itself for `since`).
pub(super) fn difference_settings(
    vm: &mut Vm,
    opts: Option<ObjRef>,
    group: UnitGroup,
    disallowed: &[Unit],
    fallback_smallest: Unit,
    smallest_largest_default: Unit,
) -> JsResult<DifferenceSettings> {
    let largest = get_unit(vm, opts, "largestUnit")?;
    let inc = get_rounding_increment(vm, opts)?;
    let mode = get_rounding_mode(vm, opts, RoundingMode::Trunc)?;
    let smallest = get_unit(vm, opts, "smallestUnit")?;
    validate_unit(vm, largest, group, &[Unit::Auto])?;
    let mut largest = largest.unwrap_or(Unit::Auto);
    if disallowed.contains(&largest) {
        return Err(vm.range_error(&format!("largestUnit {largest} is not allowed")));
    }
    validate_unit(vm, smallest, group, &[])?;
    let smallest = smallest.unwrap_or(fallback_smallest);
    if disallowed.contains(&smallest) {
        return Err(vm.range_error(&format!("smallestUnit {smallest} is not allowed")));
    }
    let default_largest = smallest_largest_default.max(smallest);
    if largest == Unit::Auto {
        largest = default_largest;
    }
    if smallest > largest {
        return Err(vm.range_error("smallestUnit must not be larger than largestUnit"));
    }
    if let Some(max) = max_increment(smallest) {
        validate_increment(vm, inc, max, false)?;
    }
    let mut s = DifferenceSettings::default();
    s.largest_unit = Some(largest);
    s.smallest_unit = Some(smallest);
    s.rounding_mode = Some(mode);
    s.increment = Some(increment(vm, inc)?);
    Ok(s)
}

/// GetTemporalFractionalSecondDigitsOption.
pub(super) fn get_fractional_digits(vm: &mut Vm, opts: Option<ObjRef>) -> JsResult<Precision> {
    let Some(o) = opts else {
        return Ok(Precision::Auto);
    };
    let v = vm.get_prop(o, "fractionalSecondDigits")?;
    if v.is_undefined() {
        return Ok(Precision::Auto);
    }
    let Value::Number(n) = v else {
        let s = js_string(vm, &v)?;
        if s != "auto" {
            return Err(vm.range_error(&format!("invalid fractionalSecondDigits {s}")));
        }
        return Ok(Precision::Auto);
    };
    if !n.is_finite() {
        return Err(vm.range_error("fractionalSecondDigits must be finite"));
    }
    let d = n.floor();
    if !(0.0..=9.0).contains(&d) {
        return Err(vm.range_error("fractionalSecondDigits must be between 0 and 9"));
    }
    Ok(Precision::Digit(d as u8))
}

/// GetTemporalShowCalendarNameOption.
pub(super) fn get_show_calendar(vm: &mut Vm, opts: Option<ObjRef>) -> JsResult<DisplayCalendar> {
    let s = get_option_str(
        vm,
        opts,
        "calendarName",
        &["auto", "always", "never", "critical"],
    )?;
    Ok(match s.as_deref() {
        Some("always") => DisplayCalendar::Always,
        Some("never") => DisplayCalendar::Never,
        Some("critical") => DisplayCalendar::Critical,
        _ => DisplayCalendar::Auto,
    })
}

/// Options for `toString` methods with sub-second precision: reads
/// fractionalSecondDigits, roundingMode and smallestUnit (in this order)
/// and returns them unvalidated.
pub(super) struct ToStringOpts {
    pub(super) precision: Precision,
    pub(super) mode: RoundingMode,
    pub(super) smallest: Option<Unit>,
}

pub(super) fn read_to_string_opts(vm: &mut Vm, opts: Option<ObjRef>) -> JsResult<ToStringOpts> {
    let precision = get_fractional_digits(vm, opts)?;
    let mode = get_rounding_mode(vm, opts, RoundingMode::Trunc)?;
    let smallest = get_unit(vm, opts, "smallestUnit")?;
    Ok(ToStringOpts {
        precision,
        mode,
        smallest,
    })
}

impl ToStringOpts {
    /// ValidateTemporalUnitValue(smallestUnit, time) + hour check.
    pub(super) fn validate(
        &self,
        vm: &mut Vm,
    ) -> JsResult<temporal_rs::options::ToStringRoundingOptions> {
        validate_unit(vm, self.smallest, UnitGroup::Time, &[])?;
        if self.smallest == Some(Unit::Hour) {
            return Err(vm.range_error("smallestUnit must not be hour"));
        }
        Ok(temporal_rs::options::ToStringRoundingOptions {
            precision: self.precision,
            smallest_unit: self.smallest,
            rounding_mode: Some(self.mode),
        })
    }
}

/// Reads the `roundTo` argument of the `round` methods: a string becomes
/// `{ smallestUnit: string }`.
pub(super) fn round_to_options(vm: &mut Vm, v: &Value) -> JsResult<ObjRef> {
    match v {
        Value::Undefined => Err(vm.type_error("round requires an options argument")),
        Value::String(_) => {
            let o = vm.new_object_with(None, ObjectKind::Ordinary);
            vm.create_data_property_or_throw(
                o,
                PropertyKey::from_static("smallestUnit"),
                v.clone(),
            )?;
            Ok(o)
        }
        Value::Object(o) => Ok(*o),
        _ => Err(vm.type_error("round options must be an object or string")),
    }
}

/// Common `round` option reading: roundingIncrement, roundingMode,
/// smallestUnit (required). Returns (increment, mode, smallestUnit).
pub(super) fn read_round_opts(vm: &mut Vm, o: ObjRef) -> JsResult<(u32, RoundingMode, Unit)> {
    let inc = get_rounding_increment(vm, Some(o))?;
    let mode = get_rounding_mode(vm, Some(o), RoundingMode::HalfExpand)?;
    let smallest = get_unit(vm, Some(o), "smallestUnit")?;
    let Some(smallest) = smallest else {
        return Err(vm.range_error("smallestUnit is required"));
    };
    Ok((inc, mode, smallest))
}

pub(super) fn rounding_options(
    vm: &mut Vm,
    largest: Option<Unit>,
    smallest: Option<Unit>,
    mode: RoundingMode,
    inc: u32,
) -> JsResult<temporal_rs::options::RoundingOptions> {
    let mut r = temporal_rs::options::RoundingOptions::default();
    r.largest_unit = largest;
    r.smallest_unit = smallest;
    r.rounding_mode = Some(mode);
    r.increment = Some(increment(vm, inc)?);
    Ok(r)
}

// ---------------------------------------------------------------- fields

pub(super) const F_DAY: u32 = 1;
pub(super) const F_ERA: u32 = 1 << 1;
pub(super) const F_ERA_YEAR: u32 = 1 << 2;
pub(super) const F_HOUR: u32 = 1 << 3;
pub(super) const F_MICROSECOND: u32 = 1 << 4;
pub(super) const F_MILLISECOND: u32 = 1 << 5;
pub(super) const F_MINUTE: u32 = 1 << 6;
pub(super) const F_MONTH: u32 = 1 << 7;
pub(super) const F_MONTH_CODE: u32 = 1 << 8;
pub(super) const F_NANOSECOND: u32 = 1 << 9;
pub(super) const F_OFFSET: u32 = 1 << 10;
pub(super) const F_SECOND: u32 = 1 << 11;
pub(super) const F_TIME_ZONE: u32 = 1 << 12;
pub(super) const F_YEAR: u32 = 1 << 13;

pub(super) const F_DATE: u32 = F_YEAR | F_MONTH | F_MONTH_CODE | F_DAY;
pub(super) const F_TIME: u32 =
    F_HOUR | F_MINUTE | F_SECOND | F_MILLISECOND | F_MICROSECOND | F_NANOSECOND;

/// Field names in code-unit order.
const FIELD_ORDER: &[(u32, &str)] = &[
    (F_DAY, "day"),
    (F_ERA, "era"),
    (F_ERA_YEAR, "eraYear"),
    (F_HOUR, "hour"),
    (F_MICROSECOND, "microsecond"),
    (F_MILLISECOND, "millisecond"),
    (F_MINUTE, "minute"),
    (F_MONTH, "month"),
    (F_MONTH_CODE, "monthCode"),
    (F_NANOSECOND, "nanosecond"),
    (F_OFFSET, "offset"),
    (F_SECOND, "second"),
    (F_TIME_ZONE, "timeZone"),
    (F_YEAR, "year"),
];

/// A calendar fields record as read from a property bag (unregulated).
#[derive(Default, Debug, Clone)]
pub(super) struct Fields {
    pub(super) year: Option<f64>,
    pub(super) month: Option<f64>,
    pub(super) month_code: Option<MonthCode>,
    pub(super) day: Option<f64>,
    pub(super) era: Option<String>,
    pub(super) era_year: Option<f64>,
    pub(super) time: [Option<f64>; 6],
    pub(super) offset: Option<UtcOffset>,
    pub(super) time_zone: Option<TimeZone>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Required {
    /// The listed fields must be present.
    List(u32),
    /// At least one field must be present.
    Partial,
}

/// Whether `cal` has `era`/`eraYear` fields (CalendarExtraFields).
pub(super) fn calendar_has_eras(cal: &Calendar) -> bool {
    !matches!(cal.identifier(), "iso8601" | "chinese" | "dangi")
}

fn time_index(f: u32) -> usize {
    match f {
        F_HOUR => 0,
        F_MINUTE => 1,
        F_SECOND => 2,
        F_MILLISECOND => 3,
        F_MICROSECOND => 4,
        _ => 5,
    }
}

/// ToMonthCode (syntax validation only).
fn to_month_code(vm: &mut Vm, v: &Value) -> JsResult<MonthCode> {
    let p = vm.to_primitive(v, Hint::String)?;
    let Value::String(s) = p else {
        return Err(vm.type_error("monthCode must be a string"));
    };
    let s = s.to_rust_string();
    if s == "M00" {
        return Err(vm.range_error("invalid monthCode M00"));
    }
    MonthCode::try_from_utf8(s.as_bytes()).or_throw(vm)
}

/// ToOffsetString + ParseDateTimeUTCOffset.
fn to_offset(vm: &mut Vm, v: &Value) -> JsResult<UtcOffset> {
    let p = vm.to_primitive(v, Hint::String)?;
    let Value::String(s) = p else {
        return Err(vm.type_error("offset must be a string"));
    };
    let s = s.to_rust_string();
    if !s.is_ascii() {
        return Err(vm.range_error("invalid offset"));
    }
    UtcOffset::from_utf8(s.as_bytes()).or_throw(vm)
}

/// PrepareCalendarFields.
pub(super) fn prepare_fields(
    vm: &mut Vm,
    cal: &Calendar,
    obj: ObjRef,
    mut names: u32,
    required: Required,
) -> JsResult<Fields> {
    if names & F_YEAR != 0 && calendar_has_eras(cal) {
        names |= F_ERA | F_ERA_YEAR;
    }
    let mut out = Fields::default();
    let mut any = false;
    for &(f, name) in FIELD_ORDER {
        if names & f == 0 {
            continue;
        }
        let v = vm.get_prop(obj, PropertyKey::from_static(name))?;
        if v.is_undefined() {
            if let Required::List(req) = required
                && req & f != 0
            {
                return Err(vm.type_error(&format!("required property {name} is missing")));
            }
            continue;
        }
        any = true;
        match f {
            F_YEAR => out.year = Some(to_integer_with_truncation(vm, &v)?),
            F_ERA_YEAR => out.era_year = Some(to_integer_with_truncation(vm, &v)?),
            F_MONTH => out.month = Some(to_positive_integer_with_truncation(vm, &v)?),
            F_DAY => out.day = Some(to_positive_integer_with_truncation(vm, &v)?),
            F_MONTH_CODE => out.month_code = Some(to_month_code(vm, &v)?),
            F_ERA => out.era = Some(js_string(vm, &v)?),
            F_OFFSET => out.offset = Some(to_offset(vm, &v)?),
            F_TIME_ZONE => out.time_zone = Some(to_time_zone_identifier(vm, &v)?),
            _ => out.time[time_index(f)] = Some(to_integer_with_truncation(vm, &v)?),
        }
    }
    if required == Required::Partial && !any {
        return Err(vm.type_error("at least one recognized property is required"));
    }
    Ok(out)
}

/// Clamps a year to `i32` range keeping its value modulo 400 (so leap-year
/// status is preserved for values far outside the Temporal range).
fn clamp_year(y: f64) -> i32 {
    if y.abs() <= 1_000_000.0 {
        return y as i32;
    }
    let r = y.rem_euclid(400.0) as i32;
    if y > 0.0 {
        1_000_000 + r
    } else {
        -1_000_400 + r
    }
}

impl Fields {
    /// The date part as `temporal_rs` calendar fields (saturating).
    pub(super) fn calendar_fields(&self, vm: &mut Vm) -> JsResult<CalendarFields> {
        let mut c = CalendarFields::new();
        c.year = self.year.map(clamp_year);
        c.month = self.month.map(u8c);
        c.month_code = self.month_code;
        c.day = self.day.map(u8c);
        c.era_year = self.era_year.map(clamp_year);
        if let Some(e) = &self.era {
            match TinyAsciiStr::<19>::try_from_str(e) {
                Ok(t) => c.era = Some(t),
                Err(_) => return Err(vm.range_error(&format!("invalid era {e}"))),
            }
        }
        Ok(c)
    }

    /// The time part, regulated per `overflow` when `regulate` (missing
    /// fields stay `None`).
    pub(super) fn partial_time(&self, vm: &mut Vm, overflow: Overflow) -> JsResult<PartialTime> {
        let mut p = PartialTime::default();
        let maxes = [23.0, 59.0, 59.0, 999.0, 999.0, 999.0];
        let mut vals = [None; 6];
        for i in 0..6 {
            if let Some(v) = self.time[i] {
                if overflow == Overflow::Reject && !(0.0..=maxes[i]).contains(&v) {
                    return Err(vm.range_error("time value out of range"));
                }
                vals[i] = Some(v.clamp(0.0, maxes[i]));
            }
        }
        p.hour = vals[0].map(|v| v as u8);
        p.minute = vals[1].map(|v| v as u8);
        p.second = vals[2].map(|v| v as u8);
        p.millisecond = vals[3].map(|v| v as u16);
        p.microsecond = vals[4].map(|v| v as u16);
        p.nanosecond = vals[5].map(|v| v as u16);
        Ok(p)
    }

    /// The time part with missing fields defaulted to 0.
    pub(super) fn full_time(&self, vm: &mut Vm, overflow: Overflow) -> JsResult<PartialTime> {
        let p = self.partial_time(vm, overflow)?;
        Ok(PartialTime {
            hour: Some(p.hour.unwrap_or(0)),
            minute: Some(p.minute.unwrap_or(0)),
            second: Some(p.second.unwrap_or(0)),
            millisecond: Some(p.millisecond.unwrap_or(0)),
            microsecond: Some(p.microsecond.unwrap_or(0)),
            nanosecond: Some(p.nanosecond.unwrap_or(0)),
        })
    }
}

/// ToTemporalTimeRecord(temporalTimeLike, completeness): reads the six
/// time properties in alphabetical order.
pub(super) fn to_time_record(vm: &mut Vm, obj: ObjRef) -> JsResult<Fields> {
    let mut f = Fields::default();
    let mut any = false;
    for &(bit, name) in FIELD_ORDER {
        if bit & F_TIME == 0 {
            continue;
        }
        let v = vm.get_prop(obj, PropertyKey::from_static(name))?;
        if !v.is_undefined() {
            any = true;
            f.time[time_index(bit)] = Some(to_integer_with_truncation(vm, &v)?);
        }
    }
    if !any {
        return Err(vm.type_error("at least one time property is required"));
    }
    Ok(f)
}

// ---------------------------------------------------------------- shared conversions

/// ToTemporalDate(item, options).
pub(super) fn to_temporal_date(vm: &mut Vm, item: &Value, options: &Value) -> JsResult<PlainDate> {
    if let Value::Object(o) = item {
        let o = *o;
        if let Some(d) = get_date(vm, item) {
            overflow_from(vm, options)?;
            return Ok(d);
        }
        if let Some(z) = get_zoned(vm, item) {
            overflow_from(vm, options)?;
            return Ok(z.to_plain_date());
        }
        if let Some(dt) = get_datetime(vm, item) {
            overflow_from(vm, options)?;
            return Ok(dt.to_plain_date());
        }
        let cal = calendar_with_iso_default(vm, o)?;
        let f = prepare_fields(vm, &cal, o, F_DATE, Required::List(0))?;
        let overflow = overflow_from(vm, options)?;
        let cf = f.calendar_fields(vm)?;
        return cal.date_from_fields(cf, overflow).or_throw(vm);
    }
    let Value::String(s) = item else {
        return Err(vm.type_error("cannot convert value to Temporal.PlainDate"));
    };
    let s = s.to_rust_string();
    let r = PlainDate::from_utf8(s.as_bytes()).or_throw(vm)?;
    overflow_from(vm, options)?;
    Ok(r)
}

/// ToTemporalDateTime(item, options).
pub(super) fn to_temporal_datetime(
    vm: &mut Vm,
    item: &Value,
    options: &Value,
) -> JsResult<PlainDateTime> {
    if let Value::Object(o) = item {
        let o = *o;
        if let Some(d) = get_datetime(vm, item) {
            overflow_from(vm, options)?;
            return Ok(d);
        }
        if let Some(z) = get_zoned(vm, item) {
            overflow_from(vm, options)?;
            return Ok(z.to_plain_date_time());
        }
        if let Some(d) = get_date(vm, item) {
            overflow_from(vm, options)?;
            return d.to_plain_date_time(None).or_throw(vm);
        }
        let cal = calendar_with_iso_default(vm, o)?;
        let f = prepare_fields(vm, &cal, o, F_DATE | F_TIME, Required::List(0))?;
        let overflow = overflow_from(vm, options)?;
        return datetime_from_fields(vm, &cal, &f, overflow);
    }
    let Value::String(s) = item else {
        return Err(vm.type_error("cannot convert value to Temporal.PlainDateTime"));
    };
    let s = s.to_rust_string();
    let r = PlainDateTime::from_utf8(s.as_bytes()).or_throw(vm)?;
    overflow_from(vm, options)?;
    Ok(r)
}

/// InterpretTemporalDateTimeFields.
pub(super) fn datetime_from_fields(
    vm: &mut Vm,
    cal: &Calendar,
    f: &Fields,
    overflow: Overflow,
) -> JsResult<PlainDateTime> {
    let cf = f.calendar_fields(vm)?;
    let date = cal.date_from_fields(cf, overflow).or_throw(vm)?;
    let pt = f.full_time(vm, overflow)?;
    let time = PlainTime::from_partial(pt, Some(overflow)).or_throw(vm)?;
    PlainDateTime::from_date_and_time(date, time).or_throw(vm)
}

/// ToTemporalTime(item, options).
pub(super) fn to_temporal_time(vm: &mut Vm, item: &Value, options: &Value) -> JsResult<PlainTime> {
    if let Value::Object(o) = item {
        let o = *o;
        if let Some(t) = get_time(vm, item) {
            overflow_from(vm, options)?;
            return Ok(t);
        }
        if let Some(dt) = get_datetime(vm, item) {
            overflow_from(vm, options)?;
            return Ok(dt.to_plain_time());
        }
        if let Some(z) = get_zoned(vm, item) {
            overflow_from(vm, options)?;
            return Ok(z.to_plain_time());
        }
        let f = to_time_record(vm, o)?;
        let overflow = overflow_from(vm, options)?;
        let pt = f.full_time(vm, overflow)?;
        return PlainTime::from_partial(pt, Some(overflow)).or_throw(vm);
    }
    let Value::String(s) = item else {
        return Err(vm.type_error("cannot convert value to Temporal.PlainTime"));
    };
    let s = s.to_rust_string();
    let r = PlainTime::from_utf8(s.as_bytes()).or_throw(vm)?;
    overflow_from(vm, options)?;
    Ok(r)
}

/// ToTimeRecordOrMidnight.
pub(super) fn to_time_or_midnight(vm: &mut Vm, v: &Value) -> JsResult<Option<PlainTime>> {
    if v.is_undefined() {
        return Ok(None);
    }
    Ok(Some(to_temporal_time(vm, v, &Value::Undefined)?))
}

/// ToTemporalInstant(item).
pub(super) fn to_temporal_instant(vm: &mut Vm, item: &Value) -> JsResult<Instant> {
    if let Some(i) = get_instant(vm, item) {
        return Ok(i);
    }
    if let Some(z) = get_zoned(vm, item) {
        return Ok(z.to_instant());
    }
    let p = vm.to_primitive(item, Hint::String)?;
    let Value::String(s) = p else {
        return Err(vm.type_error("cannot convert value to Temporal.Instant"));
    };
    let s = s.to_rust_string();
    Instant::from_utf8(s.as_bytes()).or_throw(vm)
}

/// ToTemporalDuration(item).
pub(super) fn to_temporal_duration(vm: &mut Vm, item: &Value) -> JsResult<Duration> {
    duration::to_temporal_duration(vm, item)
}
