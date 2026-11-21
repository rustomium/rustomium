//! `Intl.Locale` (ECMA-402 §14).

use icu_locale::extensions::unicode::{Key, Value as UValue};
use icu_locale::subtags::{Language, Region, Script, Variant};
use icu_locale::{LanguageIdentifier, Locale, LocaleDirectionality, LocaleExpander};
use oxide_js_vm::{CallCtx, HostClass, JsResult, ObjRef, Value, Vm};

use super::{
    alloc_intl, canonicalize_locale, coerce_options_to_object, data_of, get_bool_option, get_raw,
    get_string_option, parse_language_tag, put, this_data,
};

pub(crate) static CLASS: HostClass = HostClass {
    name: "Intl.Locale",
    parent: None,
    exotic: None,
};

const PROTO: &str = "Intl.Locale.prototype";

/// `[[Locale]]` of an `Intl.Locale` (canonical tag).
#[derive(Debug)]
pub(crate) struct LocaleData {
    tag: String,
}

/// The tag of an `Intl.Locale` object.
pub(crate) fn locale_tag_of(vm: &Vm, v: &Value) -> Option<String> {
    data_of::<LocaleData>(vm, v, &CLASS).map(|d| d.tag.clone())
}

fn parsed(tag: &str) -> Locale {
    Locale::try_from_str(tag).unwrap_or(Locale::UNKNOWN)
}

fn this_locale(vm: &mut Vm, c: &CallCtx<'_>, method: &str) -> JsResult<Locale> {
    let d = this_data::<LocaleData>(vm, &c.this, &CLASS, method)?;
    Ok(parsed(&d.tag))
}

fn keyword(loc: &Locale, key: &str) -> Option<String> {
    let k = Key::try_from_str(key).ok()?;
    loc.extensions
        .unicode
        .keywords
        .get(&k)
        .map(|v| v.to_string())
}

pub(super) fn init(vm: &mut Vm, intl: ObjRef) {
    let proto = vm.new_object();
    vm.intrinsics_mut().extra.insert(PROTO, proto);
    let c = vm.new_native("Locale", 1, construct, true);
    vm.define_value(c, "prototype", Value::Object(proto), 0);
    vm.define_value(
        proto,
        "constructor",
        Value::Object(c),
        oxide_js_vm::shape::attrs::WC,
    );
    vm.define_value(
        intl,
        "Locale",
        Value::Object(c),
        oxide_js_vm::shape::attrs::WC,
    );
    crate::util::to_string_tag(vm, proto, "Intl.Locale");

    vm.define_method(proto, "toString", 0, |vm, c| {
        let d = this_data::<LocaleData>(vm, &c.this, &CLASS, "Intl.Locale.prototype.toString")?;
        Ok(Value::str(&d.tag))
    });
    vm.define_method(proto, "maximize", 0, |vm, c| {
        let mut loc = this_locale(vm, c, "Intl.Locale.prototype.maximize")?;
        maximize(&mut loc.id);
        new_locale_value(vm, loc)
    });
    vm.define_method(proto, "minimize", 0, |vm, c| {
        let mut loc = this_locale(vm, c, "Intl.Locale.prototype.minimize")?;
        maximize(&mut loc.id);
        LocaleExpander::new_extended().minimize(&mut loc.id);
        new_locale_value(vm, loc)
    });
    vm.define_getter(
        proto,
        "baseName",
        |vm, c| {
            let loc = this_locale(vm, c, "Intl.Locale.prototype.baseName")?;
            Ok(Value::str(&loc.id.to_string()))
        },
        None,
    );
    macro_rules! kw_getter {
        ($name:literal, $key:literal) => {
            vm.define_getter(
                proto,
                $name,
                |vm, c| {
                    let loc = this_locale(vm, c, concat!("Intl.Locale.prototype.", $name))?;
                    Ok(keyword(&loc, $key).map_or(Value::Undefined, |v| Value::str(&v)))
                },
                None,
            );
        };
    }
    kw_getter!("calendar", "ca");
    kw_getter!("caseFirst", "kf");
    kw_getter!("collation", "co");
    kw_getter!("firstDayOfWeek", "fw");
    kw_getter!("hourCycle", "hc");
    kw_getter!("numberingSystem", "nu");
    vm.define_getter(
        proto,
        "numeric",
        |vm, c| {
            let loc = this_locale(vm, c, "Intl.Locale.prototype.numeric")?;
            Ok(Value::Bool(matches!(
                keyword(&loc, "kn").as_deref(),
                Some("" | "true")
            )))
        },
        None,
    );
    vm.define_getter(
        proto,
        "language",
        |vm, c| {
            let loc = this_locale(vm, c, "Intl.Locale.prototype.language")?;
            Ok(Value::str(loc.id.language.as_str()))
        },
        None,
    );
    vm.define_getter(
        proto,
        "script",
        |vm, c| {
            let loc = this_locale(vm, c, "Intl.Locale.prototype.script")?;
            Ok(loc
                .id
                .script
                .map_or(Value::Undefined, |s| Value::str(s.as_str())))
        },
        None,
    );
    vm.define_getter(
        proto,
        "region",
        |vm, c| {
            let loc = this_locale(vm, c, "Intl.Locale.prototype.region")?;
            Ok(loc
                .id
                .region
                .map_or(Value::Undefined, |s| Value::str(s.as_str())))
        },
        None,
    );
    vm.define_getter(
        proto,
        "variants",
        |vm, c| {
            let loc = this_locale(vm, c, "Intl.Locale.prototype.variants")?;
            if loc.id.variants.is_empty() {
                return Ok(Value::Undefined);
            }
            let v: Vec<String> = loc.id.variants.iter().map(|v| v.to_string()).collect();
            Ok(Value::str(&v.join("-")))
        },
        None,
    );
    vm.define_method(proto, "getCalendars", 0, |vm, c| {
        let loc = this_locale(vm, c, "Intl.Locale.prototype.getCalendars")?;
        let list = match keyword(&loc, "ca") {
            Some(ca) => vec![ca],
            None => calendars_for_region(&region_of(&loc)),
        };
        Ok(str_array(vm, &list))
    });
    vm.define_method(proto, "getCollations", 0, |vm, c| {
        let loc = this_locale(vm, c, "Intl.Locale.prototype.getCollations")?;
        let list = match keyword(&loc, "co") {
            Some(co) => vec![co],
            None => super::collator::collations_for(&loc),
        };
        Ok(str_array(vm, &list))
    });
    vm.define_method(proto, "getHourCycles", 0, |vm, c| {
        let loc = this_locale(vm, c, "Intl.Locale.prototype.getHourCycles")?;
        let list = match keyword(&loc, "hc") {
            Some(hc) => vec![hc],
            None => vec![default_hour_cycle(&loc).to_string()],
        };
        Ok(str_array(vm, &list))
    });
    vm.define_method(proto, "getNumberingSystems", 0, |vm, c| {
        let loc = this_locale(vm, c, "Intl.Locale.prototype.getNumberingSystems")?;
        let list = match keyword(&loc, "nu") {
            Some(nu) => vec![nu],
            None => vec![super::default_numbering_system(&loc).to_string()],
        };
        Ok(str_array(vm, &list))
    });
    vm.define_method(proto, "getTimeZones", 0, |vm, c| {
        let loc = this_locale(vm, c, "Intl.Locale.prototype.getTimeZones")?;
        let Some(region) = loc.id.region else {
            return Ok(Value::Undefined);
        };
        let list = super::tz::time_zones_for_region(region.as_str());
        Ok(str_array(vm, &list))
    });
    vm.define_method(proto, "getTextInfo", 0, |vm, c| {
        let loc = this_locale(vm, c, "Intl.Locale.prototype.getTextInfo")?;
        let o = vm.new_object();
        let dir = match direction(&loc) {
            Some(true) => Value::str("rtl"),
            Some(false) => Value::str("ltr"),
            None => Value::Undefined,
        };
        put(vm, o, "direction", dir);
        Ok(Value::Object(o))
    });
    vm.define_method(proto, "getWeekInfo", 0, |vm, c| {
        let loc = this_locale(vm, c, "Intl.Locale.prototype.getWeekInfo")?;
        let (first, weekend) = week_info(&loc);
        let o = vm.new_object();
        put(vm, o, "firstDay", Value::Number(f64::from(first)));
        let w: Vec<Value> = weekend
            .into_iter()
            .map(|d| Value::Number(f64::from(d)))
            .collect();
        let arr = vm.new_array(w);
        put(vm, o, "weekend", Value::Object(arr));
        Ok(Value::Object(o))
    });
}

fn str_array(vm: &mut Vm, list: &[String]) -> Value {
    let vals = list.iter().map(|s| Value::str(s)).collect();
    Value::Object(vm.new_array(vals))
}

fn new_locale_value(vm: &mut Vm, loc: Locale) -> JsResult<Value> {
    let o = alloc_intl(
        vm,
        None,
        PROTO,
        &CLASS,
        LocaleData {
            tag: loc.to_string(),
        },
    )?;
    Ok(Value::Object(o))
}

/// Likely-subtags maximization, mapping a bare `und` to `en-Latn-US`.
pub(crate) fn maximize(id: &mut LanguageIdentifier) {
    LocaleExpander::new_extended().maximize(id);
    if id.language.is_unknown() {
        // UTS 35 `und` fallback (en-Latn-US).
        if let Ok(l) = Language::try_from_str("en") {
            id.language = l;
        }
        if id.script.is_none() {
            id.script = Script::try_from_str("Latn").ok();
        }
        if id.region.is_none() {
            id.region = Region::try_from_str("US").ok();
        }
    }
}

/// The region of `loc`, or its likely region.
pub(crate) fn region_of(loc: &Locale) -> String {
    if let Some(r) = keyword(loc, "rg")
        && r.len() >= 3
        && r[..2].bytes().all(|b| b.is_ascii_alphabetic())
    {
        return r[..2].to_ascii_uppercase();
    }
    if let Some(r) = loc.id.region {
        return r.to_string();
    }
    if let Some(r) = keyword(loc, "sd")
        && r.len() >= 3
        && r[..2].bytes().all(|b| b.is_ascii_alphabetic())
    {
        return r[..2].to_ascii_uppercase();
    }
    let mut id = loc.id.clone();
    LocaleExpander::new_extended().maximize(&mut id);
    id.region
        .map_or_else(|| "US".to_string(), |r| r.to_string())
}

pub(crate) fn calendars_for_region(region: &str) -> Vec<String> {
    let l: &[&str] = match region {
        "TH" => &["buddhist", "gregory"],
        "JP" => &["gregory", "japanese"],
        "TW" => &["gregory", "roc"],
        "IR" => &[
            "persian",
            "gregory",
            "islamic",
            "islamic-civil",
            "islamic-tbla",
        ],
        "AF" => &[
            "persian",
            "gregory",
            "islamic",
            "islamic-civil",
            "islamic-tbla",
        ],
        "SA" => &["islamic-umalqura", "gregory", "islamic", "islamic-rgsa"],
        "IL" => &[
            "gregory",
            "hebrew",
            "islamic",
            "islamic-civil",
            "islamic-tbla",
        ],
        "CN" | "CX" | "HK" | "MO" | "SG" => &["gregory", "chinese"],
        "KR" => &["gregory", "dangi"],
        "IN" => &["gregory", "indian"],
        "EG" => &[
            "gregory",
            "coptic",
            "islamic",
            "islamic-civil",
            "islamic-tbla",
        ],
        "ET" => &["gregory", "ethiopic"],
        "AE" | "BH" | "DJ" | "DZ" | "EH" | "ER" | "IQ" | "JO" | "KM" | "KW" | "LB" | "LY"
        | "MA" | "MR" | "OM" | "PS" | "QA" | "SD" | "SY" | "TD" | "TN" | "YE" => {
            &["gregory", "islamic", "islamic-civil", "islamic-tbla"]
        }
        _ => &["gregory"],
    };
    l.iter().map(|s| s.to_string()).collect()
}

/// Regions whose preferred hour cycle is 12-hour (CLDR timeData).
const H12_REGIONS: &[&str] = &[
    "AE", "AG", "AL", "AS", "AU", "BB", "BD", "BH", "BM", "BN", "BS", "BT", "CA", "CO", "DJ", "DM",
    "DZ", "EG", "EH", "ER", "FJ", "FM", "GD", "GH", "GM", "GU", "GY", "HK", "IN", "IQ", "JM", "JO",
    "KI", "KN", "KR", "KW", "KY", "LB", "LC", "LR", "LS", "LY", "MH", "MO", "MP", "MR", "MW", "MY",
    "NA", "NZ", "OM", "PG", "PH", "PK", "PR", "PS", "PW", "QA", "SA", "SB", "SD", "SG", "SL", "SO",
    "SS", "SY", "SZ", "TC", "TD", "TN", "TO", "TT", "TW", "UM", "US", "VC", "VG", "VI", "VU", "WS",
    "YE", "ZM",
];

/// The default hour cycle (`h11`/`h12`/`h23`) of `loc`.
pub(crate) fn default_hour_cycle(loc: &Locale) -> &'static str {
    let region = region_of(loc);
    let lang = loc.id.language.as_str();
    // Language-region entries of CLDR timeData take precedence.
    if lang == "ja" || (lang == "fr" && region == "CA") || (lang == "ku" && region == "SY") {
        return "h23";
    }
    if H12_REGIONS.contains(&region.as_str()) {
        "h12"
    } else {
        "h23"
    }
}

const RTL_SCRIPTS: &[&str] = &[
    "Adlm", "Arab", "Hebr", "Mand", "Mend", "Nkoo", "Rohg", "Samr", "Syrc", "Thaa", "Yezi", "Nbat",
    "Palm", "Phnx", "Avst", "Khar", "Mani", "Narb", "Sarb", "Sogd", "Chrs", "Elym", "Hatr", "Lydi",
    "Ougr", "Orkh", "Prti", "Phli", "Phlp", "Cprt", "Armi", "Hung",
];

/// Text direction: `Some(true)` = RTL, `Some(false)` = LTR, `None` = unknown.
fn direction(loc: &Locale) -> Option<bool> {
    let script = match loc.id.script {
        Some(s) => s,
        None => {
            let mut id = loc.id.clone();
            maximize(&mut id);
            id.script?
        }
    };
    let s = script.as_str();
    if RTL_SCRIPTS.contains(&s) || s == "Aran" {
        return Some(true);
    }
    if matches!(
        s,
        "Zyyy" | "Zinh" | "Zxxx" | "Zzzz" | "Zmth" | "Zsye" | "Zsym"
    ) || (s.as_bytes()[0] == b'Q' && s.as_bytes()[1] == b'a')
        || s == "Aaaa"
    {
        return None;
    }
    let mut id = LanguageIdentifier::from(Language::UNKNOWN);
    id.script = Some(script);
    let dir = LocaleDirectionality::new_extended();
    match dir.get(&id) {
        Some(icu_locale::Direction::RightToLeft) => Some(true),
        Some(icu_locale::Direction::LeftToRight) => Some(false),
        _ => None,
    }
}

fn week_info(loc: &Locale) -> (u8, Vec<u8>) {
    let mut wl = loc.clone();
    // `fw` handled below; ICU4X also understands it but values may be numeric.
    let fw = keyword(loc, "fw");
    if let Ok(k) = Key::try_from_str("fw") {
        wl.extensions.unicode.keywords.remove(k);
    }
    let prefs: icu_calendar::week::WeekPreferences = (&wl).into();
    let (mut first, mut weekend) = match icu_calendar::week::WeekInformation::try_new(prefs) {
        Ok(w) => {
            let first = w.first_weekday as u8;
            let mut we: Vec<u8> = w.weekend().map(|d| d as u8).collect();
            we.sort_unstable();
            (first, we)
        }
        Err(_) => (1, vec![6, 7]),
    };
    if let Some(d) = fw.as_deref().and_then(weekday_number) {
        first = d;
    }
    weekend.dedup();
    if first == 0 {
        first = 7;
    }
    (first, weekend)
}

fn weekday_number(s: &str) -> Option<u8> {
    Some(match s {
        "mon" => 1,
        "tue" => 2,
        "wed" => 3,
        "thu" => 4,
        "fri" => 5,
        "sat" => 6,
        "sun" => 7,
        _ => return None,
    })
}

/// WeekdayToString: numeric weekdays to their `fw` names.
fn weekday_to_string(s: &str) -> String {
    match s {
        "0" | "7" => "sun",
        "1" => "mon",
        "2" => "tue",
        "3" => "wed",
        "4" => "thu",
        "5" => "fri",
        "6" => "sat",
        other => other,
    }
    .to_string()
}

fn construct(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Constructor Intl.Locale requires 'new'"));
    };
    let tag_v = c.arg(0);
    if !matches!(tag_v, Value::String(_) | Value::Object(_)) {
        return Err(
            vm.type_error("First argument to Intl.Locale constructor can't be empty or missing")
        );
    }
    let tag = match locale_tag_of(vm, &tag_v) {
        Some(t) => t,
        None => vm.to_string(&tag_v)?.to_rust_string(),
    };
    let opts = coerce_options_to_object(vm, &c.arg(1))?;
    // ApplyOptionsToTag.
    let Some(parsed_tag) = parse_language_tag(&tag) else {
        return Err(vm.range_error(&format!("Incorrect locale information provided: {tag}")));
    };
    let language = get_string_option(vm, opts, "language", &[], None)?;
    if let Some(l) = &language
        && (!is_language_subtag(l) || Language::try_from_str(l).is_err())
    {
        return Err(vm.range_error(&format!("Invalid language: {l}")));
    }
    let script = get_string_option(vm, opts, "script", &[], None)?;
    if let Some(s) = &script
        && (s.len() != 4 || Script::try_from_str(s).is_err())
    {
        return Err(vm.range_error(&format!("Invalid script: {s}")));
    }
    let region = get_string_option(vm, opts, "region", &[], None)?;
    if let Some(r) = &region
        && Region::try_from_str(r).is_err()
    {
        return Err(vm.range_error(&format!("Invalid region: {r}")));
    }
    let variants = get_string_option(vm, opts, "variants", &[], None)?;
    let mut parsed_variants: Option<Vec<Variant>> = None;
    if let Some(v) = &variants {
        let mut out: Vec<Variant> = Vec::new();
        for p in v.split('-') {
            let Ok(var) = Variant::try_from_str(p) else {
                return Err(vm.range_error(&format!("Invalid variants: {v}")));
            };
            if out.contains(&var) {
                return Err(vm.range_error(&format!("Invalid variants: {v}")));
            }
            out.push(var);
        }
        if v.is_empty() || out.is_empty() {
            return Err(vm.range_error(&format!("Invalid variants: {v}")));
        }
        parsed_variants = Some(out);
    }
    let mut loc = canonicalize_locale(parsed_tag);
    if let Some(l) = &language
        && let Ok(l) = Language::try_from_str(l)
    {
        loc.id.language = l;
    }
    if let Some(s) = &script
        && let Ok(s) = Script::try_from_str(s)
    {
        loc.id.script = Some(s);
    }
    if let Some(r) = &region
        && let Ok(r) = Region::try_from_str(r)
    {
        loc.id.region = Some(r);
    }
    if let Some(vs) = parsed_variants {
        let mut vs = vs;
        vs.sort();
        loc.id.variants = icu_locale::subtags::Variants::from_vec_unchecked(vs);
    }
    let mut loc = canonicalize_locale(loc);

    // ApplyUnicodeExtensionToTag.
    let mut sets: Vec<(&str, String)> = Vec::new();
    let ca = get_type_opt(vm, opts, "calendar")?;
    if let Some(v) = ca {
        sets.push(("ca", v));
    }
    let co = get_type_opt(vm, opts, "collation")?;
    if let Some(v) = co {
        sets.push(("co", v));
    }
    let fw_raw = get_raw(vm, opts, "firstDayOfWeek")?;
    if !fw_raw.is_undefined() {
        let s = vm.to_string(&fw_raw)?.to_rust_string();
        let s = weekday_to_string(&s);
        if !super::is_unicode_type(&s) {
            return Err(vm.range_error(&format!("Invalid firstDayOfWeek: {s}")));
        }
        sets.push(("fw", s.to_ascii_lowercase()));
    }
    let hc = get_string_option(vm, opts, "hourCycle", &["h11", "h12", "h23", "h24"], None)?;
    if let Some(v) = hc {
        sets.push(("hc", v));
    }
    let kf = get_string_option(vm, opts, "caseFirst", &["upper", "lower", "false"], None)?;
    if let Some(v) = kf {
        sets.push(("kf", v));
    }
    let kn = get_bool_option(vm, opts, "numeric", None)?;
    if let Some(v) = kn {
        sets.push(("kn", if v { "true".into() } else { "false".into() }));
    }
    let nu = get_type_opt(vm, opts, "numberingSystem")?;
    if let Some(v) = nu {
        sets.push(("nu", v));
    }
    for (k, v) in sets {
        if let (Ok(k), Ok(val)) = (
            Key::try_from_str(k),
            UValue::try_from_str(if v == "true" { "" } else { &v }),
        ) {
            loc.extensions.unicode.keywords.set(k, val);
        }
    }
    let loc = canonicalize_locale(loc);
    let o = alloc_intl(
        vm,
        Some(nt),
        PROTO,
        &CLASS,
        LocaleData {
            tag: loc.to_string(),
        },
    )?;
    Ok(Value::Object(o))
}

fn is_language_subtag(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_alphabetic()) && matches!(s.len(), 2 | 3 | 5..=8)
}

fn get_type_opt(vm: &mut Vm, opts: Option<ObjRef>, name: &str) -> JsResult<Option<String>> {
    let v = get_string_option(vm, opts, name, &[], None)?;
    if let Some(s) = &v
        && !super::is_unicode_type(s)
    {
        return Err(vm.range_error(&format!("Invalid {name}: {s}")));
    }
    Ok(v.map(|s| s.to_ascii_lowercase()))
}

/// The language identifier of a locale tag (for data lookups).
#[allow(dead_code)]
pub(crate) fn langid_of(tag: &str) -> LanguageIdentifier {
    parsed(tag).id
}
