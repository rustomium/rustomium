//! `Intl.Collator` (ECMA-402 §10) and `String.prototype.localeCompare`.

use std::cmp::Ordering;

use icu_collator::options::{AlternateHandling, CaseLevel, CollatorOptions, Strength};
use icu_collator::{CollatorBorrowed, CollatorPreferences};
use icu_locale::Locale;
use icu_locale::extensions::unicode::{Key, Value as UValue};
use oxide_js_vm::{CallCtx, HostClass, JsResult, ObjRef, Value, Vm};

use super::{
    Resolved, alloc_intl, canonicalize_locale_list, coerce_options_to_object, get_bool_option,
    get_string_option, get_type_option, host_slot, make_service, put, put_str, resolve_locale,
    set_host_slot, this_data,
};

pub(crate) static CLASS: HostClass = HostClass {
    name: "Intl.Collator",
    parent: None,
    exotic: None,
};

const PROTO: &str = "Intl.Collator.prototype";

/// Collation types usable with `-u-co` / the `collation` option.
pub(crate) const COLLATIONS: &[&str] = &[
    "compat", "dict", "emoji", "eor", "phonebk", "pinyin", "stroke", "trad", "unihan", "zhuyin",
];

/// Collations available for `loc` (sorted, without "standard"/"search").
pub(crate) fn collations_for(loc: &Locale) -> Vec<String> {
    let lang = loc.id.language.as_str();
    let mut v: Vec<&str> = match lang {
        "de" => vec!["phonebk"],
        "es" | "bn" | "fi" | "kn" | "sv" | "vi" => vec!["trad"],
        "si" => vec!["dict"],
        "ar" => vec!["compat"],
        "zh" => vec!["pinyin", "stroke", "unihan", "zhuyin"],
        "ja" | "ko" => vec!["unihan"],
        _ => vec![],
    };
    v.push("emoji");
    v.push("eor");
    v.sort_unstable();
    v.into_iter().map(str::to_string).collect()
}

/// The resolved state of a collator.
#[derive(Debug)]
pub(crate) struct CollatorData {
    locale: String,
    usage: String,
    sensitivity: String,
    ignore_punctuation: bool,
    collation: String,
    numeric: bool,
    case_first: String,
    collator: Option<CollatorBorrowed<'static>>,
}

impl CollatorData {
    fn compare(&self, a: &[u16], b: &[u16]) -> f64 {
        let o = match &self.collator {
            Some(c) => c.compare_utf16(a, b),
            None => a.cmp(b),
        };
        match o {
            Ordering::Less => -1.0,
            Ordering::Equal => 0.0,
            Ordering::Greater => 1.0,
        }
    }
}

fn key_data(key: &str, loc: &Locale) -> Vec<String> {
    match key {
        "co" => {
            let mut v = vec![String::new()];
            v.extend(collations_for(loc));
            v
        }
        "kf" => vec!["false".into(), "lower".into(), "upper".into()],
        "kn" => vec!["false".into(), "true".into()],
        _ => Vec::new(),
    }
}

pub(super) fn init(vm: &mut Vm, intl: ObjRef) {
    let (_c, proto) = make_service(vm, intl, "Collator", 0, construct, PROTO);
    vm.define_getter(proto, "compare", compare_getter, None);
    vm.define_method(proto, "resolvedOptions", 0, |vm, c| {
        let d = this_data::<CollatorData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.Collator.prototype.resolvedOptions",
        )?;
        let o = vm.new_object();
        put_str(vm, o, "locale", &d.locale);
        put_str(vm, o, "usage", &d.usage);
        put_str(vm, o, "sensitivity", &d.sensitivity);
        put(
            vm,
            o,
            "ignorePunctuation",
            Value::Bool(d.ignore_punctuation),
        );
        put_str(vm, o, "collation", &d.collation);
        put(vm, o, "numeric", Value::Bool(d.numeric));
        put_str(vm, o, "caseFirst", &d.case_first);
        Ok(Value::Object(o))
    });
}

fn compare_getter(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    this_data::<CollatorData>(vm, &c.this, &CLASS, "get Intl.Collator.prototype.compare")?;
    let Value::Object(o) = c.this else {
        return Err(vm.type_error("not a Collator"));
    };
    if let Some(f) = host_slot(vm, o, 0)
        && !f.is_undefined()
    {
        return Ok(f);
    }
    let f = vm.new_native_closure(
        |vm, c| {
            let target = vm
                .native_slots(c.callee)
                .first()
                .cloned()
                .unwrap_or_default();
            let d = this_data::<CollatorData>(vm, &target, &CLASS, "compare")?;
            let x = vm.to_string(&c.arg(0))?;
            let y = vm.to_string(&c.arg(1))?;
            Ok(Value::Number(d.compare(x.units(), y.units())))
        },
        vec![Value::Object(o)],
        2,
    );
    set_host_slot(vm, o, 0, Value::Object(f));
    Ok(Value::Object(f))
}

/// InitializeCollator.
pub(crate) fn create(vm: &mut Vm, locales: &Value, options: &Value) -> JsResult<CollatorData> {
    let requested = canonicalize_locale_list(vm, locales)?;
    let opts = coerce_options_to_object(vm, options)?;
    let usage = get_string_option(vm, opts, "usage", &["sort", "search"], Some("sort"))?
        .unwrap_or_default();
    get_string_option(
        vm,
        opts,
        "localeMatcher",
        &["lookup", "best fit"],
        Some("best fit"),
    )?;
    let collation = get_type_option(vm, opts, "collation")?;
    let numeric = get_bool_option(vm, opts, "numeric", None)?;
    let numeric = numeric.map(|b| if b { "true" } else { "false" }.to_string());
    let case_first = get_string_option(vm, opts, "caseFirst", &["upper", "lower", "false"], None)?;
    let r: Resolved = resolve_locale(
        &requested,
        &["co", "kf", "kn"],
        &[collation, case_first, numeric],
        key_data,
    );
    let collation = match r.value(0) {
        Some(c) if !c.is_empty() => c.to_string(),
        _ => "default".to_string(),
    };
    let case_first = r.value(1).unwrap_or("false").to_string();
    let numeric = r.value(2) == Some("true");
    let sensitivity = get_string_option(
        vm,
        opts,
        "sensitivity",
        &["base", "accent", "case", "variant"],
        None,
    )?;
    let sensitivity = sensitivity.unwrap_or_else(|| "variant".to_string());
    let default_ip = r.data_locale.id.language.as_str() == "th";
    let ignore_punctuation =
        get_bool_option(vm, opts, "ignorePunctuation", Some(default_ip))?.unwrap_or(default_ip);

    // Build the ICU4X collator.
    let mut loc = r.data_locale.clone();
    let mut set = |k: &str, v: &str| {
        if let (Ok(k), Ok(v)) = (Key::try_from_str(k), UValue::try_from_str(v)) {
            loc.extensions.unicode.keywords.set(k, v);
        }
    };
    if usage == "search" {
        set("co", "search");
    } else if collation != "default" {
        set("co", &collation);
    }
    if case_first != "false" {
        set("kf", &case_first);
    }
    if numeric {
        set("kn", "true");
    }
    let prefs: CollatorPreferences = (&loc).into();
    let mut co = CollatorOptions::default();
    match sensitivity.as_str() {
        "base" => co.strength = Some(Strength::Primary),
        "accent" => co.strength = Some(Strength::Secondary),
        "case" => {
            co.strength = Some(Strength::Primary);
            co.case_level = Some(CaseLevel::On);
        }
        _ => co.strength = Some(Strength::Tertiary),
    }
    co.alternate_handling = Some(if ignore_punctuation {
        AlternateHandling::Shifted
    } else {
        AlternateHandling::NonIgnorable
    });
    let collator = CollatorBorrowed::try_new(prefs, co)
        .or_else(|_| CollatorBorrowed::try_new(CollatorPreferences::default(), co))
        .ok();
    Ok(CollatorData {
        locale: r.locale,
        usage,
        sensitivity,
        ignore_punctuation,
        collation,
        numeric,
        case_first,
        collator,
    })
}

fn construct(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let nt = c.new_target.unwrap_or(c.callee);
    let d = create(vm, &c.arg(0), &c.arg(1))?;
    let o = alloc_intl(vm, Some(nt), PROTO, &CLASS, d)?;
    Ok(Value::Object(o))
}

/// `String.prototype.localeCompare ( that [ , locales [ , options ] ] )`.
pub(crate) fn locale_compare(
    vm: &mut Vm,
    s: &[u16],
    that: &[u16],
    locales: &Value,
    options: &Value,
) -> JsResult<Value> {
    if locales.is_undefined() && options.is_undefined() {
        // The default collator is immutable: share it between calls.
        thread_local! {
            static DEFAULT: std::cell::OnceCell<std::rc::Rc<CollatorData>> =
                const { std::cell::OnceCell::new() };
        }
        let cached = DEFAULT.with(|c| c.get().cloned());
        let d = match cached {
            Some(d) => d,
            None => {
                let d = std::rc::Rc::new(create(vm, locales, options)?);
                DEFAULT.with(|c| {
                    let _ = c.set(d.clone());
                });
                d
            }
        };
        return Ok(Value::Number(d.compare(s, that)));
    }
    let d = create(vm, locales, options)?;
    Ok(Value::Number(d.compare(s, that)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collations() {
        let de: Locale = "de".parse().unwrap_or(Locale::UNKNOWN);
        assert_eq!(collations_for(&de), ["emoji", "eor", "phonebk"]);
    }
}
