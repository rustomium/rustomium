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
    /// The order of printable ASCII under `collator`, when it is the root
    /// order with default options (see [`AsciiOrder`]).
    ascii: Option<Box<AsciiOrder>>,
}

/// The root collation order of printable ASCII (U+0020..U+007E) at the
/// default strength (tertiary, punctuation not ignored): each of these
/// characters has one collation element with its own primary weight, the
/// two cases of a letter sharing one; no two of them contract; their
/// secondary weights are all the same; and a lowercase letter's tertiary
/// weight is below its uppercase one's, the others' being common. So two
/// such strings compare as their sequences of primary ranks do, and when
/// those are equal, as the first characters that differ do (by case).
/// Built from the collator itself and checked against it
/// ([`AsciiOrder::build`]).
#[derive(Debug)]
struct AsciiOrder {
    /// Primary rank of each byte (`0`: not printable ASCII).
    primary: [u8; 128],
    /// Full rank of each byte (lowercase before uppercase).
    full: [u8; 128],
}

impl AsciiOrder {
    /// The order for `c`, if `c` sorts printable ASCII as described above.
    fn build(c: &CollatorBorrowed<'static>) -> Option<Self> {
        let mut chars: Vec<u16> = (0x20u16..0x7F).collect();
        chars.sort_by(|a, b| c.compare_utf16(&[*a], &[*b]));
        let mut primary = [0u8; 128];
        let mut full = [0u8; 128];
        let mut rank = 0u8;
        for (k, &ch) in chars.iter().enumerate() {
            if k > 0 {
                let prev = chars[k - 1];
                // Primary-equal characters let a later primary difference
                // decide.
                let same = c.compare_utf16(&[prev, 0x62], &[ch, 0x61]) == Ordering::Greater;
                let tied = c.compare_utf16(&[prev], &[ch]) != Ordering::Less;
                if tied {
                    return None;
                }
                if !same {
                    rank += 1;
                }
            }
            primary[ch as usize] = rank + 1;
            full[ch as usize] = k as u8 + 1;
        }
        let order = Self { primary, full };
        // Only letters share a primary weight, by case, lowercase first.
        for ch in 0x20u16..0x7F {
            let lower = (ch as u8).to_ascii_lowercase();
            let alone = chars
                .iter()
                .filter(|&&o| order.primary[o as usize] == order.primary[ch as usize])
                .count();
            let expect = if (ch as u8).is_ascii_alphabetic() {
                2
            } else {
                1
            };
            if alone != expect || order.primary[lower as usize] != order.primary[ch as usize] {
                return None;
            }
            if (ch as u8).is_ascii_uppercase()
                && order.full[lower as usize] > order.full[ch as usize]
            {
                return None;
            }
        }
        // The model against the collator on strings where primary,
        // tertiary and length differences compete.
        let samples: [&[u8]; 16] = [
            b"a", b"A", b"ab", b"Ab", b"aB", b"AB", b"a b", b"a-b", b"a1", b"A1", b"b", b"B",
            b"ba", b"bA", b"1a", b"-a",
        ];
        for x in samples {
            for y in samples {
                let (xu, yu): (Vec<u16>, Vec<u16>) = (
                    x.iter().map(|&b| u16::from(b)).collect(),
                    y.iter().map(|&b| u16::from(b)).collect(),
                );
                if order.compare(&xu, &yu) != Some(c.compare_utf16(&xu, &yu)) {
                    return None;
                }
            }
        }
        Some(order)
    }

    /// The order of `a` and `b` if both are printable ASCII.
    fn compare(&self, a: &[u16], b: &[u16]) -> Option<Ordering> {
        let rank = |u: u16| -> Option<usize> {
            let r = *self.primary.get(u as usize)?;
            (r != 0).then_some(u as usize)
        };
        let mut tertiary = Ordering::Equal;
        let n = a.len().min(b.len());
        for k in 0..n {
            let (x, y) = (a[k], b[k]);
            if x == y {
                rank(x)?;
                continue;
            }
            let (x, y) = (rank(x)?, rank(y)?);
            match self.primary[x].cmp(&self.primary[y]) {
                Ordering::Equal => {
                    if tertiary == Ordering::Equal {
                        tertiary = self.full[x].cmp(&self.full[y]);
                    }
                }
                o => {
                    // The rest must still be printable ASCII.
                    a[k + 1..]
                        .iter()
                        .chain(&b[k + 1..])
                        .try_for_each(|&u| rank(u).map(drop))?;
                    return Some(o);
                }
            }
        }
        a[n..]
            .iter()
            .chain(&b[n..])
            .try_for_each(|&u| rank(u).map(drop))?;
        Some(a.len().cmp(&b.len()).then(tertiary))
    }
}

impl CollatorData {
    fn compare(&self, a: &[u16], b: &[u16]) -> f64 {
        let o = match &self.collator {
            Some(c) => match self.ascii.as_ref().and_then(|t| t.compare(a, b)) {
                Some(o) => o,
                None => c.compare_utf16(a, b),
            },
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
    // The ASCII table for the root order with the default options (other
    // languages may tailor ASCII, e.g. contractions in "cs").
    let lang = r.data_locale.id.language.as_str();
    let plain = usage == "sort"
        && collation == "default"
        && case_first == "false"
        && !numeric
        && sensitivity == "variant"
        && !ignore_punctuation
        && matches!(lang, "en" | "und" | "");
    let ascii = match &collator {
        Some(c) if plain => AsciiOrder::build(c).map(Box::new),
        _ => None,
    };
    Ok(CollatorData {
        locale: r.locale,
        usage,
        sensitivity,
        ignore_punctuation,
        collation,
        numeric,
        case_first,
        collator,
        ascii,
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
    fn ascii_order_matches_the_collator() {
        let c =
            CollatorBorrowed::try_new(CollatorPreferences::default(), CollatorOptions::default())
                .expect("root collator");
        let t = AsciiOrder::build(&c).expect("root sorts ASCII as modelled");
        // Every pair of strings of up to two printable characters, over a
        // spread of characters.
        let set: Vec<u16> = b" !-.09:@AZ[_`az{~Bb"
            .iter()
            .map(|&b| u16::from(b))
            .collect();
        let mut strs: Vec<Vec<u16>> = vec![Vec::new()];
        for &x in &set {
            strs.push(vec![x]);
            for &y in &set {
                strs.push(vec![x, y]);
            }
        }
        for a in &strs {
            for b in &strs {
                assert_eq!(t.compare(a, b), Some(c.compare_utf16(a, b)), "{a:?} {b:?}");
            }
        }
        assert_eq!(t.compare(&[0x61, 0xE9], &[0x61]), None);
        assert_eq!(t.compare(&[0x61, 0x09], &[0x61]), None);
    }

    #[test]
    fn collations() {
        let de: Locale = "de".parse().unwrap_or(Locale::UNKNOWN);
        assert_eq!(collations_for(&de), ["emoji", "eor", "phonebk"]);
    }
}
