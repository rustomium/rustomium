//! `Intl.DisplayNames` (ECMA-402 §12).

use icu_experimental::displaynames::multi::{
    LanguageDisplayNames, LocaleDisplayNamesFormatter, RegionDisplayNames, ScriptDisplayNames,
};
use icu_experimental::displaynames::{
    DisplayNamesOptions, DisplayNamesPreferences, LanguageDisplay, Style,
};
use icu_locale::Locale;
use icu_locale::subtags::{Region, Script};
use icu_provider::prelude::*;
use oxide_js_vm::{CallCtx, HostClass, JsResult, ObjRef, Value, Vm};

use super::{
    canonicalize_locale, canonicalize_locale_list, get_options_object, get_string_option,
    make_service, parse_language_tag, put_str, resolve_locale, this_data,
};

pub(crate) static CLASS: HostClass = HostClass {
    name: "Intl.DisplayNames",
    parent: None,
    exotic: None,
};

const PROTO: &str = "Intl.DisplayNames.prototype";

/// The resolved state of a display names object.
#[derive(Debug)]
pub(crate) struct DisplayNamesData {
    locale: String,
    data_locale: Locale,
    style: String,
    ty: String,
    fallback: String,
    language_display: String,
}

const DATE_TIME_FIELDS: &[(&str, &str, &str)] = &[
    ("era", "era", "era"),
    ("year", "year", "yr."),
    ("quarter", "quarter", "qtr."),
    ("month", "month", "mo."),
    ("weekOfYear", "week", "wk."),
    ("weekday", "day of the week", "day of wk."),
    ("day", "day", "day"),
    ("dayPeriod", "AM/PM", "AM/PM"),
    ("hour", "hour", "hr."),
    ("minute", "minute", "min."),
    ("second", "second", "sec."),
    ("timeZoneName", "time zone", "zone"),
];

const CALENDAR_NAMES: &[(&str, &str)] = &[
    ("buddhist", "Buddhist Calendar"),
    ("chinese", "Chinese Calendar"),
    ("coptic", "Coptic Calendar"),
    ("dangi", "Dangi Calendar"),
    ("ethioaa", "Ethiopic Amete Alem Calendar"),
    ("ethiopic", "Ethiopic Calendar"),
    ("gregory", "Gregorian Calendar"),
    ("hebrew", "Hebrew Calendar"),
    ("indian", "Indian National Calendar"),
    ("islamic", "Hijri Calendar"),
    ("islamic-civil", "Hijri Calendar (tabular, civil epoch)"),
    ("islamic-rgsa", "Hijri Calendar (Saudi Arabia, sighting)"),
    (
        "islamic-tbla",
        "Hijri Calendar (tabular, astronomical epoch)",
    ),
    ("islamic-umalqura", "Hijri Calendar (Umm al-Qura)"),
    ("iso8601", "ISO-8601 Calendar"),
    ("japanese", "Japanese Calendar"),
    ("persian", "Persian Calendar"),
    ("roc", "Minguo Calendar"),
];

impl DisplayNamesData {
    fn options(&self) -> DisplayNamesOptions {
        let mut o = DisplayNamesOptions::default();
        o.style = Some(match self.style.as_str() {
            "short" => Style::Short,
            "narrow" => Style::Narrow,
            _ => Style::Long,
        });
        o.language_display = if self.language_display == "standard" {
            LanguageDisplay::Standard
        } else {
            LanguageDisplay::Dialect
        };
        o
    }

    fn prefs(&self) -> DisplayNamesPreferences {
        (&self.data_locale).into()
    }

    fn name_of(&self, code: &str) -> Option<String> {
        let en = self.data_locale.id.language.as_str() == "en";
        match self.ty.as_str() {
            "region" => {
                let r = Region::try_from_str(code).ok()?;
                let f = RegionDisplayNames::try_new(self.prefs(), self.options()).ok()?;
                f.of(r).map(str::to_string)
            }
            "script" => {
                let s = Script::try_from_str(code).ok()?;
                let f = ScriptDisplayNames::try_new(self.prefs(), self.options()).ok()?;
                f.of(s).map(str::to_string)
            }
            "language" => {
                let loc = Locale::try_from_str(code).ok()?;
                let lf = LanguageDisplayNames::try_new(self.prefs(), self.options()).ok()?;
                lf.of(loc.id.language)?;
                let f = LocaleDisplayNamesFormatter::try_new(self.prefs(), self.options()).ok()?;
                Some(f.of(&loc).into_owned())
            }
            "currency" => {
                use icu_experimental::dimension::provider::currency::displayname::CurrencyDisplaynameV1;
                let dl = DataLocale::from(&self.data_locale);
                let a = DataMarkerAttributes::try_from_str(code).ok()?;
                let r: DataResponse<CurrencyDisplaynameV1> = icu_experimental::provider::Baked
                    .load(DataRequest {
                        id: DataIdentifierBorrowed::for_marker_attributes_and_locale(a, &dl),
                        ..Default::default()
                    })
                    .ok()?;
                let s: &str = &r.payload.get().clone();
                if s.is_empty() {
                    None
                } else {
                    Some(s.to_string())
                }
            }
            "calendar" if en => CALENDAR_NAMES
                .iter()
                .find(|(c, _)| *c == code)
                .map(|(_, n)| n.to_string()),
            "dateTimeField" if en => DATE_TIME_FIELDS
                .iter()
                .find(|(c, _, _)| *c == code)
                .map(|(_, l, s)| if self.style == "long" { l } else { s }.to_string()),
            _ => None,
        }
    }
}

pub(super) fn init(vm: &mut Vm, intl: ObjRef) {
    let (_c, proto) = make_service(vm, intl, "DisplayNames", 2, construct, PROTO);
    vm.define_method(proto, "of", 1, |vm, c| {
        let d =
            this_data::<DisplayNamesData>(vm, &c.this, &CLASS, "Intl.DisplayNames.prototype.of")?;
        let code = vm.to_string(&c.arg(0))?.to_rust_string();
        let code = canonical_code(vm, &d.ty, &code)?;
        match d.name_of(&code) {
            Some(n) => Ok(Value::str(&n)),
            None if d.fallback == "code" => Ok(Value::str(&code)),
            None => Ok(Value::Undefined),
        }
    });
    vm.define_method(proto, "resolvedOptions", 0, |vm, c| {
        let d = this_data::<DisplayNamesData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.DisplayNames.prototype.resolvedOptions",
        )?;
        let o = vm.new_object();
        put_str(vm, o, "locale", &d.locale);
        put_str(vm, o, "style", &d.style);
        put_str(vm, o, "type", &d.ty);
        put_str(vm, o, "fallback", &d.fallback);
        if d.ty == "language" {
            put_str(vm, o, "languageDisplay", &d.language_display);
        }
        Ok(Value::Object(o))
    });
}

/// CanonicalCodeForDisplayNames (§12.5.1).
fn canonical_code(vm: &mut Vm, ty: &str, code: &str) -> JsResult<String> {
    let bad = |vm: &mut Vm| {
        vm.range_error(&format!(
            "invalid code for Intl.DisplayNames.prototype.of: {code}"
        ))
    };
    match ty {
        "language" => {
            let Some(loc) = parse_language_tag(code) else {
                return Err(bad(vm));
            };
            if !loc.extensions.is_empty() {
                return Err(bad(vm));
            }
            Ok(canonicalize_locale(loc).to_string())
        }
        "region" => {
            let ok = (code.len() == 2 && code.bytes().all(|b| b.is_ascii_alphabetic()))
                || (code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit()));
            if !ok {
                return Err(bad(vm));
            }
            Ok(code.to_ascii_uppercase())
        }
        "script" => {
            if code.len() != 4 || !code.bytes().all(|b| b.is_ascii_alphabetic()) {
                return Err(bad(vm));
            }
            let lower = code.to_ascii_lowercase();
            let mut s = lower[..1].to_ascii_uppercase();
            s.push_str(&lower[1..]);
            Ok(s)
        }
        "calendar" => {
            if !super::is_unicode_type(code) {
                return Err(bad(vm));
            }
            let lower = code.to_ascii_lowercase();
            Ok(match lower.as_str() {
                "gregorian" => "gregory".to_string(),
                "islamicc" => "islamic-civil".to_string(),
                "ethiopic-amete-alem" => "ethioaa".to_string(),
                _ => lower,
            })
        }
        "dateTimeField" => {
            if !DATE_TIME_FIELDS.iter().any(|(f, _, _)| *f == code) {
                return Err(bad(vm));
            }
            Ok(code.to_string())
        }
        _ => {
            if code.len() != 3 || !code.bytes().all(|b| b.is_ascii_alphabetic()) {
                return Err(bad(vm));
            }
            Ok(code.to_ascii_uppercase())
        }
    }
}

fn construct(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Constructor Intl.DisplayNames requires 'new'"));
    };
    let proto = vm.get_prototype_from_constructor_named(nt, PROTO)?;
    let requested = canonicalize_locale_list(vm, &c.arg(0))?;
    if c.arg(1).is_undefined() {
        return Err(vm.type_error("Intl.DisplayNames requires an options object"));
    }
    let opts = get_options_object(vm, &c.arg(1))?;
    get_string_option(
        vm,
        opts,
        "localeMatcher",
        &["lookup", "best fit"],
        Some("best fit"),
    )?;
    let r = resolve_locale(&requested, &[], &[], |_, _| Vec::new());
    let style = get_string_option(
        vm,
        opts,
        "style",
        &["narrow", "short", "long"],
        Some("long"),
    )?
    .unwrap_or_default();
    let ty = get_string_option(
        vm,
        opts,
        "type",
        &[
            "language",
            "region",
            "script",
            "currency",
            "calendar",
            "dateTimeField",
        ],
        None,
    )?;
    let Some(ty) = ty else {
        return Err(vm.type_error("Intl.DisplayNames requires a type option"));
    };
    let fallback = get_string_option(vm, opts, "fallback", &["code", "none"], Some("code"))?
        .unwrap_or_default();
    let language_display = get_string_option(
        vm,
        opts,
        "languageDisplay",
        &["dialect", "standard"],
        Some("dialect"),
    )?
    .unwrap_or_default();
    let d = DisplayNamesData {
        locale: r.locale,
        data_locale: r.data_locale,
        style,
        ty,
        fallback,
        language_display,
    };
    let o = super::alloc_with_proto(vm, proto, &CLASS, d);
    Ok(Value::Object(o))
}
