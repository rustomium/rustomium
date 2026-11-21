//! `Intl.RelativeTimeFormat` (ECMA-402 §17).

use icu_experimental::relativetime::options::{Numeric, RelativeTimeFormatterOptions};
use icu_experimental::relativetime::{RelativeTimeFormatter, RelativeTimeFormatterPreferences};
use oxide_js_vm::{CallCtx, HostClass, JsResult, ObjRef, Value, Vm};

use super::decimal::{DigitOptions, MathValue, from_f64, round_decimal};
use super::numberformat::{FmtPart, join_parts, locale_with_nu, writeable_parts};
use super::{
    alloc_intl, canonicalize_locale_list, coerce_options_to_object, get_string_option,
    get_type_option, is_numbering_system, make_service, put_str, resolve_locale, this_data,
};

pub(crate) static CLASS: HostClass = HostClass {
    name: "Intl.RelativeTimeFormat",
    parent: None,
    exotic: None,
};

const PROTO: &str = "Intl.RelativeTimeFormat.prototype";

const UNITS: [&str; 8] = [
    "second", "minute", "hour", "day", "week", "month", "quarter", "year",
];

/// The resolved state of a relative time format.
#[derive(Debug)]
pub(crate) struct RelativeTimeFormatData {
    locale: String,
    style: String,
    numeric: String,
    numbering_system: String,
    data_locale: icu_locale::Locale,
}

impl RelativeTimeFormatData {
    fn formatter(&self, unit: &str) -> Option<RelativeTimeFormatter> {
        let loc = locale_with_nu(&self.data_locale, &self.numbering_system);
        let prefs: RelativeTimeFormatterPreferences = (&loc).into();
        let mut o = RelativeTimeFormatterOptions::default();
        o.numeric = Some(if self.numeric == "auto" {
            Numeric::Auto
        } else {
            Numeric::Always
        });
        macro_rules! pick {
            ($($u:literal => $l:ident, $s:ident, $n:ident);*) => {
                match unit {
                    $($u => match self.style.as_str() {
                        "short" => RelativeTimeFormatter::$s(prefs, o),
                        "narrow" => RelativeTimeFormatter::$n(prefs, o),
                        _ => RelativeTimeFormatter::$l(prefs, o),
                    },)*
                    _ => return None,
                }
            };
        }
        pick!(
            "second" => try_new_long_second, try_new_short_second, try_new_narrow_second;
            "minute" => try_new_long_minute, try_new_short_minute, try_new_narrow_minute;
            "hour" => try_new_long_hour, try_new_short_hour, try_new_narrow_hour;
            "day" => try_new_long_day, try_new_short_day, try_new_narrow_day;
            "week" => try_new_long_week, try_new_short_week, try_new_narrow_week;
            "month" => try_new_long_month, try_new_short_month, try_new_narrow_month;
            "quarter" => try_new_long_quarter, try_new_short_quarter, try_new_narrow_quarter;
            "year" => try_new_long_year, try_new_short_year, try_new_narrow_year
        )
        .ok()
    }

    /// PartitionRelativeTimePattern (§17.5.2).
    fn parts(&self, vm: &mut Vm, value: &Value, unit: &Value) -> JsResult<(Vec<FmtPart>, String)> {
        let v = vm.to_number(value)?;
        let u = vm.to_string(unit)?.to_rust_string();
        if !v.is_finite() {
            return Err(vm.range_error("Invalid value for relative time"));
        }
        let singular = u.strip_suffix('s').unwrap_or(&u);
        if !UNITS.contains(&singular) {
            return Err(vm.range_error(&format!("Invalid unit argument for format() '{u}'")));
        }
        let unit = singular.to_string();
        let MathValue::Finite(d) = from_f64(v) else {
            return Err(vm.range_error("Invalid value for relative time"));
        };
        let mut r = round_decimal(&DigitOptions::default(), &d);
        if self.numeric == "auto" && r.absolute.is_zero() {
            // "now" / "today" are used for both zeros.
            r.sign = fixed_decimal::Sign::None;
        }
        let Some(f) = self.formatter(&unit) else {
            return Ok((vec![("integer", r.to_string())], unit));
        };
        let parts = writeable_parts(&f.format(r), |t| t);
        Ok((parts, unit))
    }
}

pub(super) fn init(vm: &mut Vm, intl: ObjRef) {
    let (_c, proto) = make_service(vm, intl, "RelativeTimeFormat", 0, construct, PROTO);
    vm.define_method(proto, "format", 2, |vm, c| {
        let d = this_data::<RelativeTimeFormatData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.RelativeTimeFormat.prototype.format",
        )?;
        let (parts, _) = d.parts(vm, &c.arg(0), &c.arg(1))?;
        Ok(Value::str(&join_parts(&parts)))
    });
    vm.define_method(proto, "formatToParts", 2, |vm, c| {
        let d = this_data::<RelativeTimeFormatData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.RelativeTimeFormat.prototype.formatToParts",
        )?;
        let (parts, unit) = d.parts(vm, &c.arg(0), &c.arg(1))?;
        let mut vals = Vec::new();
        for (t, v) in parts {
            let o = vm.new_object();
            put_str(vm, o, "type", t);
            put_str(vm, o, "value", &v);
            if t != "literal" {
                put_str(vm, o, "unit", &unit);
            }
            vals.push(Value::Object(o));
        }
        Ok(Value::Object(vm.new_array(vals)))
    });
    vm.define_method(proto, "resolvedOptions", 0, |vm, c| {
        let d = this_data::<RelativeTimeFormatData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.RelativeTimeFormat.prototype.resolvedOptions",
        )?;
        let o = vm.new_object();
        put_str(vm, o, "locale", &d.locale);
        put_str(vm, o, "style", &d.style);
        put_str(vm, o, "numeric", &d.numeric);
        put_str(vm, o, "numberingSystem", &d.numbering_system);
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
        return Err(vm.type_error("Constructor Intl.RelativeTimeFormat requires 'new'"));
    };
    let requested = canonicalize_locale_list(vm, &c.arg(0))?;
    let opts = coerce_options_to_object(vm, &c.arg(1))?;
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
    let style = get_string_option(
        vm,
        opts,
        "style",
        &["long", "short", "narrow"],
        Some("long"),
    )?
    .unwrap_or_default();
    let numeric = get_string_option(vm, opts, "numeric", &["always", "auto"], Some("always"))?
        .unwrap_or_default();
    let numbering_system = r.value(0).unwrap_or("latn").to_string();
    let d = RelativeTimeFormatData {
        locale: r.locale,
        style,
        numeric,
        numbering_system,
        data_locale: r.data_locale,
    };
    let o = alloc_intl(vm, Some(nt), PROTO, &CLASS, d)?;
    Ok(Value::Object(o))
}
