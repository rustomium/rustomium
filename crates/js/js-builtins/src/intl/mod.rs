//! ECMA-402 `Intl` ([ECMA-402](https://tc39.es/ecma402/)).
//!
//! Locale data comes from ICU4X 2.4 compiled data (`compiled_data` features
//! of the `icu_*` crates and `icu_experimental` 0.7, requirement JS-008):
//! every CLDR locale ICU4X ships in its "recommended" set (≈ 185 languages
//! at modern/moderate coverage; any region of a supported language is
//! accepted, see [`AVAILABLE_LANGUAGES`]). Baked data is linked per data
//! marker actually used, so the cost is in what the services reference:
//! roughly +14.7 MB on the `oxjs` release binary (4.7 MB → 19.4 MB),
//! dominated by currency names (≈ 3.9 MB, `currencyDisplay: "name"` and
//! `DisplayNames` type currency), language/region/script display names
//! (≈ 3.5 MB), time-zone names (≈ 3.3 MB), datetime patterns and names for
//! the 13 supported calendars (≈ 2.5 MB) and collation tailorings (≈ 1 MB).
//! Deliberate trims: date range patterns are linked for the Gregorian
//! calendar only, and word segmentation uses the rule-based segmenter
//! without the CJK/Thai dictionaries and LSTM models (≈ 9 MB).
//!
//! Every Intl service object is an [`ObjectKind::Host`] object whose
//! [`HostClass`] identifies the service (brand checks) and whose payload is
//! an `Rc` of the service's resolved state.
//!
//! This module holds the namespace object and the shared abstract
//! operations (§9: locale list canonicalization, ResolveLocale,
//! SupportedLocales, GetOption & co.).

pub(crate) mod collator;
pub(crate) mod datetimeformat;
pub(crate) mod decimal;
pub(crate) mod displaynames;
pub(crate) mod durationformat;
pub(crate) mod listformat;
pub(crate) mod locale;
pub(crate) mod numberformat;
pub(crate) mod pluralrules;
pub(crate) mod relativetime;
pub(crate) mod segmenter;
pub(crate) use crate::tz;

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::rc::Rc;

use icu_locale::extensions::unicode::{Key, Value as UValue};
use icu_locale::{Locale, LocaleCanonicalizer, LocaleExpander};
use oxide_js_vm::shape::attrs;
use oxide_js_vm::{
    CallCtx, HostClass, HostData, HostPayload, JsObject, JsResult, NativeFn, ObjRef, ObjectKind,
    PropertyKey, Value, Vm,
};

use crate::util::{define_global, to_string_tag};

// ------------------------------------------------------------ host objects

/// The payload of an Intl service object: shared, immutable state.
#[derive(Debug)]
pub(crate) struct Payload<T: Debug + 'static>(pub(crate) Rc<T>);

impl<T: Debug + 'static> HostPayload for Payload<T> {}

/// Allocates an Intl object of `class` whose prototype is taken from
/// `new_target` (falling back to the intrinsic `proto_name`).
pub(crate) fn alloc_intl<T: Debug + 'static>(
    vm: &mut Vm,
    new_target: Option<ObjRef>,
    proto_name: &'static str,
    class: &'static HostClass,
    data: T,
) -> JsResult<ObjRef> {
    let proto = match new_target {
        Some(nt) => vm.get_prototype_from_constructor_named(nt, proto_name)?,
        None => vm
            .intrinsic(proto_name)
            .unwrap_or(vm.intrinsics().object_prototype),
    };
    let mut hd = HostData::new(class);
    hd.payload = Some(Box::new(Payload(Rc::new(data))));
    Ok(vm.alloc(JsObject::new(Some(proto), ObjectKind::Host(Box::new(hd)))))
}

/// Allocates an Intl object of `class` with an already computed prototype
/// (OrdinaryCreateFromConstructor before option processing).
pub(crate) fn alloc_with_proto<T: Debug + 'static>(
    vm: &mut Vm,
    proto: ObjRef,
    class: &'static HostClass,
    data: T,
) -> ObjRef {
    let mut hd = HostData::new(class);
    hd.payload = Some(Box::new(Payload(Rc::new(data))));
    vm.alloc(JsObject::new(Some(proto), ObjectKind::Host(Box::new(hd))))
}

/// The state of `v` if it is an Intl object of `class`.
pub(crate) fn data_of<T: Debug + 'static>(
    vm: &Vm,
    v: &Value,
    class: &'static HostClass,
) -> Option<Rc<T>> {
    let Value::Object(o) = v else { return None };
    let hd = vm.host_data(*o)?;
    if !std::ptr::eq(hd.class, class) {
        return None;
    }
    hd.payload::<Payload<T>>().map(|p| p.0.clone())
}

/// [`data_of`] or a TypeError mentioning `method`.
pub(crate) fn this_data<T: Debug + 'static>(
    vm: &mut Vm,
    v: &Value,
    class: &'static HostClass,
    method: &str,
) -> JsResult<Rc<T>> {
    match data_of(vm, v, class) {
        Some(d) => Ok(d),
        None => Err(vm.type_error(&format!(
            "{method} called on an object that is not an {}",
            class.name
        ))),
    }
}

/// Host slot 0 of an Intl object (cached bound functions).
pub(crate) fn host_slot(vm: &Vm, o: ObjRef, i: usize) -> Option<Value> {
    vm.host_data(o).and_then(|h| h.slots.get(i).cloned())
}

/// Sets host slot `i` of an Intl object.
pub(crate) fn set_host_slot(vm: &mut Vm, o: ObjRef, i: usize, v: Value) {
    if let Some(h) = vm.host_data_mut(o) {
        if h.slots.len() <= i {
            h.slots.resize(i + 1, Value::Undefined);
        }
        h.slots[i] = v;
    }
}

/// Creates an Intl service constructor `name` on the `Intl` object with a
/// fresh prototype registered as intrinsic `proto_name`.
pub(crate) fn make_service(
    vm: &mut Vm,
    intl: ObjRef,
    name: &'static str,
    length: u32,
    f: NativeFn,
    proto_name: &'static str,
) -> (ObjRef, ObjRef) {
    let proto = vm.new_object();
    vm.intrinsics_mut().extra.insert(proto_name, proto);
    let c = vm.new_native(name, length, f, true);
    vm.define_value(c, "prototype", Value::Object(proto), 0);
    vm.define_value(proto, "constructor", Value::Object(c), attrs::WC);
    vm.define_value(intl, name, Value::Object(c), attrs::WC);
    to_string_tag(vm, proto, &format!("Intl.{name}"));
    vm.define_method(c, "supportedLocalesOf", 1, supported_locales_of);
    (c, proto)
}

// ------------------------------------------------------------ namespace

/// %Intl%.[[FallbackSymbol]] (`Symbol("IntlLegacyConstructedSymbol")`),
/// kept per realm on an internal holder object.
pub(crate) fn fallback_symbol(vm: &mut Vm) -> oxide_js_vm::Symbol {
    let holder = match vm.intrinsic("Intl.fallbackSymbolHolder") {
        Some(h) => h,
        None => {
            let h = vm.new_object();
            vm.intrinsics_mut()
                .extra
                .insert("Intl.fallbackSymbolHolder", h);
            h
        }
    };
    if let Some(oxide_js_vm::PropertyDescriptor {
        value: Some(Value::Symbol(s)),
        ..
    }) = vm.ordinary_get_own(holder, &PropertyKey::from_static("symbol"))
    {
        return s;
    }
    let s = oxide_js_vm::Symbol::new(Some(oxide_js_vm::JsStr::from(
        "IntlLegacyConstructedSymbol",
    )));
    vm.define_value(holder, "symbol", Value::Symbol(s.clone()), 0);
    s
}

/// Installs `Intl` on the global object.
pub(crate) fn init(vm: &mut Vm) {
    let intl = vm.new_object();
    to_string_tag(vm, intl, "Intl");
    define_global(vm, "Intl", Value::Object(intl));
    vm.intrinsics_mut().extra.insert("Intl", intl);
    vm.define_method(intl, "getCanonicalLocales", 1, |vm, c| {
        let list = canonicalize_locale_list(vm, &c.arg(0))?;
        let vals = list.into_iter().map(|s| Value::str(&s)).collect();
        Ok(Value::Object(vm.new_array(vals)))
    });
    vm.define_method(intl, "supportedValuesOf", 1, supported_values_of);
    collator::init(vm, intl);
    datetimeformat::init(vm, intl);
    displaynames::init(vm, intl);
    durationformat::init(vm, intl);
    listformat::init(vm, intl);
    locale::init(vm, intl);
    numberformat::init(vm, intl);
    pluralrules::init(vm, intl);
    relativetime::init(vm, intl);
    segmenter::init(vm, intl);
}

/// `Intl.supportedValuesOf ( key )`.
fn supported_values_of(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let key = vm.to_string(&c.arg(0))?.to_rust_string();
    let list: Vec<String> = match key.as_str() {
        "calendar" => CALENDARS.iter().map(|s| s.to_string()).collect(),
        "collation" => collator::COLLATIONS.iter().map(|s| s.to_string()).collect(),
        "currency" => numberformat::CURRENCIES
            .iter()
            .map(|s| s.to_string())
            .collect(),
        "numberingSystem" => {
            let mut v: Vec<String> = NUMBERING_SYSTEMS
                .iter()
                .map(|(n, _)| n.to_string())
                .collect();
            v.sort();
            v
        }
        "timeZone" => tz::available_time_zones(),
        "unit" => numberformat::SANCTIONED_UNITS
            .iter()
            .map(|s| s.to_string())
            .collect(),
        _ => return Err(vm.range_error(&format!("Invalid key : {key}"))),
    };
    let vals = list.into_iter().map(|s| Value::str(&s)).collect();
    Ok(Value::Object(vm.new_array(vals)))
}

/// Calendars supported by `DateTimeFormat` (canonical ids, sorted).
pub(crate) const CALENDARS: &[&str] = &[
    "buddhist",
    "chinese",
    "coptic",
    "dangi",
    "ethioaa",
    "ethiopic",
    "gregory",
    "hebrew",
    "indian",
    "islamic-civil",
    "islamic-tbla",
    "islamic-umalqura",
    "iso8601",
    "japanese",
    "persian",
    "roc",
];

/// Numbering systems with simple digit mappings (ECMA-402 Table 14).
pub(crate) const NUMBERING_SYSTEMS: &[(&str, u32)] = &[
    ("adlm", 0x1E950),
    ("ahom", 0x11730),
    ("arab", 0x0660),
    ("arabext", 0x06F0),
    ("bali", 0x1B50),
    ("beng", 0x09E6),
    ("bhks", 0x11C50),
    ("brah", 0x11066),
    ("cakm", 0x11136),
    ("cham", 0xAA50),
    ("deva", 0x0966),
    ("diak", 0x11950),
    ("fullwide", 0xFF10),
    ("gara", 0x10D40),
    ("gong", 0x11DA0),
    ("gonm", 0x11D50),
    ("gujr", 0x0AE6),
    ("gukh", 0x16130),
    ("guru", 0x0A66),
    ("hanidec", 0),
    ("hmng", 0x16B50),
    ("hmnp", 0x1E140),
    ("java", 0xA9D0),
    ("kali", 0xA900),
    ("kawi", 0x11F50),
    ("khmr", 0x17E0),
    ("knda", 0x0CE6),
    ("krai", 0x16D70),
    ("lana", 0x1A80),
    ("lanatham", 0x1A90),
    ("laoo", 0x0ED0),
    ("latn", 0x0030),
    ("lepc", 0x1C40),
    ("limb", 0x1946),
    ("mathbold", 0x1D7CE),
    ("mathdbl", 0x1D7D8),
    ("mathmono", 0x1D7F6),
    ("mathsanb", 0x1D7EC),
    ("mathsans", 0x1D7E2),
    ("mlym", 0x0D66),
    ("modi", 0x11650),
    ("mong", 0x1810),
    ("mroo", 0x16A60),
    ("mtei", 0xABF0),
    ("mymr", 0x1040),
    ("mymrepka", 0x116DA),
    ("mymrpao", 0x116D0),
    ("mymrshan", 0x1090),
    ("mymrtlng", 0xA9F0),
    ("nagm", 0x1E4F0),
    ("newa", 0x11450),
    ("nkoo", 0x07C0),
    ("olck", 0x1C50),
    ("onao", 0x1E5F1),
    ("orya", 0x0B66),
    ("osma", 0x104A0),
    ("outlined", 0x1CCF0),
    ("rohg", 0x10D30),
    ("saur", 0xA8D0),
    ("segment", 0x1FBF0),
    ("shrd", 0x111D0),
    ("sind", 0x112F0),
    ("sinh", 0x0DE6),
    ("sora", 0x110F0),
    ("sund", 0x1BB0),
    ("sunu", 0x11BF0),
    ("takr", 0x116C0),
    ("talu", 0x19D0),
    ("tamldec", 0x0BE6),
    ("telu", 0x0C66),
    ("thai", 0x0E50),
    ("tibt", 0x0F20),
    ("tirh", 0x114D0),
    ("tnsa", 0x16AC0),
    ("tols", 0x11DE0),
    ("vaii", 0xA620),
    ("wara", 0x118E0),
    ("wcho", 0x1E2F0),
];

const HANIDEC: [char; 10] = ['〇', '一', '二', '三', '四', '五', '六', '七', '八', '九'];

/// Whether `nu` is a supported numbering system.
pub(crate) fn is_numbering_system(nu: &str) -> bool {
    NUMBERING_SYSTEMS.iter().any(|(n, _)| *n == nu)
}

/// Transliterates ASCII digits in `s` into numbering system `nu`.
pub(crate) fn transliterate_digits(s: &str, nu: &str) -> String {
    if nu == "latn" {
        return s.to_string();
    }
    let Some(&(_, zero)) = NUMBERING_SYSTEMS.iter().find(|(n, _)| *n == nu) else {
        return s.to_string();
    };
    s.chars()
        .map(|c| {
            if let Some(d) = c.to_digit(10) {
                if nu == "hanidec" {
                    HANIDEC[d as usize]
                } else {
                    char::from_u32(zero + d).unwrap_or(c)
                }
            } else {
                c
            }
        })
        .collect()
}

/// The default numbering system of `locale`.
pub(crate) fn default_numbering_system(locale: &Locale) -> &'static str {
    let lang = locale.id.language.as_str();
    let region = locale.id.region.map(|r| r.to_string());
    match (lang, region.as_deref()) {
        ("ar", Some("AE" | "DZ" | "EH" | "LY" | "MA" | "TN")) => "latn",
        ("ar", _) => "arab",
        ("fa", _) | ("ps", _) | ("ur", Some("IN")) | ("ckb", _) => "arabext",
        ("bn", _) | ("as", _) | ("mni", _) => "beng",
        ("mr", _) | ("ne", _) | ("sa", _) | ("bgc", _) | ("bho", _) | ("raj", _) => "deva",
        ("my", _) => "mymr",
        ("sat", _) => "olck",
        ("dz", _) => "tibt",
        ("ks", _) => "arabext",
        ("nqo", _) => "nkoo",
        ("ff", _) if locale.id.script.is_some_and(|s| s.as_str() == "Adlm") => "adlm",
        ("sd", _) if locale.id.script.is_none() => "arab",
        _ => "latn",
    }
}

// ------------------------------------------------------------ locales

/// Languages (optionally with script) for which ICU4X ships locale data.
/// A locale is available iff its language(-script) is listed (any region
/// is accepted; data falls back to the language).
pub(crate) const AVAILABLE_LANGUAGES: &[&str] = &[
    "ady", "af", "ak", "am", "ar", "as", "ast", "az", "ba", "bal-Latn", "be", "bg", "bgc", "bho",
    "blo", "bn", "br", "brx", "bs", "bs-Cyrl", "bua", "ca", "ceb", "chr", "ckb", "cop", "cs",
    "csw", "cv", "cy", "da", "de", "doi", "dsb", "ee", "el", "en", "eo", "es", "et", "eu", "fa",
    "ff-Adlm", "fi", "fil", "fo", "fr", "fy", "ga", "gaa", "gd", "gl", "gu", "ha", "he", "hi",
    "hi-Latn", "hr", "hsb", "hu", "hy", "ia", "id", "ie", "ig", "ii", "is", "it", "ja", "jv", "ka",
    "kbd", "kea", "kek", "kgp", "ki", "kk", "kk-Arab", "km", "kn", "ko", "kok", "kok-Latn", "ks",
    "ks-Deva", "ksh", "ku", "kxv", "kxv-Deva", "kxv-Orya", "kxv-Telu", "ky", "lb", "lij", "lld",
    "lmo", "lo", "lt", "lv", "mai", "mi", "mk", "ml", "mn", "mni", "mr", "ms", "mt", "my", "nb",
    "nds", "ne", "nl", "nn", "no", "nqo", "nso", "oc", "om", "or", "pa", "pcm", "pl", "pms", "prg",
    "ps", "pt", "qu", "quc", "raj", "rm", "ro", "ru", "rw", "sa", "sah", "sat", "sc", "scn", "sd",
    "sd-Deva", "shn", "si", "sk", "sl", "so", "sq", "sr", "sr-Cyrl", "sr-Latn", "st", "su",
    "suz-Sunu", "sv", "sw", "syr", "szl", "ta", "te", "tg", "th", "ti", "tk", "tn", "to", "tr",
    "tt", "tyv", "ug", "uk", "ur", "uz", "uz-Cyrl", "vec", "vi", "vmw", "wo", "xh", "xnr", "yo",
    "yrl", "yue", "yue-Hans", "za", "zh", "zh-Hant", "zu",
];

/// The default locale (`DefaultLocale()`).
pub(crate) fn default_locale() -> String {
    "en-US".to_string()
}

fn is_alpha(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphabetic())
}

fn is_alnum(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// IsStructurallyValidLanguageTag (§6.2.1) — a `unicode_locale_id` with
/// no duplicate variants or singletons. Returns the parsed locale.
pub(crate) fn parse_language_tag(tag: &str) -> Option<Locale> {
    if tag.is_empty() || !tag.is_ascii() || tag.contains('_') {
        return None;
    }
    let lower = tag.to_ascii_lowercase();
    let parts: Vec<&str> = lower.split('-').collect();
    if parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    // unicode_language_id: language must be 2-3 or 5-8 letters (no "root").
    let lang = parts[0];
    if !(is_alpha(lang) && matches!(lang.len(), 2 | 3 | 5..=8)) || lang == "root" {
        return None;
    }
    let mut i = 1;
    if i < parts.len() && parts[i].len() == 4 && is_alpha(parts[i]) {
        i += 1;
    }
    if i < parts.len()
        && ((parts[i].len() == 2 && is_alpha(parts[i]))
            || (parts[i].len() == 3 && parts[i].bytes().all(|b| b.is_ascii_digit())))
    {
        i += 1;
    }
    let mut variants = BTreeSet::new();
    while i < parts.len() {
        let p = parts[i];
        let is_variant = is_alnum(p)
            && ((5..=8).contains(&p.len()) || (p.len() == 4 && p.as_bytes()[0].is_ascii_digit()));
        if !is_variant {
            break;
        }
        if !variants.insert(p) {
            return None;
        }
        i += 1;
    }
    // Extensions: no duplicate singletons; `x` ends everything.
    let mut singletons = BTreeSet::new();
    while i < parts.len() {
        let p = parts[i];
        if p.len() != 1 || !is_alnum(p) {
            return None;
        }
        if !singletons.insert(p) {
            return None;
        }
        i += 1;
        if p == "x" {
            if i >= parts.len() {
                return None;
            }
            if parts[i..].iter().any(|s| !(is_alnum(s) && s.len() <= 8)) {
                return None;
            }
            break;
        }
        let start = i;
        if p == "t" {
            // tlang? (tfield)*
            if i < parts.len() && is_alpha(parts[i]) && parts[i].len() != 2 {
                // tlang language subtag
                let l = parts[i];
                if !matches!(l.len(), 3 | 5..=8) {
                    return None;
                }
                i += 1;
                if i < parts.len() && parts[i].len() == 4 && is_alpha(parts[i]) {
                    i += 1;
                }
                if i < parts.len()
                    && ((parts[i].len() == 2 && is_alpha(parts[i]))
                        || (parts[i].len() == 3 && parts[i].bytes().all(|b| b.is_ascii_digit())))
                {
                    i += 1;
                }
                let mut tv = BTreeSet::new();
                while i < parts.len() {
                    let v = parts[i];
                    let is_variant = is_alnum(v)
                        && ((5..=8).contains(&v.len())
                            || (v.len() == 4 && v.as_bytes()[0].is_ascii_digit()));
                    if !is_variant {
                        break;
                    }
                    if !tv.insert(v) {
                        return None;
                    }
                    i += 1;
                }
            } else if i < parts.len() && parts[i].len() == 2 && is_alpha(parts[i]) {
                // A 2-letter tlang (e.g. "t-en-...") vs a tfield key ("t-h0-...").
                let k = parts[i].as_bytes();
                let is_tkey = k[0].is_ascii_alphabetic() && k[1].is_ascii_digit();
                if !is_tkey {
                    i += 1;
                    if i < parts.len() && parts[i].len() == 4 && is_alpha(parts[i]) {
                        i += 1;
                    }
                    if i < parts.len()
                        && ((parts[i].len() == 2 && is_alpha(parts[i]))
                            || (parts[i].len() == 3
                                && parts[i].bytes().all(|b| b.is_ascii_digit())))
                    {
                        i += 1;
                    }
                    let mut tv = BTreeSet::new();
                    while i < parts.len() {
                        let v = parts[i];
                        let is_variant = is_alnum(v)
                            && ((5..=8).contains(&v.len())
                                || (v.len() == 4 && v.as_bytes()[0].is_ascii_digit()));
                        if !is_variant {
                            break;
                        }
                        if !tv.insert(v) {
                            return None;
                        }
                        i += 1;
                    }
                }
            }
            // tfields: tkey (alpha digit) followed by 1+ subtags of 3-8 alnum.
            while i < parts.len() && parts[i].len() == 2 {
                let k = parts[i].as_bytes();
                if !(k[0].is_ascii_alphabetic() && k[1].is_ascii_digit()) {
                    return None;
                }
                i += 1;
                let vs = i;
                while i < parts.len() && parts[i].len() >= 3 && parts[i].len() <= 8 {
                    if !is_alnum(parts[i]) {
                        return None;
                    }
                    i += 1;
                }
                if i == vs {
                    return None;
                }
            }
        } else if p == "u" {
            // attributes (3-8), then keywords: key (alnum alpha) + values (3-8)
            while i < parts.len() && parts[i].len() >= 3 && parts[i].len() <= 8 {
                if !is_alnum(parts[i]) {
                    return None;
                }
                i += 1;
            }
            while i < parts.len() && parts[i].len() == 2 {
                let k = parts[i].as_bytes();
                if !(k[0].is_ascii_alphanumeric() && k[1].is_ascii_alphabetic()) {
                    return None;
                }
                i += 1;
                while i < parts.len() && parts[i].len() >= 3 && parts[i].len() <= 8 {
                    if !is_alnum(parts[i]) {
                        return None;
                    }
                    i += 1;
                }
            }
        } else {
            while i < parts.len() && parts[i].len() >= 2 && parts[i].len() <= 8 {
                if !is_alnum(parts[i]) {
                    return None;
                }
                i += 1;
            }
        }
        if i == start {
            return None;
        }
    }
    Locale::try_from_str(tag).ok()
}

/// Canonical values of `-u-` keywords (UTS 35 bcp47 aliases).
fn canonical_keyword_value(key: &str, value: &str) -> Option<&'static str> {
    Some(match (key, value) {
        ("ca", "ethiopic-amete-alem") => "ethioaa",
        ("ca", "islamicc") => "islamic-civil",
        ("ks", "primary") => "level1",
        ("ks", "tertiary") => "level3",
        ("ms", "imperial") => "uksystem",
        ("kb" | "kc" | "kh" | "kk" | "kn", "yes") => "true",
        ("tz", "aqams") => "nzakl",
        ("tz", "cnckg") => "cnsha",
        ("tz", "cnhrb") => "cnsha",
        ("tz", "cnkhg") => "cnurc",
        ("tz", "cuba") => "cuhav",
        ("tz", "egypt") => "egcai",
        ("tz", "eire") => "iedub",
        ("tz", "est") => "papty",
        ("tz", "gmt0") => "gmt",
        ("tz", "hongkong") => "hkhkg",
        ("tz", "hst") => "usHnl",
        ("tz", "iceland") => "isrey",
        ("tz", "iran") => "irthr",
        ("tz", "israel") => "jeruslm",
        ("tz", "jamaica") => "jmkin",
        ("tz", "japan") => "jptyo",
        ("tz", "libya") => "lytip",
        ("tz", "mst") => "usphx",
        ("tz", "navajo") => "usden",
        ("tz", "poland") => "plwaw",
        ("tz", "portugal") => "ptlis",
        ("tz", "prc") => "cnsha",
        ("tz", "roc") => "twtpe",
        ("tz", "rok") => "krsel",
        ("tz", "turkey") => "trist",
        ("tz", "uct") => "utc",
        ("tz", "usnavajo") => "usden",
        ("tz", "zulu") => "utc",
        _ => return None,
    })
}

/// Canonical form of a `-t-` field value / tlang handled by ICU4X; here we
/// only fix the `-u-` keyword values.
fn canonicalize_unicode_keywords(loc: &mut Locale) {
    let keys: Vec<(Key, UValue)> = loc
        .extensions
        .unicode
        .keywords
        .iter()
        .map(|(k, v)| (*k, v.clone()))
        .collect();
    for (k, v) in keys {
        let vs = v.to_string();
        let new = canonical_keyword_value(k.as_str(), &vs).map(str::to_string);
        if let Some(n) = new
            && let Ok(nv) = UValue::try_from_str(&n)
        {
            loc.extensions.unicode.keywords.set(k, nv);
        }
    }
}

/// CanonicalizeUnicodeLocaleId (§6.2.3).
pub(crate) fn canonicalize_locale(mut loc: Locale) -> Locale {
    let canon = LocaleCanonicalizer::new_extended();
    canon.canonicalize(&mut loc);
    canonicalize_unicode_keywords(&mut loc);
    loc
}

/// Canonical string of a locale (plus `-t-` field value aliases that
/// ICU4X does not apply).
pub(crate) fn locale_to_string(loc: &Locale) -> String {
    let s = loc.to_string();
    if s.contains("-t-") && s.contains("-m0-names") {
        return s.replace("-m0-names", "-m0-prprname");
    }
    s
}

/// Parses and canonicalizes `tag` (RangeError text on failure).
pub(crate) fn canonicalize_tag(tag: &str) -> Option<String> {
    let loc = parse_language_tag(tag)?;
    Some(locale_to_string(&canonicalize_locale(loc)))
}

/// CanonicalizeLocaleList (§9.2.1).
pub(crate) fn canonicalize_locale_list(vm: &mut Vm, locales: &Value) -> JsResult<Vec<String>> {
    if locales.is_undefined() {
        return Ok(Vec::new());
    }
    let mut seen: Vec<String> = Vec::new();
    let o = match locales {
        Value::String(_) => {
            let s = vm.to_string(locales)?.to_rust_string();
            let Some(c) = canonicalize_tag(&s) else {
                return Err(vm.range_error(&format!("Incorrect locale information provided: {s}")));
            };
            return Ok(vec![c]);
        }
        Value::Object(o) if locale::locale_tag_of(vm, &Value::Object(*o)).is_some() => {
            let tag = locale::locale_tag_of(vm, &Value::Object(*o)).unwrap_or_default();
            return Ok(vec![tag]);
        }
        _ => vm.to_object(locales)?,
    };
    let len = vm.length_of_array_like(o)?;
    for k in 0..len {
        // Huge array-likes are bounded by the interpreter's step budget.
        vm.tick(1)?;
        let pk = PropertyKey::from_u64(k as u64);
        if !vm.has_property(o, &pk)? {
            continue;
        }
        let kv = vm.get(o, &pk, &Value::Object(o))?;
        if !matches!(kv, Value::String(_) | Value::Object(_)) {
            return Err(vm.type_error("Language ID should be string or object."));
        }
        let tag = match locale::locale_tag_of(vm, &kv) {
            Some(t) => t,
            None => vm.to_string(&kv)?.to_rust_string(),
        };
        let Some(c) = canonicalize_tag(&tag) else {
            return Err(vm.range_error(&format!("Incorrect locale information provided: {tag}")));
        };
        if !seen.contains(&c) {
            seen.push(c);
        }
    }
    Ok(seen)
}

/// Whether `loc` (no extensions) is in [[AvailableLocales]].
pub(crate) fn is_available(loc: &Locale) -> bool {
    if !loc.id.variants.is_empty() || !loc.extensions.is_empty() {
        return false;
    }
    let lang = loc.id.language.as_str();
    match loc.id.script {
        None => AVAILABLE_LANGUAGES.contains(&lang),
        Some(script) => {
            let ls = format!("{lang}-{}", script.as_str());
            if AVAILABLE_LANGUAGES.contains(&ls.as_str()) {
                return true;
            }
            if !AVAILABLE_LANGUAGES.contains(&lang) {
                return false;
            }
            let exp = LocaleExpander::new_extended();
            let mut li = icu_locale::LanguageIdentifier::from(loc.id.language);
            li.region = loc.id.region;
            exp.get_likely_script(&li) == Some(script)
        }
    }
}

/// Strips the Unicode (`-u-`) extension of a canonical tag, returning the
/// tag without it and the extension's keywords.
fn split_unicode_extension(
    tag: &str,
) -> (String, Option<icu_locale::extensions::unicode::Unicode>) {
    match Locale::try_from_str(tag) {
        Ok(mut loc) => {
            let u = std::mem::take(&mut loc.extensions.unicode);
            let ext = if u.is_empty() { None } else { Some(u) };
            (loc.to_string(), ext)
        }
        Err(_) => (tag.to_string(), None),
    }
}

/// BestAvailableLocale (§9.2.2).
fn best_available_locale(locale: &str) -> Option<String> {
    let mut candidate = locale.to_string();
    loop {
        if let Ok(l) = Locale::try_from_str(&candidate)
            && is_available(&l)
        {
            return Some(candidate);
        }
        let pos = candidate.rfind('-')?;
        let mut pos = pos;
        if pos >= 2 && candidate.as_bytes()[pos - 2] == b'-' {
            pos -= 2;
        }
        candidate.truncate(pos);
    }
}

/// LookupMatcher (§9.2.3): `(locale, unicode extension)`.
fn lookup_matcher(
    requested: &[String],
) -> (String, Option<icu_locale::extensions::unicode::Unicode>) {
    for r in requested {
        let (no_ext, ext) = split_unicode_extension(r);
        if let Some(found) = best_available_locale(&no_ext) {
            return (found, ext);
        }
    }
    (default_locale(), None)
}

/// The resolved locale of a service (ResolveLocale's record).
#[derive(Debug, Clone)]
pub(crate) struct Resolved {
    /// `[[locale]]`: the matched locale plus the supported `-u-` keywords.
    pub(crate) locale: String,
    /// `[[dataLocale]]` parsed.
    pub(crate) data_locale: Locale,
    /// Resolved values of the relevant extension keys, in key order.
    pub(crate) values: Vec<Option<String>>,
}

impl Resolved {
    /// The resolved value of relevant key `i`.
    pub(crate) fn value(&self, i: usize) -> Option<&str> {
        self.values.get(i).and_then(|v| v.as_deref())
    }
}

/// Locale data callback: the supported values of `key` for `locale` (the
/// first one is the default). `None` = any well-formed value accepted
/// (validated by the caller).
pub(crate) type KeyData = fn(key: &str, locale: &Locale) -> Vec<String>;

/// ResolveLocale (§9.2.7). `options` holds the option overrides for the
/// relevant keys (`None` = not given).
pub(crate) fn resolve_locale(
    requested: &[String],
    relevant_keys: &[&str],
    options: &[Option<String>],
    key_data: KeyData,
) -> Resolved {
    let (found, ext) = lookup_matcher(requested);
    let found_loc = Locale::try_from_str(&found).unwrap_or(Locale::UNKNOWN);
    let mut values = Vec::new();
    let mut supported: Vec<(String, String)> = Vec::new();
    for (i, key) in relevant_keys.iter().enumerate() {
        let data = key_data(key, &found_loc);
        let mut value = data.first().cloned();
        let mut kw: Option<(String, String)> = None;
        if let Some(u) = &ext
            && let Ok(k) = Key::try_from_str(key)
            && let Some(v) = u.keywords.get(&k)
        {
            let rv = v.to_string();
            let rv = if rv.is_empty() {
                "true".to_string()
            } else {
                rv
            };
            if data.contains(&rv) {
                value = Some(rv.clone());
                kw = Some((key.to_string(), rv));
            }
        }
        if let Some(Some(ov)) = options.get(i) {
            let ov = canonical_keyword_value(key, ov).map_or_else(|| ov.clone(), str::to_string);
            let ov = if ov.is_empty() {
                "true".to_string()
            } else {
                ov
            };
            if data.contains(&ov) && value.as_deref() != Some(ov.as_str()) {
                value = Some(ov);
                kw = None;
            }
        }
        if let Some(k) = kw {
            supported.push(k);
        }
        values.push(value);
    }
    let mut locale = found_loc.clone();
    for (k, v) in &supported {
        if let (Ok(k), Ok(v)) = (
            Key::try_from_str(k),
            UValue::try_from_str(if v == "true" { "" } else { v }),
        ) {
            locale.extensions.unicode.keywords.set(k, v);
        }
    }
    Resolved {
        locale: locale.to_string(),
        data_locale: found_loc,
        values,
    }
}

/// LookupSupportedLocales (§9.2.8).
fn supported_locales(requested: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for r in requested {
        let (no_ext, _) = split_unicode_extension(r);
        if best_available_locale(&no_ext).is_some() {
            out.push(r.clone());
        }
    }
    out
}

/// `Intl.X.supportedLocalesOf ( locales [ , options ] )`.
fn supported_locales_of(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let requested = canonicalize_locale_list(vm, &c.arg(0))?;
    let opts = coerce_options_to_object(vm, &c.arg(1))?;
    get_string_option(vm, opts, "localeMatcher", &["lookup", "best fit"], None)?;
    let list = supported_locales(&requested);
    let vals = list.into_iter().map(|s| Value::str(&s)).collect();
    Ok(Value::Object(vm.new_array(vals)))
}

// ------------------------------------------------------------ options

/// CoerceOptionsToObject (§9.2.11): undefined → None (an empty object).
pub(crate) fn coerce_options_to_object(vm: &mut Vm, v: &Value) -> JsResult<Option<ObjRef>> {
    if v.is_undefined() {
        return Ok(None);
    }
    Ok(Some(vm.to_object(v)?))
}

/// GetOptionsObject (§9.2.12): undefined → None; non-objects throw.
pub(crate) fn get_options_object(vm: &mut Vm, v: &Value) -> JsResult<Option<ObjRef>> {
    match v {
        Value::Undefined => Ok(None),
        Value::Object(o) => Ok(Some(*o)),
        _ => Err(vm.type_error("Options must be an object")),
    }
}

/// Reads option `name` (undefined when there is no options object).
pub(crate) fn get_raw(vm: &mut Vm, opts: Option<ObjRef>, name: &str) -> JsResult<Value> {
    match opts {
        Some(o) => vm.get_prop(o, name),
        None => Ok(Value::Undefined),
    }
}

/// GetOption(options, name, "string", values, default).
pub(crate) fn get_string_option(
    vm: &mut Vm,
    opts: Option<ObjRef>,
    name: &str,
    values: &[&str],
    default: Option<&str>,
) -> JsResult<Option<String>> {
    let v = get_raw(vm, opts, name)?;
    if v.is_undefined() {
        return Ok(default.map(str::to_string));
    }
    let s = vm.to_string(&v)?.to_rust_string();
    if !values.is_empty() && !values.contains(&s.as_str()) {
        return Err(vm.range_error(&format!("Value {s} out of range for option {name}")));
    }
    Ok(Some(s))
}

/// GetOption(options, name, "boolean", empty, default).
pub(crate) fn get_bool_option(
    vm: &mut Vm,
    opts: Option<ObjRef>,
    name: &str,
    default: Option<bool>,
) -> JsResult<Option<bool>> {
    let v = get_raw(vm, opts, name)?;
    if v.is_undefined() {
        return Ok(default);
    }
    Ok(Some(v.to_boolean()))
}

/// DefaultNumberOption (§9.2.15).
pub(crate) fn default_number_option(
    vm: &mut Vm,
    v: &Value,
    min: f64,
    max: f64,
    fallback: Option<f64>,
    name: &str,
) -> JsResult<Option<f64>> {
    if v.is_undefined() {
        return Ok(fallback);
    }
    let n = vm.to_number(v)?;
    if n.is_nan() || n < min || n > max {
        return Err(vm.range_error(&format!("{name} value is out of range.")));
    }
    Ok(Some(n.floor()))
}

/// GetNumberOption (§9.2.16).
pub(crate) fn get_number_option(
    vm: &mut Vm,
    opts: Option<ObjRef>,
    name: &str,
    min: f64,
    max: f64,
    fallback: Option<f64>,
) -> JsResult<Option<f64>> {
    let v = get_raw(vm, opts, name)?;
    default_number_option(vm, &v, min, max, fallback, name)
}

/// Validates a `-u-` keyword type value from an option (`type` production:
/// `(3*8alphanum) *("-" (3*8alphanum))`).
pub(crate) fn is_unicode_type(s: &str) -> bool {
    !s.is_empty()
        && s.split('-')
            .all(|p| (3..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Reads a locale-extension option (`calendar`, `numberingSystem`,
/// `collation`): must match the `type` production or RangeError.
pub(crate) fn get_type_option(
    vm: &mut Vm,
    opts: Option<ObjRef>,
    name: &str,
) -> JsResult<Option<String>> {
    let v = get_string_option(vm, opts, name, &[], None)?;
    if let Some(s) = &v
        && !is_unicode_type(s)
    {
        return Err(vm.range_error(&format!("Invalid {name} : {s}")));
    }
    Ok(v.map(|s| s.to_ascii_lowercase()))
}

/// Defines data property `name` = `v` on a resolvedOptions-style object.
pub(crate) fn put(vm: &mut Vm, o: ObjRef, name: &str, v: Value) {
    vm.define_value(o, name, v, attrs::WEC);
}

/// `put` for strings.
pub(crate) fn put_str(vm: &mut Vm, o: ObjRef, name: &str, v: &str) {
    put(vm, o, name, Value::str(v));
}

/// The canonical lower-cased BCP 47 language of a tag (for data lookups).
pub(crate) fn data_locale_of(tag: &str) -> Locale {
    Locale::try_from_str(tag).unwrap_or(Locale::UNKNOWN)
}

/// TransformCase (ECMA-402 §19.1.2.1): locale-sensitive case mapping for
/// languages with special rules (az, lt, tr; el for upper case). Returns
/// `None` when the locale-independent mapping applies.
pub(crate) fn transform_case(
    vm: &mut Vm,
    s: &[u16],
    locales: &Value,
    upper: bool,
) -> JsResult<Option<Vec<u16>>> {
    let requested = canonicalize_locale_list(vm, locales)?;
    let tag = requested.into_iter().next().unwrap_or_else(default_locale);
    let lang = data_locale_of(&tag).id.language;
    let special = matches!(lang.as_str(), "az" | "lt" | "tr") || (upper && lang.as_str() == "el");
    if !special {
        return Ok(None);
    }
    let Ok(text) = String::from_utf16(s) else {
        return Ok(None);
    };
    let cm = icu_casemap::CaseMapper::new();
    let li = icu_locale::LanguageIdentifier::from(lang);
    let out = if upper {
        cm.uppercase_to_string(&text, &li)
    } else {
        cm.lowercase_to_string(&text, &li)
    };
    Ok(Some(out.encode_utf16().collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structural_validity() {
        assert!(parse_language_tag("en-US").is_some());
        assert!(parse_language_tag("de-DE-u-co-phonebk").is_some());
        assert!(parse_language_tag("en_US").is_none());
        assert!(parse_language_tag("de-gregory-gregory").is_none());
        assert!(parse_language_tag("en-u-ca-gregory-u-nu-latn").is_none());
        assert!(parse_language_tag("x-private").is_none());
        assert!(parse_language_tag("root").is_none());
        assert!(parse_language_tag("abcd").is_none());
        assert!(parse_language_tag("").is_none());
    }

    #[test]
    fn canonicalization() {
        assert_eq!(canonicalize_tag("EN-us").as_deref(), Some("en-US"));
        assert_eq!(canonicalize_tag("iw").as_deref(), Some("he"));
        assert_eq!(
            canonicalize_tag("en-u-ca-islamicc").as_deref(),
            Some("en-u-ca-islamic-civil")
        );
    }

    #[test]
    fn availability() {
        assert_eq!(best_available_locale("de-DE").as_deref(), Some("de-DE"));
        assert_eq!(best_available_locale("zxx"), None);
        assert_eq!(
            best_available_locale("zh-Hans-CN").as_deref(),
            Some("zh-Hans-CN")
        );
        let r = resolve_locale(&["xx-YY".into(), "fr-CA".into()], &[], &[], |_, _| {
            Vec::new()
        });
        assert_eq!(r.locale, "fr-CA");
    }

    #[test]
    fn transliteration() {
        assert_eq!(transliterate_digits("12.5", "arab"), "١٢.٥");
        assert_eq!(transliterate_digits("10", "hanidec"), "一〇");
    }
}
