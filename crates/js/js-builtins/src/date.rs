//! Date objects ([§21.4](https://tc39.es/ecma262/#sec-date-objects)) and the
//! Annex B additions (`getYear`, `setYear`, `toGMTString`).
//!
//! The local time zone is the host's IANA zone (see `intl::tz`): LocalTZA
//! uses its UTC offsets, so the local accessors differ from the UTC ones
//! outside of UTC.

use oxide_js_vm::conv::{Hint, f64_to_integer};
use oxide_js_vm::shape::attrs;
use oxide_js_vm::{CallCtx, JsResult, JsStr, ObjectKind, PropertyKey, Value, Vm};

use crate::util::make_ctor;

const MS_PER_DAY: f64 = 86_400_000.0;
const MS_PER_HOUR: f64 = 3_600_000.0;
const MS_PER_MINUTE: f64 = 60_000.0;
const MS_PER_SECOND: f64 = 1000.0;

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

// ---------------------------------------------------------------------------
// Time value arithmetic (§21.4.1)

/// Days from 1970-01-01 to `y`-`m`-01 (`m` in 1..=12), proleptic Gregorian.
fn days_from_civil(y: f64, m: f64) -> f64 {
    let y = if m <= 2.0 { y - 1.0 } else { y };
    let era = (y / 400.0).floor();
    let yoe = y - era * 400.0;
    let mp = if m > 2.0 { m - 3.0 } else { m + 9.0 };
    let doy = ((153.0 * mp + 2.0) / 5.0).floor();
    let doe = yoe * 365.0 + (yoe / 4.0).floor() - (yoe / 100.0).floor() + doy;
    era * 146_097.0 + doe - 719_468.0
}

/// (year, month 0..=11, date 1..=31) of a day number.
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
    (if m <= 2 { y + 1 } else { y }, m - 1, d)
}

/// The decomposed fields of a finite time value.
#[derive(Clone, Copy)]
struct Fields {
    year: i64,
    month: i64,
    date: i64,
    hour: i64,
    minute: i64,
    second: i64,
    ms: i64,
    weekday: i64,
}

fn fields(t: f64) -> Fields {
    let day = (t / MS_PER_DAY).floor();
    let within = t - day * MS_PER_DAY;
    let day = day as i64;
    let within = within as i64;
    let (year, month, date) = civil_from_days(day);
    Fields {
        year,
        month,
        date,
        hour: within / 3_600_000,
        minute: within / 60_000 % 60,
        second: within / 1000 % 60,
        ms: within % 1000,
        weekday: (day + 4).rem_euclid(7),
    }
}

/// MakeTime ([§21.4.1.27](https://tc39.es/ecma262/#sec-maketime)).
fn make_time(h: f64, m: f64, s: f64, ms: f64) -> f64 {
    if !(h.is_finite() && m.is_finite() && s.is_finite() && ms.is_finite()) {
        return f64::NAN;
    }
    f64_to_integer(h) * MS_PER_HOUR
        + f64_to_integer(m) * MS_PER_MINUTE
        + f64_to_integer(s) * MS_PER_SECOND
        + f64_to_integer(ms)
}

/// MakeDay ([§21.4.1.28](https://tc39.es/ecma262/#sec-makeday)).
fn make_day(year: f64, month: f64, date: f64) -> f64 {
    if !(year.is_finite() && month.is_finite() && date.is_finite()) {
        return f64::NAN;
    }
    let y = f64_to_integer(year);
    let m = f64_to_integer(month);
    let dt = f64_to_integer(date);
    let ym = y + (m / 12.0).floor();
    if !ym.is_finite() || ym.abs() > 1e9 {
        return f64::NAN;
    }
    let mn = m.rem_euclid(12.0);
    days_from_civil(ym, mn + 1.0) + dt - 1.0
}

/// MakeDate ([§21.4.1.29](https://tc39.es/ecma262/#sec-makedate)).
fn make_date(day: f64, time: f64) -> f64 {
    if !(day.is_finite() && time.is_finite()) {
        return f64::NAN;
    }
    let tv = day * MS_PER_DAY + time;
    if tv.is_finite() { tv } else { f64::NAN }
}

/// MakeFullYear ([§21.4.1.30](https://tc39.es/ecma262/#sec-makefullyear)).
fn make_full_year(y: f64) -> f64 {
    if y.is_nan() {
        return f64::NAN;
    }
    let yi = f64_to_integer(y);
    if (0.0..=99.0).contains(&yi) {
        1900.0 + yi
    } else {
        y
    }
}

/// TimeClip ([§21.4.1.31](https://tc39.es/ecma262/#sec-timeclip)).
fn time_clip(t: f64) -> f64 {
    if !t.is_finite() || t.abs() > 8.64e15 {
        return f64::NAN;
    }
    f64_to_integer(t) + 0.0
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_millis() as f64)
}

/// LocalTZA(t, isUTC) ([§21.4.1.25](https://tc39.es/ecma262/#sec-local-time-zone-adjustment)).
fn local_tza(t: f64, is_utc: bool) -> f64 {
    let tz = crate::tz::local_time_zone();
    if tz == "UTC" || !t.is_finite() {
        return 0.0;
    }
    if is_utc {
        crate::tz::offset_ms(&tz, t)
    } else {
        crate::tz::offset_for_local_ms(&tz, t)
    }
}

/// LocalTime(t).
fn local_time(t: f64) -> f64 {
    t + local_tza(t, true)
}

/// UTC(t).
fn utc(t: f64) -> f64 {
    if !t.is_finite() {
        return f64::NAN;
    }
    t - local_tza(t, false)
}

// ---------------------------------------------------------------------------
// Formatting (§21.4.4.41)

fn year_str(y: i64) -> String {
    if y >= 0 {
        format!("{y:04}")
    } else {
        format!("-{:04}", -y)
    }
}

fn date_string(f: &Fields) -> String {
    format!(
        "{} {} {:02} {}",
        WEEKDAYS[f.weekday as usize % 7],
        MONTHS[f.month as usize % 12],
        f.date,
        year_str(f.year)
    )
}

fn time_string(f: &Fields) -> String {
    format!("{:02}:{:02}:{:02} GMT", f.hour, f.minute, f.second)
}

/// TimeZoneString ( tv ) ([§21.4.4.41.3](https://tc39.es/ecma262/#sec-timezoneestring)):
/// `+hhmm (Zone Name)`.
fn tz_string(tv: f64) -> String {
    let tz = crate::tz::local_time_zone();
    if tz == "UTC" {
        return "+0000 (Coordinated Universal Time)".into();
    }
    let off = (local_tza(tv, true) / MS_PER_MINUTE) as i64;
    let sign = if off < 0 { '-' } else { '+' };
    let a = off.abs();
    #[cfg(feature = "intl")]
    let name =
        crate::intl::datetimeformat::time_zone_long_name(&tz, tv).unwrap_or_else(|| tz.clone());
    #[cfg(not(feature = "intl"))]
    let name = tz.clone();
    format!("{sign}{:02}{:02} ({name})", a / 60, a % 60)
}

/// ToDateString ( tv ) ([§21.4.4.41.4](https://tc39.es/ecma262/#sec-todatestring)).
fn to_date_string(tv: f64) -> String {
    if tv.is_nan() {
        return "Invalid Date".into();
    }
    let f = fields(local_time(tv));
    format!("{} {}{}", date_string(&f), time_string(&f), tz_string(tv))
}

fn utc_string(tv: f64) -> String {
    if tv.is_nan() {
        return "Invalid Date".into();
    }
    let f = fields(tv);
    format!(
        "{}, {:02} {} {} {}",
        WEEKDAYS[f.weekday as usize % 7],
        f.date,
        MONTHS[f.month as usize % 12],
        year_str(f.year),
        time_string(&f)
    )
}

fn iso_string(tv: f64) -> String {
    let f = fields(tv);
    let y = if (0..=9999).contains(&f.year) {
        format!("{:04}", f.year)
    } else if f.year < 0 {
        format!("-{:06}", -f.year)
    } else {
        format!("+{:06}", f.year)
    };
    format!(
        "{y}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        f.month + 1,
        f.date,
        f.hour,
        f.minute,
        f.second,
        f.ms
    )
}

// ---------------------------------------------------------------------------
// Parsing (§21.4.3.2)

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                29
            } else {
                28
            }
        }
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

struct Cursor<'a> {
    b: &'a [u8],
    i: usize,
}

impl Cursor<'_> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn eat(&mut self, c: u8) -> bool {
        if self.peek() == Some(c) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn digits(&mut self, n: usize) -> Option<i64> {
        let mut v = 0i64;
        for _ in 0..n {
            let c = self.peek()?;
            if !c.is_ascii_digit() {
                return None;
            }
            v = v * 10 + i64::from(c - b'0');
            self.i += 1;
        }
        Some(v)
    }
}

/// The Date Time String Format ([§21.4.1.32](https://tc39.es/ecma262/#sec-date-time-string-format)).
fn parse_iso(s: &str) -> Option<f64> {
    let mut c = Cursor {
        b: s.as_bytes(),
        i: 0,
    };
    let year = match c.peek()? {
        b'+' => {
            c.i += 1;
            c.digits(6)?
        }
        b'-' => {
            c.i += 1;
            let y = c.digits(6)?;
            if y == 0 {
                return None;
            }
            -y
        }
        _ => c.digits(4)?,
    };
    let (mut month, mut day) = (1, 1);
    if c.eat(b'-') {
        month = c.digits(2)?;
        if c.eat(b'-') {
            day = c.digits(2)?;
        }
    }
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let (mut h, mut mi, mut sec, mut ms) = (0, 0, 0, 0.0);
    let mut offset = 0i64;
    let mut local = false;
    if c.eat(b'T') {
        h = c.digits(2)?;
        if !c.eat(b':') {
            return None;
        }
        mi = c.digits(2)?;
        if c.eat(b':') {
            sec = c.digits(2)?;
            if c.eat(b'.') {
                let st = c.i;
                while c.peek().is_some_and(|d| d.is_ascii_digit()) {
                    c.i += 1;
                }
                if c.i == st {
                    return None;
                }
                let frac = &s[st..c.i];
                let f3: String = frac.chars().chain("000".chars()).take(3).collect();
                ms = f3.parse::<f64>().ok()?;
            }
        }
        if h > 24 || mi > 59 || sec > 59 || (h == 24 && (mi != 0 || sec != 0 || ms != 0.0)) {
            return None;
        }
        if c.eat(b'Z') {
        } else if let Some(sign @ (b'+' | b'-')) = c.peek() {
            c.i += 1;
            let oh = c.digits(2)?;
            if !c.eat(b':') {
                return None;
            }
            let om = c.digits(2)?;
            if oh > 23 || om > 59 {
                return None;
            }
            offset = (oh * 60 + om) * if sign == b'-' { -1 } else { 1 };
        } else {
            local = true;
        }
    } else if c.eat(b'Z') {
    }
    if c.i != c.b.len() {
        return None;
    }
    let day = make_day(year as f64, (month - 1) as f64, day as f64);
    let t = make_date(day, make_time(h as f64, mi as f64, sec as f64, ms));
    if local {
        return Some(time_clip(utc(t)));
    }
    Some(time_clip(t - offset as f64 * MS_PER_MINUTE))
}

/// Date.parse: the Date Time String Format first, then the V8-compatible
/// fallback (see `date_parse`) for every other format.
fn parse_units(units: &[u16]) -> f64 {
    if units.iter().all(|&u| u <= 0x7f) {
        let text: String = units.iter().map(|&u| u as u8 as char).collect();
        if let Some(t) = parse_iso(&text) {
            return t;
        }
    }
    let Some(p) = crate::date_parse::parse(units) else {
        return f64::NAN;
    };
    let day = make_day(p.year as f64, p.month as f64, p.day as f64);
    let t = make_date(
        day,
        make_time(p.hour as f64, p.minute as f64, p.second as f64, p.ms as f64),
    );
    match p.offset_s {
        None => {
            // V8 rejects local times more than 10 days beyond the range.
            if t.abs() > 8.64e15 + 864e6 {
                return f64::NAN;
            }
            time_clip(utc(t))
        }
        Some(off) => time_clip(t - off as f64 * MS_PER_SECOND),
    }
}

fn parse_date(s: &JsStr) -> f64 {
    parse_units(s.units())
}

// ---------------------------------------------------------------------------
// Constructor and prototype

/// thisTimeValue ([§21.4.4](https://tc39.es/ecma262/#thistimevalue)).
fn this_time(vm: &mut Vm, v: &Value) -> JsResult<f64> {
    if let Value::Object(o) = v
        && let ObjectKind::Date(t) = vm.obj_for_kind(*o).kind
    {
        return Ok(t);
    }
    Err(vm.type_error("this is not a Date object."))
}

fn set_time(vm: &mut Vm, v: &Value, t: f64) {
    if let Value::Object(o) = v
        && let ObjectKind::Date(d) = &mut vm.obj_mut(*o).kind
    {
        *d = t;
    }
}

fn str_val(s: String) -> Value {
    Value::String(JsStr::from(s))
}

/// Date ( ...values ) ([§21.4.2.1](https://tc39.es/ecma262/#sec-date)).
fn date_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Ok(str_val(to_date_string(now())));
    };
    let tv = match c.args.len() {
        0 => now(),
        1 => {
            let value = c.arg(0);
            let tv = if let Value::Object(o) = &value
                && let ObjectKind::Date(t) = vm.obj_for_kind(*o).kind
            {
                t
            } else {
                let v = vm.to_primitive(&value, Hint::Default)?;
                if let Value::String(s) = &v {
                    parse_date(s)
                } else {
                    vm.to_number(&v)?
                }
            };
            time_clip(tv)
        }
        _ => {
            let mut n = [f64::NAN, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
            for (i, a) in c.args.iter().take(7).enumerate() {
                n[i] = vm.to_number(a)?;
            }
            let yr = make_full_year(n[0]);
            let fd = make_date(make_day(yr, n[1], n[2]), make_time(n[3], n[4], n[5], n[6]));
            time_clip(utc(fd))
        }
    };
    let p = vm.get_prototype_from_constructor(nt, |i| i.date_prototype)?;
    Ok(Value::Object(
        vm.new_object_with(Some(p), ObjectKind::Date(tv)),
    ))
}

pub(crate) fn init(vm: &mut Vm) {
    let proto = vm.new_object();
    vm.intrinsics_mut().date_prototype = proto;
    let ctor = make_ctor(vm, "Date", 7, date_ctor, proto);

    vm.define_method(ctor, "now", 0, |_, _| {
        let t = now();
        // Benchmarks time their iterations with `Date.now()`: lines them
        // up with the engine's events (`OXJS_EVENT_LOG`).
        if oxide_js_vm::evlog::enabled() {
            oxide_js_vm::evlog::event("date_now", format_args!("value={t}"));
        }
        Ok(Value::Number(t))
    });
    vm.define_method(ctor, "parse", 1, |vm, c| {
        let s = vm.to_string(&c.arg(0))?;
        Ok(Value::Number(parse_date(&s)))
    });
    vm.define_method(ctor, "UTC", 7, |vm, c| {
        let mut n = [f64::NAN, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
        for (i, a) in c.args.iter().take(7).enumerate() {
            n[i] = vm.to_number(a)?;
        }
        let yr = make_full_year(n[0]);
        Ok(Value::Number(time_clip(make_date(
            make_day(yr, n[1], n[2]),
            make_time(n[3], n[4], n[5], n[6]),
        ))))
    });

    macro_rules! getter {
        ($local:literal, $utc:literal => $f:expr) => {
            vm.define_method(proto, $local, 0, |vm, c| {
                let t = this_time(vm, &c.this)?;
                if t.is_nan() {
                    return Ok(Value::Number(f64::NAN));
                }
                let g: fn(&Fields) -> f64 = $f;
                Ok(Value::Number(g(&fields(local_time(t)))))
            });
            vm.define_method(proto, $utc, 0, |vm, c| {
                let t = this_time(vm, &c.this)?;
                if t.is_nan() {
                    return Ok(Value::Number(f64::NAN));
                }
                let g: fn(&Fields) -> f64 = $f;
                Ok(Value::Number(g(&fields(t))))
            });
        };
    }
    getter!("getDate", "getUTCDate" => |f| f.date as f64);
    getter!("getDay", "getUTCDay" => |f| f.weekday as f64);
    getter!("getFullYear", "getUTCFullYear" => |f| f.year as f64);
    getter!("getHours", "getUTCHours" => |f| f.hour as f64);
    getter!("getMilliseconds", "getUTCMilliseconds" => |f| f.ms as f64);
    getter!("getMinutes", "getUTCMinutes" => |f| f.minute as f64);
    getter!("getMonth", "getUTCMonth" => |f| f.month as f64);
    getter!("getSeconds", "getUTCSeconds" => |f| f.second as f64);
    vm.define_method(proto, "getTime", 0, |vm, c| {
        Ok(Value::Number(this_time(vm, &c.this)?))
    });
    vm.define_method(proto, "valueOf", 0, |vm, c| {
        Ok(Value::Number(this_time(vm, &c.this)?))
    });
    vm.define_method(proto, "getTimezoneOffset", 0, |vm, c| {
        let t = this_time(vm, &c.this)?;
        if t.is_nan() {
            return Ok(Value::Number(f64::NAN));
        }
        Ok(Value::Number((t - local_time(t)) / MS_PER_MINUTE))
    });
    vm.define_method(proto, "getYear", 0, |vm, c| {
        let t = this_time(vm, &c.this)?;
        if t.is_nan() {
            return Ok(Value::Number(f64::NAN));
        }
        Ok(Value::Number(fields(local_time(t)).year as f64 - 1900.0))
    });

    macro_rules! setter {
        ($local:literal, $utc:literal; $first:expr, $max:expr) => {
            vm.define_method(proto, $local, $max, |vm, c| {
                set_fields(vm, c, $first, $max, true)
            });
            vm.define_method(proto, $utc, $max, |vm, c| {
                set_fields(vm, c, $first, $max, false)
            });
        };
    }
    setter!("setFullYear", "setUTCFullYear"; 0, 3);
    setter!("setMonth", "setUTCMonth"; 1, 2);
    setter!("setDate", "setUTCDate"; 2, 1);
    setter!("setHours", "setUTCHours"; 3, 4);
    setter!("setMinutes", "setUTCMinutes"; 4, 3);
    setter!("setSeconds", "setUTCSeconds"; 5, 2);
    setter!("setMilliseconds", "setUTCMilliseconds"; 6, 1);

    vm.define_method(proto, "setTime", 1, |vm, c| {
        this_time(vm, &c.this)?;
        let t = vm.to_number(&c.arg(0))?;
        let v = time_clip(t);
        set_time(vm, &c.this, v);
        Ok(Value::Number(v))
    });
    // Annex B §B.2.3.2 Date.prototype.setYear.
    vm.define_method(proto, "setYear", 1, |vm, c| {
        let t = this_time(vm, &c.this)?;
        let y = vm.to_number(&c.arg(0))?;
        let t = if t.is_nan() { 0.0 } else { local_time(t) };
        let yyyy = make_full_year(y);
        let f = fields(t);
        let d = make_day(yyyy, f.month as f64, f.date as f64);
        let date = make_date(d, t - (t / MS_PER_DAY).floor() * MS_PER_DAY);
        let v = time_clip(utc(date));
        set_time(vm, &c.this, v);
        Ok(Value::Number(v))
    });

    macro_rules! formatter {
        ($name:literal => $f:expr) => {
            vm.define_method(proto, $name, 0, |vm, c| {
                let t = this_time(vm, &c.this)?;
                if t.is_nan() {
                    return Ok(Value::str("Invalid Date"));
                }
                let g: fn(f64) -> String = $f;
                Ok(str_val(g(t)))
            });
        };
    }
    formatter!("toString" => to_date_string);
    formatter!("toDateString" => |t| date_string(&fields(local_time(t))));
    formatter!("toTimeString" => |t| format!("{}{}", time_string(&fields(local_time(t))), tz_string(t)));
    #[cfg(feature = "intl")]
    {
        macro_rules! locale_formatter {
            ($name:literal, $req:ident, $def:ident) => {
                vm.define_method(proto, $name, 0, |vm, c| {
                    use crate::intl::datetimeformat::{Defaults, Required, date_to_locale_string};
                    let t = this_time(vm, &c.this)?;
                    date_to_locale_string(
                        vm,
                        t,
                        &c.arg(0),
                        &c.arg(1),
                        Required::$req,
                        Defaults::$def,
                    )
                });
            };
        }
        locale_formatter!("toLocaleString", Any, All);
        locale_formatter!("toLocaleDateString", Date, Date);
        locale_formatter!("toLocaleTimeString", Time, Time);
    }
    #[cfg(not(feature = "intl"))]
    for (name, target) in [
        ("toLocaleString", "toString"),
        ("toLocaleDateString", "toDateString"),
        ("toLocaleTimeString", "toTimeString"),
    ] {
        crate::util::define_locale_fallback(vm, proto, name, target);
    }
    let utc_fn = vm.define_method(proto, "toUTCString", 0, |vm, c| {
        let t = this_time(vm, &c.this)?;
        Ok(str_val(utc_string(t)))
    });
    vm.define_value(proto, "toGMTString", Value::Object(utc_fn), attrs::WC);
    vm.define_method(proto, "toISOString", 0, |vm, c| {
        let t = this_time(vm, &c.this)?;
        if !t.is_finite() {
            return Err(vm.range_error("Invalid time value"));
        }
        Ok(str_val(iso_string(t)))
    });
    vm.define_method(proto, "toJSON", 1, |vm, c| {
        let o = vm.to_object(&c.this)?;
        let ov = Value::Object(o);
        let tv = vm.to_primitive(&ov, Hint::Number)?;
        if let Value::Number(n) = tv
            && !n.is_finite()
        {
            return Ok(Value::Null);
        }
        crate::util::invoke(vm, &ov, "toISOString", &[])
    });
    let key = PropertyKey::Symbol(vm.symbols.to_primitive.clone());
    let tp = vm.new_native(key.clone(), 1, to_primitive, false);
    vm.define_value(proto, key, Value::Object(tp), attrs::CONFIGURABLE);
}

/// Shared implementation of the setters (§21.4.4.20–28): replaces the
/// fields `first .. first + max` (year, month, date, hours, minutes,
/// seconds, ms) with the coerced arguments.
fn set_fields(
    vm: &mut Vm,
    c: &CallCtx<'_>,
    first: usize,
    max: usize,
    local: bool,
) -> JsResult<Value> {
    let t = this_time(vm, &c.this)?;
    let mut vals = [f64::NAN; 4];
    vals[0] = vm.to_number(&c.arg(0))?;
    let n = c.args.len().clamp(1, max);
    for (i, v) in vals.iter_mut().enumerate().take(n).skip(1) {
        *v = vm.to_number(&c.arg(i))?;
    }
    let t = if t.is_nan() {
        if first != 0 {
            return Ok(Value::Number(f64::NAN));
        }
        // setFullYear on an invalid date starts from +0 (local time).
        0.0
    } else if local {
        local_time(t)
    } else {
        t
    };
    let f = fields(t);
    let mut parts = [
        f.year as f64,
        f.month as f64,
        f.date as f64,
        f.hour as f64,
        f.minute as f64,
        f.second as f64,
        f.ms as f64,
    ];
    parts[first..first + n].copy_from_slice(&vals[..n]);
    let nd = make_date(
        make_day(parts[0], parts[1], parts[2]),
        make_time(parts[3], parts[4], parts[5], parts[6]),
    );
    let u = time_clip(if local { utc(nd) } else { nd });
    set_time(vm, &c.this, u);
    Ok(Value::Number(u))
}

/// Date.prototype [ @@toPrimitive ] ( hint ) ([§21.4.4.45](https://tc39.es/ecma262/#sec-date.prototype-%symbol.toprimitive%)).
fn to_primitive(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(o) = c.this else {
        return Err(vm.type_error("Date.prototype[Symbol.toPrimitive] called on non-object"));
    };
    let hint = match c.arg(0) {
        Value::String(s) if s.eq_str("string") || s.eq_str("default") => Hint::String,
        Value::String(s) if s.eq_str("number") => Hint::Number,
        _ => return Err(vm.type_error("Invalid hint")),
    };
    vm.ordinary_to_primitive(o, hint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::date_parse::{Parsed, parse};

    fn units(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn parse_str(s: &str) -> f64 {
        parse_units(&units(s))
    }

    /// Date.UTC(y, m, d, h, mi, s, ms).
    fn utc_ms(y: i64, m: i64, d: i64, h: i64, mi: i64, sec: i64, ms: i64) -> f64 {
        make_date(
            make_day(y as f64, m as f64, d as f64),
            make_time(h as f64, mi as f64, sec as f64, ms as f64),
        )
    }

    #[test]
    fn legacy_formats() {
        // (input, y, m (0-based), d, h, mi, s, ms, offset seconds or None = local)
        type Row = (&'static str, i64, i64, i64, i64, i64, i64, i64, Option<i64>);
        let rows: &[Row] = &[
            // Twitter API `created_at` (x.com).
            (
                "Sun Dec 08 12:00:00 +0000 2026",
                2026,
                11,
                8,
                12,
                0,
                0,
                0,
                Some(0),
            ),
            (
                "Tue Dec 08 07:00:00 -0500 2026",
                2026,
                11,
                8,
                7,
                0,
                0,
                0,
                Some(-18000),
            ),
            ("2026/12/08 12:00", 2026, 11, 8, 12, 0, 0, 0, None),
            ("2026/12/08", 2026, 11, 8, 0, 0, 0, 0, None),
            ("12/08/2026", 2026, 11, 8, 0, 0, 0, 0, None),
            ("12/08/26", 2026, 11, 8, 0, 0, 0, 0, None),
            ("12/08/76", 1976, 11, 8, 0, 0, 0, 0, None),
            ("12-08-2026", 2026, 11, 8, 0, 0, 0, 0, None),
            ("2026-12-08 12:00:00", 2026, 11, 8, 12, 0, 0, 0, None),
            ("2026-12-08 12:00:00.5", 2026, 11, 8, 12, 0, 0, 500, None),
            (
                "2026-12-08 12:00:00 +05:30",
                2026,
                11,
                8,
                12,
                0,
                0,
                0,
                Some(19800),
            ),
            ("2026-12-08 12:00:00Z", 2026, 11, 8, 12, 0, 0, 0, Some(0)),
            (
                "2026-12-08T12:00:00.123+0530",
                2026,
                11,
                8,
                12,
                0,
                0,
                123,
                Some(19800),
            ),
            (
                "2026-12-08T12:00:00.123456Z",
                2026,
                11,
                8,
                12,
                0,
                0,
                123,
                Some(0),
            ),
            ("2026-02-30", 2026, 1, 30, 0, 0, 0, 0, Some(0)),
            ("2026-12-8", 2026, 11, 8, 0, 0, 0, 0, None),
            ("December 8, 2026", 2026, 11, 8, 0, 0, 0, 0, None),
            ("Dec 8, 2026 3:45 PM", 2026, 11, 8, 15, 45, 0, 0, None),
            ("Dec 8, 2026 12:30 AM", 2026, 11, 8, 0, 30, 0, 0, None),
            ("Dec 8, 2026 12:30 pm", 2026, 11, 8, 12, 30, 0, 0, None),
            ("Dec 8", 2001, 11, 8, 0, 0, 0, 0, None),
            ("2026 Dec 8", 2026, 11, 8, 0, 0, 0, 0, None),
            ("08-Dec-2026", 2026, 11, 8, 0, 0, 0, 0, None),
            (
                "8 December 2026 10:00 EST",
                2026,
                11,
                8,
                10,
                0,
                0,
                0,
                Some(-18000),
            ),
            (
                "8 Dec 2026 10:00 PDT",
                2026,
                11,
                8,
                10,
                0,
                0,
                0,
                Some(-25200),
            ),
            (
                "8 Dec 2026 10:00 cst",
                2026,
                11,
                8,
                10,
                0,
                0,
                0,
                Some(-21600),
            ),
            ("Dec 8 2026 12:00 UT", 2026, 11, 8, 12, 0, 0, 0, Some(0)),
            (
                "Dec 8 2026 12:00 UTC+1",
                2026,
                11,
                8,
                12,
                0,
                0,
                0,
                Some(3600),
            ),
            ("Dec 8 2026 12:00 Z", 2026, 11, 8, 12, 0, 0, 0, Some(0)),
            (
                "Mon, 08 Dec 2026 12:00:00 GMT",
                2026,
                11,
                8,
                12,
                0,
                0,
                0,
                Some(0),
            ),
            (
                "Thu, 01 Jan 1970 00:00:00 GMT+0100",
                1970,
                0,
                1,
                0,
                0,
                0,
                0,
                Some(3600),
            ),
            (
                "Tue Dec 08 2026 12:00:00 GMT-0500 (Eastern Standard Time)",
                2026,
                11,
                8,
                12,
                0,
                0,
                0,
                Some(-18000),
            ),
            (
                "(comment) Dec 8 2026 (more (nested))",
                2026,
                11,
                8,
                0,
                0,
                0,
                0,
                None,
            ),
            ("12:00:00 12/08/2026", 2026, 11, 8, 12, 0, 0, 0, None),
            ("  2026-12-08", 2026, 11, 8, 0, 0, 0, 0, None),
        ];
        for &(s, y, m, d, h, mi, sec, ms, off) in rows {
            let want = Parsed {
                year: y,
                month: m,
                day: d,
                hour: h,
                minute: mi,
                second: sec,
                ms,
                offset_s: off,
            };
            assert_eq!(parse(&units(s)), Some(want), "{s}");
        }
    }

    #[test]
    fn legacy_rejects() {
        for s in [
            "",
            "foo",
            "   ",
            "2026-13-45",
            "Dec 32 2026",
            "13/08/2026",
            "Dec 8 2026 foo",
            "Dec 8 2026 3 PM",
            "12/08/2026 25:00",
            "12/08/2026 13:00 PM",
            "1/2/3/4",
            "Dec 8 2026 12:00 +",
            "Dec 8 2026)",
            "2026-12-08T25:00",
            "2026-12-08T12:00 GMT",
            "-000000-01-01T00:00:00Z",
            "Dec8 2026x",
        ] {
            assert_eq!(parse(&units(s)), None, "{s:?}");
        }
    }

    #[test]
    fn legacy_epoch() {
        crate::tz::set_default_time_zone(Some("UTC"));
        assert_eq!(
            parse_str("Sun Dec 08 12:00:00 +0000 2026"),
            1_796_731_200_000.0
        );
        assert_eq!(
            parse_str("Tue Dec 08 12:00:00 -0500 2026"),
            1_796_749_200_000.0
        );
        assert_eq!(parse_str("Dec 8 2026 07:00 EST"), 1_796_731_200_000.0);
        // Local-time forms match `new Date(y, m, d, ...)`.
        for (s, t) in [
            ("2026/12/08 12:00", utc_ms(2026, 11, 8, 12, 0, 0, 0)),
            ("12/08/2026", utc_ms(2026, 11, 8, 0, 0, 0, 0)),
            ("2026-12-08 12:00:00", utc_ms(2026, 11, 8, 12, 0, 0, 0)),
            ("December 8, 2026", utc_ms(2026, 11, 8, 0, 0, 0, 0)),
        ] {
            assert_eq!(parse_str(s), time_clip(utc(t)), "{s}");
        }
        assert_eq!(parse_str("2026-02-30"), utc_ms(2026, 2, 2, 0, 0, 0, 0));
        assert!(parse_str("Dec 32 2026").is_nan());
        assert!(parse_str("275761/01/01").is_nan());
        assert!(parse_str("x\u{e9}").is_nan());
        assert!(parse_str("Dec 8 2026 \u{e9}t\u{e9}").is_nan());
        assert_eq!(parse_str("1970-01-01T00:00:00.000Z"), 0.0);
    }

    #[test]
    fn calendar() {
        crate::tz::set_default_time_zone(Some("UTC"));
        assert_eq!(days_from_civil(1970.0, 1.0), 0.0);
        assert_eq!(civil_from_days(0), (1970, 0, 1));
        assert_eq!(iso_string(-8.64e15), "-271821-04-20T00:00:00.000Z");
        assert_eq!(iso_string(8.64e15), "+275760-09-13T00:00:00.000Z");
        assert_eq!(
            to_date_string(0.0),
            "Thu Jan 01 1970 00:00:00 GMT+0000 (Coordinated Universal Time)"
        );
        assert_eq!(parse_iso("1970-01-01T00:00:00.000Z"), Some(0.0));
        assert_eq!(parse_str(&to_date_string(0.0)), 0.0);
        assert_eq!(parse_str(&utc_string(1e12)), 1e12);
    }
}
