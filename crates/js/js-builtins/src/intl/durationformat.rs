//! `Intl.DurationFormat` (ECMA-402 §1.x, Intl.DurationFormat proposal):
//! implemented per spec on top of [`super::numberformat`] (unit style) and
//! [`super::listformat`] (unit lists).

use oxide_js_vm::{CallCtx, HostClass, JsResult, ObjRef, Value, Vm};

use super::decimal::from_string;
use super::listformat::ListFormatData;
use super::numberformat::{self, FmtPart};
use super::{
    canonicalize_locale_list, get_number_option, get_options_object, get_raw, get_string_option,
    get_type_option, is_numbering_system, make_service, put, put_str, resolve_locale, this_data,
};

pub(crate) static CLASS: HostClass = HostClass {
    name: "Intl.DurationFormat",
    parent: None,
    exotic: None,
};

const PROTO: &str = "Intl.DurationFormat.prototype";

const UNITS: [&str; 10] = [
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

/// The resolved state of a duration format.
#[derive(Debug)]
pub(crate) struct DurationFormatData {
    locale: String,
    data_locale: icu_locale::Locale,
    numbering_system: String,
    style: String,
    /// `(style, display)` per unit.
    units: Vec<(String, String)>,
    fractional_digits: Option<u8>,
}

pub(super) fn init(vm: &mut Vm, intl: ObjRef) {
    let (_c, proto) = make_service(vm, intl, "DurationFormat", 0, construct, PROTO);
    vm.define_method(proto, "format", 1, |vm, c| {
        let d = this_data::<DurationFormatData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.DurationFormat.prototype.format",
        )?;
        let rec = to_duration_record(vm, &c.arg(0))?;
        let parts = partition(vm, &d, &rec)?;
        let s: String = parts.iter().map(|(_, v, _)| v.as_str()).collect();
        Ok(Value::str(&s))
    });
    vm.define_method(proto, "formatToParts", 1, |vm, c| {
        let d = this_data::<DurationFormatData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.DurationFormat.prototype.formatToParts",
        )?;
        let rec = to_duration_record(vm, &c.arg(0))?;
        let parts = partition(vm, &d, &rec)?;
        let mut vals = Vec::new();
        for (t, v, unit) in parts {
            let o = vm.new_object();
            put_str(vm, o, "type", t);
            put_str(vm, o, "value", &v);
            if let Some(u) = unit {
                put_str(vm, o, "unit", u);
            }
            vals.push(Value::Object(o));
        }
        Ok(Value::Object(vm.new_array(vals)))
    });
    vm.define_method(proto, "resolvedOptions", 0, |vm, c| {
        let d = this_data::<DurationFormatData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.DurationFormat.prototype.resolvedOptions",
        )?;
        let o = vm.new_object();
        put_str(vm, o, "locale", &d.locale);
        put_str(vm, o, "numberingSystem", &d.numbering_system);
        put_str(vm, o, "style", &d.style);
        for (i, u) in UNITS.iter().enumerate() {
            let (st, disp) = &d.units[i];
            let st = if st == "fractional" { "numeric" } else { st };
            put_str(vm, o, u, st);
            put_str(vm, o, &format!("{u}Display"), disp);
        }
        if let Some(f) = d.fractional_digits {
            put(vm, o, "fractionalDigits", Value::Number(f64::from(f)));
        }
        Ok(Value::Object(o))
    });
}

fn key_data(key: &str, loc: &icu_locale::Locale) -> Vec<String> {
    if key == "nu" {
        let mut v = vec![super::default_numbering_system(loc).to_string()];
        for (n, _) in super::NUMBERING_SYSTEMS {
            if *n != v[0] {
                v.push(n.to_string());
            }
        }
        v
    } else {
        Vec::new()
    }
}

fn construct(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Constructor Intl.DurationFormat requires 'new'"));
    };
    let proto = vm.get_prototype_from_constructor_named(nt, PROTO)?;
    let d = new_data(vm, &c.arg(0), &c.arg(1))?;
    let o = super::alloc_with_proto(vm, proto, &CLASS, d);
    Ok(Value::Object(o))
}

fn new_data(vm: &mut Vm, locales: &Value, options: &Value) -> JsResult<DurationFormatData> {
    let requested = canonicalize_locale_list(vm, locales)?;
    let opts = get_options_object(vm, options)?;
    get_string_option(
        vm,
        opts,
        "localeMatcher",
        &["lookup", "best fit"],
        Some("best fit"),
    )?;
    let nu = get_type_option(vm, opts, "numberingSystem")?;
    let nu = nu.filter(|n| is_numbering_system(n));
    let r = resolve_locale(&requested, &["nu"], &[nu], key_data);
    let numbering_system = r.value(0).unwrap_or("latn").to_string();
    let style = get_string_option(
        vm,
        opts,
        "style",
        &["long", "short", "narrow", "digital"],
        Some("short"),
    )?
    .unwrap_or_default();
    let mut units = Vec::new();
    let mut prev_style = String::new();
    for u in UNITS {
        let (list, digital_base): (&[&str], &str) = match u {
            "years" | "months" | "weeks" | "days" => (&["long", "short", "narrow"], "short"),
            "hours" | "minutes" | "seconds" => (
                &["long", "short", "narrow", "numeric", "2-digit"],
                "numeric",
            ),
            _ => (&["long", "short", "narrow", "numeric"], "numeric"),
        };
        let (st, disp) = unit_options(vm, opts, u, &style, list, digital_base, &prev_style)?;
        prev_style = st.clone();
        units.push((st, disp));
    }
    let fractional_digits =
        get_number_option(vm, opts, "fractionalDigits", 0.0, 9.0, None)?.map(|f| f as u8);
    Ok(DurationFormatData {
        locale: r.locale,
        data_locale: r.data_locale,
        numbering_system,
        style,
        units,
        fractional_digits,
    })
}

/// GetDurationUnitOptions.
fn unit_options(
    vm: &mut Vm,
    opts: Option<ObjRef>,
    unit: &str,
    base: &str,
    list: &[&str],
    digital_base: &str,
    prev: &str,
) -> JsResult<(String, String)> {
    let style = get_string_option(vm, opts, unit, list, None)?;
    let mut display_default = "always";
    let mut style = match style {
        Some(s) => s,
        None => {
            if base == "digital" {
                if !matches!(unit, "hours" | "minutes" | "seconds") {
                    display_default = "auto";
                }
                digital_base.to_string()
            } else if matches!(prev, "fractional" | "numeric" | "2-digit") {
                if !matches!(unit, "minutes" | "seconds") {
                    display_default = "auto";
                }
                "numeric".to_string()
            } else {
                display_default = "auto";
                base.to_string()
            }
        }
    };
    if style == "numeric" && matches!(unit, "milliseconds" | "microseconds" | "nanoseconds") {
        style = "fractional".to_string();
        display_default = "auto";
    }
    let display = get_string_option(
        vm,
        opts,
        &format!("{unit}Display"),
        &["auto", "always"],
        Some(display_default),
    )?
    .unwrap_or_default();
    if display == "always" && style == "fractional" {
        return Err(vm.range_error(&format!(
            "{unit}Display cannot be \"always\" with a fractional style"
        )));
    }
    if prev == "fractional" && style != "fractional" {
        return Err(vm.range_error(&format!("invalid {unit} style after a fractional unit")));
    }
    if matches!(prev, "numeric" | "2-digit") {
        if !matches!(style.as_str(), "fractional" | "numeric" | "2-digit") {
            return Err(vm.range_error(&format!("invalid {unit} style after a numeric unit")));
        }
        if matches!(unit, "minutes" | "seconds") {
            style = "2-digit".to_string();
        }
    }
    Ok((style, display))
}

/// `Temporal.Duration.prototype.toLocaleString`.
pub(crate) fn duration_to_locale_string(
    vm: &mut Vm,
    rec: [f64; 10],
    locales: &Value,
    options: &Value,
) -> JsResult<Value> {
    let df = new_data(vm, locales, options)?;
    let rec = validate(vm, rec)?;
    let parts = partition(vm, &df, &rec)?;
    let s: String = parts.iter().map(|(_, v, _)| v.as_str()).collect();
    Ok(Value::str(&s))
}

/// A duration record: the ten unit values.
type DurationRecord = [f64; 10];

/// ToDurationRecord (with IsValidDuration).
fn to_duration_record(vm: &mut Vm, v: &Value) -> JsResult<DurationRecord> {
    let obj = match v {
        Value::String(s) => {
            let text = s.to_rust_string();
            let Ok(d) = text.parse::<temporal_rs::Duration>() else {
                return Err(vm.range_error(&format!("Invalid duration string: {text}")));
            };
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
            return validate(vm, rec);
        }
        Value::Object(o) => {
            if let Some(d) = crate::temporal::get_duration(vm, v) {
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
                return validate(vm, rec);
            }
            *o
        }
        _ => return Err(vm.type_error("Invalid duration value")),
    };
    // Fields are read in alphabetical order.
    let order = [
        ("days", 3),
        ("hours", 4),
        ("microseconds", 8),
        ("milliseconds", 7),
        ("minutes", 5),
        ("months", 1),
        ("nanoseconds", 9),
        ("seconds", 6),
        ("weeks", 2),
        ("years", 0),
    ];
    let mut rec = [0.0; 10];
    let mut any = false;
    for (name, i) in order {
        let x = get_raw(vm, Some(obj), name)?;
        if x.is_undefined() {
            continue;
        }
        any = true;
        let n = vm.to_number(&x)?;
        if !n.is_finite() || n.trunc() != n {
            return Err(vm.range_error(&format!("{name} must be an integer")));
        }
        rec[i] = n + 0.0;
    }
    if !any {
        return Err(vm.type_error("Duration object has no duration fields"));
    }
    validate(vm, rec)
}

fn validate(vm: &mut Vm, rec: DurationRecord) -> JsResult<DurationRecord> {
    let mut sign = 0.0;
    for v in rec {
        if !v.is_finite() {
            return Err(vm.range_error("Invalid duration"));
        }
        if v != 0.0 {
            let s = v.signum();
            if sign != 0.0 && s != sign {
                return Err(vm.range_error("Duration fields must have the same sign"));
            }
            sign = s;
        }
    }
    if rec[0].abs() >= 4_294_967_296.0
        || rec[1].abs() >= 4_294_967_296.0
        || rec[2].abs() >= 4_294_967_296.0
    {
        return Err(vm.range_error("Invalid duration"));
    }
    // |normalized seconds| < 2^53, computed exactly in nanoseconds.
    let big = |v: f64| -> i128 {
        if v.abs() < 1e30 {
            v as i128
        } else {
            i128::MAX / 4
        }
    };
    let ns = big(rec[3])
        .saturating_mul(86_400_000_000_000)
        .saturating_add(big(rec[4]).saturating_mul(3_600_000_000_000))
        .saturating_add(big(rec[5]).saturating_mul(60_000_000_000))
        .saturating_add(big(rec[6]).saturating_mul(1_000_000_000))
        .saturating_add(big(rec[7]).saturating_mul(1_000_000))
        .saturating_add(big(rec[8]).saturating_mul(1000))
        .saturating_add(big(rec[9]));
    if ns.abs() >= 9_007_199_254_740_992i128 * 1_000_000_000 {
        return Err(vm.range_error("Invalid duration"));
    }
    Ok(rec)
}

/// Combines seconds and sub-seconds into a decimal string with `exponent`
/// fractional digits (DurationToFractional).
fn to_fractional(rec: &DurationRecord, exponent: u32) -> String {
    let ns: i128 = rec[9] as i128
        + if exponent >= 3 {
            rec[8] as i128 * 1000
        } else {
            0
        }
        + if exponent >= 6 {
            rec[7] as i128 * 1_000_000
        } else {
            0
        }
        + if exponent >= 9 {
            rec[6] as i128 * 1_000_000_000
        } else {
            0
        };
    let e = 10i128.pow(exponent);
    let q = ns / e;
    let r = (ns % e).abs();
    let mut rs = format!("{r:0width$}", width = exponent as usize);
    while rs.ends_with('0') {
        rs.pop();
    }
    let neg = ns < 0 && q == 0;
    if rs.is_empty() {
        format!("{}{q}", if neg { "-" } else { "" })
    } else {
        format!("{}{q}.{rs}", if neg { "-" } else { "" })
    }
}

/// PartitionDurationFormatPattern.
fn partition(
    vm: &mut Vm,
    d: &DurationFormatData,
    rec: &DurationRecord,
) -> JsResult<Vec<(&'static str, String, Option<&'static str>)>> {
    let mut result: Vec<Vec<(&'static str, String, Option<&'static str>)>> = Vec::new();
    let mut need_separator = false;
    let mut display_negative = true;
    let negative = rec.iter().any(|v| *v < 0.0);
    for (i, unit) in UNITS.iter().enumerate() {
        let (style, display) = &d.units[i];
        let nf_unit: &'static str = &unit[..unit.len() - 1];
        let mut value = rec[i].to_string();
        if rec[i] == 0.0 {
            value = "0".to_string();
        }
        let o = vm.new_object();
        let mut done = false;
        if matches!(*unit, "seconds" | "milliseconds" | "microseconds") {
            let next = &d.units[i + 1].0;
            if next == "fractional" {
                let exp = match *unit {
                    "seconds" => 9,
                    "milliseconds" => 6,
                    _ => 3,
                };
                value = to_fractional(rec, exp);
                let fd = d.fractional_digits;
                put(
                    vm,
                    o,
                    "maximumFractionDigits",
                    Value::Number(f64::from(fd.unwrap_or(9))),
                );
                put(
                    vm,
                    o,
                    "minimumFractionDigits",
                    Value::Number(f64::from(fd.unwrap_or(0))),
                );
                put_str(vm, o, "roundingMode", "trunc");
                done = true;
            }
        }
        let mut display_required = false;
        if *unit == "minutes" && need_separator {
            display_required = d.units[6].1 == "always"
                || rec[6] != 0.0
                || rec[7] != 0.0
                || rec[8] != 0.0
                || rec[9] != 0.0;
        }
        let is_zero = from_string(&value).to_f64() == 0.0;
        if !is_zero || display != "auto" || display_required {
            if display_negative {
                display_negative = false;
                if is_zero && negative {
                    value = format!("-{}", value.trim_start_matches('-'));
                }
            } else {
                put_str(vm, o, "signDisplay", "never");
            }
            put_str(vm, o, "numberingSystem", &d.numbering_system);
            if style == "2-digit" {
                put(vm, o, "minimumIntegerDigits", Value::Number(2.0));
            }
            if style != "numeric" && style != "2-digit" && style != "fractional" {
                put_str(vm, o, "style", "unit");
                put_str(vm, o, "unit", nf_unit);
                put_str(vm, o, "unitDisplay", style);
            } else {
                put(vm, o, "useGrouping", Value::Bool(false));
            }
            let loc = Value::str(&d.locale);
            let nf = numberformat::create(vm, &loc, &Value::Object(o))?;
            let parts: Vec<FmtPart> = nf.format_parts(&from_string(&value));
            let mut list = if need_separator {
                let mut l = result.pop().unwrap_or_default();
                l.push(("literal", ":".to_string(), None));
                l
            } else {
                Vec::new()
            };
            for (t, v) in parts {
                list.push((t, v, Some(nf_unit)));
            }
            if !need_separator && (style == "2-digit" || style == "numeric") {
                need_separator = true;
            }
            result.push(list);
        }
        if done {
            break;
        }
    }
    let list_style = if d.style == "digital" {
        "short"
    } else {
        &d.style
    };
    let lf = ListFormatData::new(String::new(), &d.data_locale, "unit", list_style);
    let strings: Vec<String> = result
        .iter()
        .map(|p| p.iter().map(|(_, v, _)| v.as_str()).collect())
        .collect();
    let mut out = Vec::new();
    let mut it = result.into_iter();
    for (el, s) in lf.parts(&strings) {
        if el {
            if let Some(p) = it.next() {
                out.extend(p);
            }
        } else {
            out.push(("literal", s, None));
        }
    }
    Ok(out)
}
