//! `Intl.NumberFormat` (ECMA-402 §15), `Number.prototype.toLocaleString`
//! and `BigInt.prototype.toLocaleString`.
//!
//! Rounding is done by [`super::decimal`]; digits, grouping and separators
//! by ICU4X's `DecimalFormatter`; percent, currency, unit and compact
//! patterns come from the ICU4X data structs and are assembled here so that
//! `formatToParts` can label every piece.

use std::fmt;

use fixed_decimal::{Decimal, Sign, UnsignedDecimal};
use icu_decimal::options::{DecimalFormatterOptions, GroupingStrategy};
use icu_decimal::{DecimalFormatter, DecimalFormatterPreferences};
use icu_locale::Locale;
use icu_locale::extensions::unicode::{Key, Value as UValue};
use icu_pattern::{DoublePlaceholderKey, PatternItem};
use icu_plurals::{PluralOperands, PluralRules, PluralRulesPreferences};
use icu_provider::prelude::*;
use oxide_js_vm::{CallCtx, HostClass, JsResult, ObjRef, PropertyKey, Value, Vm};
use writeable::{Part, PartsWrite, Writeable};

use super::decimal::{
    DigitOptions, MathValue, put_digit_props, put_rounding_props, round_decimal, set_digit_options,
    to_intl_mv,
};
use super::{
    alloc_intl, canonicalize_locale_list, coerce_options_to_object, data_of, get_raw,
    get_string_option, get_type_option, host_slot, is_numbering_system, make_service, put, put_str,
    resolve_locale, set_host_slot, this_data,
};

pub(crate) static CLASS: HostClass = HostClass {
    name: "Intl.NumberFormat",
    parent: None,
    exotic: None,
};

const PROTO: &str = "Intl.NumberFormat.prototype";

/// ISO 4217 currencies (current and historic) with CLDR display names, for
/// `Intl.supportedValuesOf("currency")`.
pub(crate) const CURRENCIES: &[&str] = &[
    "ADP", "AED", "AFA", "AFN", "ALK", "ALL", "AMD", "ANG", "AOA", "AOK", "AON", "AOR", "ARA",
    "ARL", "ARM", "ARP", "ARS", "ATS", "AUD", "AWG", "AZM", "AZN", "BAD", "BAM", "BAN", "BBD",
    "BDT", "BEC", "BEF", "BEL", "BGL", "BGM", "BGN", "BGO", "BHD", "BIF", "BMD", "BND", "BOB",
    "BOL", "BOP", "BOV", "BRB", "BRC", "BRE", "BRL", "BRN", "BRR", "BRZ", "BSD", "BTN", "BUK",
    "BWP", "BYB", "BYN", "BYR", "BZD", "CAD", "CDF", "CHE", "CHF", "CHW", "CLE", "CLF", "CLP",
    "CNH", "CNY", "COP", "COU", "CRC", "CSD", "CSK", "CUC", "CUP", "CVE", "CYP", "CZK", "DDM",
    "DEM", "DJF", "DKK", "DOP", "DZD", "ECS", "ECV", "EEK", "EGP", "ERN", "ESA", "ESB", "ESP",
    "ETB", "EUR", "FIM", "FJD", "FKP", "FRF", "GBP", "GEK", "GEL", "GHC", "GHS", "GIP", "GMD",
    "GNF", "GNS", "GQE", "GRD", "GTQ", "GWE", "GWP", "GYD", "HKD", "HNL", "HRD", "HRK", "HTG",
    "HUF", "IDR", "IEP", "ILP", "ILR", "ILS", "INR", "IQD", "IRR", "ISJ", "ISK", "ITL", "JMD",
    "JOD", "JPY", "KES", "KGS", "KHR", "KMF", "KPW", "KRH", "KRO", "KRW", "KWD", "KYD", "KZT",
    "LAK", "LBP", "LKR", "LRD", "LSL", "LTL", "LTT", "LUC", "LUF", "LUL", "LVL", "LVR", "LYD",
    "MAD", "MAF", "MCF", "MDC", "MDL", "MGA", "MGF", "MKD", "MKN", "MLF", "MMK", "MNT", "MOP",
    "MRO", "MRU", "MTL", "MTP", "MUR", "MVP", "MVR", "MWK", "MXN", "MXP", "MXV", "MYR", "MZE",
    "MZM", "MZN", "NAD", "NGN", "NIC", "NIO", "NLG", "NOK", "NPR", "NZD", "OMR", "PAB", "PEI",
    "PEN", "PES", "PGK", "PHP", "PKR", "PLN", "PLZ", "PTE", "PYG", "QAR", "RHD", "ROL", "RON",
    "RSD", "RUB", "RUR", "RWF", "SAR", "SBD", "SCR", "SDD", "SDG", "SDP", "SEK", "SGD", "SHP",
    "SIT", "SKK", "SLE", "SLL", "SOS", "SRD", "SRG", "SSP", "STD", "STN", "SUR", "SVC", "SYP",
    "SZL", "THB", "TJR", "TJS", "TMM", "TMT", "TND", "TOP", "TPE", "TRL", "TRY", "TTD", "TWD",
    "TZS", "UAH", "UAK", "UGS", "UGX", "USD", "USN", "USS", "UYI", "UYP", "UYU", "UYW", "UZS",
    "VEB", "VED", "VEF", "VES", "VND", "VNN", "VUV", "WST", "XAF", "XAG", "XAU", "XBA", "XBB",
    "XBC", "XBD", "XCD", "XCG", "XDR", "XEU", "XFO", "XFU", "XOF", "XPD", "XPF", "XPT", "XRE",
    "XSU", "XTS", "XUA", "XXX", "YDD", "YER", "YUD", "YUM", "YUN", "YUR", "ZAL", "ZAR", "ZMK",
    "ZMW", "ZRN", "ZRZ", "ZWD", "ZWG", "ZWL", "ZWR",
];

/// Sanctioned single units (ECMA-402 Table 2), sorted.
pub(crate) const SANCTIONED_UNITS: &[&str] = &[
    "acre",
    "bit",
    "byte",
    "celsius",
    "centimeter",
    "day",
    "degree",
    "fahrenheit",
    "fluid-ounce",
    "foot",
    "gallon",
    "gigabit",
    "gigabyte",
    "gram",
    "hectare",
    "hour",
    "inch",
    "kilobit",
    "kilobyte",
    "kilogram",
    "kilometer",
    "liter",
    "megabit",
    "megabyte",
    "meter",
    "microsecond",
    "mile",
    "mile-scandinavian",
    "milliliter",
    "millimeter",
    "millisecond",
    "minute",
    "month",
    "nanosecond",
    "ounce",
    "percent",
    "petabyte",
    "pound",
    "second",
    "stone",
    "terabit",
    "terabyte",
    "week",
    "yard",
    "year",
];

/// IsWellFormedCurrencyCode.
fn is_well_formed_currency(c: &str) -> bool {
    c.len() == 3 && c.bytes().all(|b| b.is_ascii_alphabetic())
}

/// IsWellFormedUnitIdentifier.
pub(crate) fn is_well_formed_unit(u: &str) -> bool {
    if SANCTIONED_UNITS.contains(&u) {
        return true;
    }
    match u.split_once("-per-") {
        Some((a, b)) => SANCTIONED_UNITS.contains(&a) && SANCTIONED_UNITS.contains(&b),
        None => false,
    }
}

/// The `useGrouping` setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Grouping {
    False,
    Auto,
    Always,
    Min2,
}

impl Grouping {
    fn strategy(&self) -> GroupingStrategy {
        match self {
            Grouping::False => GroupingStrategy::Never,
            Grouping::Auto => GroupingStrategy::Auto,
            Grouping::Always => GroupingStrategy::Always,
            Grouping::Min2 => GroupingStrategy::Min2,
        }
    }
}

/// The resolved state of a number format.
#[derive(Debug)]
pub(crate) struct NumberFormatData {
    pub(crate) locale: String,
    data_locale: Locale,
    pub(crate) numbering_system: String,
    pub(crate) style: String,
    currency: Option<String>,
    currency_display: String,
    currency_sign: String,
    unit: Option<String>,
    unit_display: String,
    pub(crate) digits: DigitOptions,
    use_grouping: Grouping,
    notation: String,
    compact_display: String,
    sign_display: String,
    formatter: Option<DecimalFormatter>,
    plurals: Option<PluralRules>,
}

/// A formatted piece: `(type, value)`.
pub(crate) type FmtPart = (&'static str, String);

// ------------------------------------------------------------ parts sink

#[derive(Default)]
struct PartsSink {
    s: String,
    spans: Vec<(usize, usize, &'static str)>,
}

impl fmt::Write for PartsSink {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.s.push_str(s);
        Ok(())
    }
}

impl PartsWrite for PartsSink {
    type SubPartsWrite = PartsSink;
    fn with_part(
        &mut self,
        part: Part,
        mut f: impl FnMut(&mut Self::SubPartsWrite) -> fmt::Result,
    ) -> fmt::Result {
        let start = self.s.len();
        f(self)?;
        self.spans.push((start, self.s.len(), part.value));
        Ok(())
    }
}

/// Renders a writeable into labelled parts (innermost label wins; text
/// outside every part is a "literal").
pub(crate) fn writeable_parts(
    w: &impl Writeable,
    map: fn(&'static str) -> &'static str,
) -> Vec<FmtPart> {
    let mut sink = PartsSink::default();
    let _ = w.write_to_parts(&mut sink);
    let mut out: Vec<FmtPart> = Vec::new();
    for (i, ch) in sink.s.char_indices() {
        let ty = sink
            .spans
            .iter()
            .find(|(s, e, _)| *s <= i && i < *e)
            .map_or("literal", |(_, _, t)| map(t));
        match out.last_mut() {
            Some((t, v)) if *t == ty && ty != "group" => v.push(ch),
            _ => out.push((ty, ch.to_string())),
        }
    }
    out
}

/// Concatenates part values.
pub(crate) fn join_parts(parts: &[FmtPart]) -> String {
    parts.iter().map(|(_, v)| v.as_str()).collect()
}

// ------------------------------------------------------------ data

fn data_locale(loc: &Locale) -> DataLocale {
    DataLocale::from(loc)
}

fn load_attr<M: DataMarker>(
    provider: &impl DataProvider<M>,
    attrs: &str,
    loc: &Locale,
) -> Option<DataPayload<M>> {
    let dl = data_locale(loc);
    let a = DataMarkerAttributes::try_from_str(attrs).ok()?;
    let mut md = DataRequestMetadata::default();
    md.silent = true;
    provider
        .load(DataRequest {
            id: DataIdentifierBorrowed::for_marker_attributes_and_locale(a, &dl),
            metadata: md,
        })
        .ok()
        .map(|r| r.payload)
}

/// [`load_attr`] that ignores data inherited from the root locale.
fn load_attr_no_root<M: DataMarker>(
    provider: &impl DataProvider<M>,
    attrs: &str,
    loc: &Locale,
) -> Option<DataPayload<M>> {
    let dl = data_locale(loc);
    let a = DataMarkerAttributes::try_from_str(attrs).ok()?;
    let mut md = DataRequestMetadata::default();
    md.silent = true;
    let r = provider
        .load(DataRequest {
            id: DataIdentifierBorrowed::for_marker_attributes_and_locale(a, &dl),
            metadata: md,
        })
        .ok()?;
    if r.metadata.locale.as_ref().is_some_and(|l| l.is_unknown()) && !dl.is_unknown() {
        return None;
    }
    Some(r.payload)
}

fn load_loc<M: DataMarker>(
    provider: &impl DataProvider<M>,
    loc: &Locale,
) -> Option<DataPayload<M>> {
    let dl = data_locale(loc);
    let mut md = DataRequestMetadata::default();
    md.silent = true;
    provider
        .load(DataRequest {
            id: DataIdentifierBorrowed::for_locale(&dl),
            metadata: md,
        })
        .ok()
        .map(|r| r.payload)
}

/// CurrencyDigits (§15.5.1).
pub(crate) fn currency_digits(code: &str) -> u8 {
    use icu_experimental::dimension::provider::currency::fractions::CurrencyFractionsV1;
    let r: Result<DataResponse<CurrencyFractionsV1>, _> =
        icu_experimental::provider::Baked.load(Default::default());
    let Ok(r) = r else { return 2 };
    let f = r.payload.get();
    let Ok(t) = tinystr::TinyAsciiStr::<3>::try_from_str(code) else {
        return 2;
    };
    f.fractions
        .get_copied(&t.to_unvalidated())
        .unwrap_or(f.default)
        .digits
}

/// A locale with `-u-nu-<nu>` set (for ICU4X preferences).
pub(crate) fn locale_with_nu(loc: &Locale, nu: &str) -> Locale {
    let mut l = loc.clone();
    if let (Ok(k), Ok(v)) = (Key::try_from_str("nu"), UValue::try_from_str(nu)) {
        l.extensions.unicode.keywords.set(k, v);
    }
    l
}

/// Creates the ICU4X decimal formatter of a locale / numbering system.
pub(crate) fn decimal_formatter(
    loc: &Locale,
    nu: &str,
    grouping: GroupingStrategy,
) -> Option<DecimalFormatter> {
    let l = locale_with_nu(loc, nu);
    let prefs: DecimalFormatterPreferences = (&l).into();
    let mut o = DecimalFormatterOptions::default();
    o.grouping_strategy = Some(grouping);
    DecimalFormatter::try_new(prefs, o)
        .or_else(|_| DecimalFormatter::try_new(Default::default(), o))
        .ok()
}

/// The magnitude a formatted number shows, which picks the plural form of
/// its unit or currency name: "1E4 bits" and "1 million US dollars" are ten
/// thousand and a million of them, not one.
#[derive(Default)]
struct Counted {
    significand: UnsignedDecimal,
    /// Of scientific, engineering and compact notation (else 0).
    exponent: i16,
}

impl Counted {
    fn new(significand: UnsignedDecimal, exponent: i16) -> Self {
        Self {
            significand,
            exponent,
        }
    }

    fn operands(&self) -> PluralOperands {
        plural_operands(&self.significand, self.exponent)
    }
}

/// The plural operands of `significand` × 10^`exponent`, for a number
/// written with that exponent (some locales have a form of its own for
/// such numbers, e.g. French "many").
pub(crate) fn plural_operands(significand: &UnsignedDecimal, exponent: i16) -> PluralOperands {
    if exponent > 0 {
        let e = u8::try_from(exponent).unwrap_or(u8::MAX);
        return PluralOperands::from_significand_and_exponent(significand, e);
    }
    let mut d = Decimal::new(Sign::None, significand.clone());
    d.absolute.multiply_pow10(exponent);
    (&d).into()
}

/// Cardinal plural rules of a locale.
pub(crate) fn plural_rules(loc: &Locale) -> Option<PluralRules> {
    let prefs: PluralRulesPreferences = loc.into();
    PluralRules::try_new_cardinal(prefs)
        .or_else(|_| PluralRules::try_new_cardinal(Default::default()))
        .ok()
}

// ------------------------------------------------------------ init

pub(super) fn init(vm: &mut Vm, intl: ObjRef) {
    let (c, proto) = make_service(vm, intl, "NumberFormat", 0, construct, PROTO);
    vm.intrinsics_mut().extra.insert("Intl.NumberFormat", c);
    vm.define_getter(proto, "format", format_getter, None);
    vm.define_method(proto, "formatToParts", 1, |vm, c| {
        let d = this_data::<NumberFormatData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.NumberFormat.prototype.formatToParts",
        )?;
        let x = to_intl_mv(vm, &c.arg(0))?;
        let parts = d.format_parts(&x);
        Ok(parts_value(vm, &parts, None))
    });
    vm.define_method(proto, "formatRange", 2, |vm, c| {
        let d = this_data::<NumberFormatData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.NumberFormat.prototype.formatRange",
        )?;
        let parts = range_parts(vm, &d, &c.arg(0), &c.arg(1))?;
        let s: String = parts.iter().map(|(_, v, _)| v.as_str()).collect();
        Ok(Value::str(&s))
    });
    vm.define_method(proto, "formatRangeToParts", 2, |vm, c| {
        let d = this_data::<NumberFormatData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.NumberFormat.prototype.formatRangeToParts",
        )?;
        let parts = range_parts(vm, &d, &c.arg(0), &c.arg(1))?;
        let mut vals = Vec::new();
        for (t, v, src) in parts {
            let o = vm.new_object();
            put_str(vm, o, "type", t);
            put_str(vm, o, "value", &v);
            put_str(vm, o, "source", src);
            vals.push(Value::Object(o));
        }
        Ok(Value::Object(vm.new_array(vals)))
    });
    vm.define_method(proto, "resolvedOptions", 0, |vm, c| {
        let this = unwrap_number_format(vm, &c.this)?;
        let d = this_data::<NumberFormatData>(
            vm,
            &this,
            &CLASS,
            "Intl.NumberFormat.prototype.resolvedOptions",
        )?;
        let o = vm.new_object();
        put_str(vm, o, "locale", &d.locale);
        put_str(vm, o, "numberingSystem", &d.numbering_system);
        put_str(vm, o, "style", &d.style);
        if let Some(cur) = &d.currency {
            put_str(vm, o, "currency", cur);
            put_str(vm, o, "currencyDisplay", &d.currency_display);
            put_str(vm, o, "currencySign", &d.currency_sign);
        }
        if let Some(u) = &d.unit {
            put_str(vm, o, "unit", u);
            put_str(vm, o, "unitDisplay", &d.unit_display);
        }
        put_digit_props(vm, o, &d.digits);
        let ug = match d.use_grouping {
            Grouping::False => Value::Bool(false),
            Grouping::Auto => Value::str("auto"),
            Grouping::Always => Value::str("always"),
            Grouping::Min2 => Value::str("min2"),
        };
        put(vm, o, "useGrouping", ug);
        put_str(vm, o, "notation", &d.notation);
        if d.notation == "compact" {
            put_str(vm, o, "compactDisplay", &d.compact_display);
        }
        put_str(vm, o, "signDisplay", &d.sign_display);
        put_rounding_props(vm, o, &d.digits);
        Ok(Value::Object(o))
    });
}

fn parts_value(vm: &mut Vm, parts: &[FmtPart], unit: Option<&str>) -> Value {
    let mut vals = Vec::with_capacity(parts.len());
    for (t, v) in parts {
        let o = vm.new_object();
        put_str(vm, o, "type", t);
        put_str(vm, o, "value", v);
        if let Some(u) = unit {
            put_str(vm, o, "unit", u);
        }
        vals.push(Value::Object(o));
    }
    Value::Object(vm.new_array(vals))
}

/// UnwrapNumberFormat (§15.5.2): legacy `[[FallbackSymbol]]` lookup.
fn unwrap_number_format(vm: &mut Vm, this: &Value) -> JsResult<Value> {
    if data_of::<NumberFormatData>(vm, this, &CLASS).is_some() {
        return Ok(this.clone());
    }
    if let Value::Object(o) = this {
        let ctor = vm.intrinsic("Intl.NumberFormat");
        if let Some(c) = ctor
            && vm.ordinary_has_instance(&Value::Object(c), this)?
        {
            let sym = super::fallback_symbol(vm);
            let v = vm.get(*o, &PropertyKey::Symbol(sym), this)?;
            return Ok(v);
        }
    }
    Ok(this.clone())
}

fn format_getter(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let this = unwrap_number_format(vm, &c.this)?;
    this_data::<NumberFormatData>(vm, &this, &CLASS, "get Intl.NumberFormat.prototype.format")?;
    let Value::Object(o) = this else {
        return Err(vm.type_error("not a NumberFormat"));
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
            let d = this_data::<NumberFormatData>(vm, &target, &CLASS, "format")?;
            let x = to_intl_mv(vm, &c.arg(0))?;
            Ok(Value::str(&d.format_string(&x)))
        },
        vec![Value::Object(o)],
        1,
    );
    set_host_slot(vm, o, 0, Value::Object(f));
    Ok(Value::Object(f))
}

fn key_data(key: &str, loc: &Locale) -> Vec<String> {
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

/// GetBooleanOrStringNumberFormatOption for `useGrouping`.
fn get_use_grouping(vm: &mut Vm, opts: Option<ObjRef>, fallback: Grouping) -> JsResult<Grouping> {
    let v = get_raw(vm, opts, "useGrouping")?;
    if v.is_undefined() {
        return Ok(fallback);
    }
    if matches!(v, Value::Bool(true)) {
        return Ok(Grouping::Always);
    }
    if !v.to_boolean() {
        return Ok(Grouping::False);
    }
    let s = vm.to_string(&v)?.to_rust_string();
    match s.as_str() {
        "true" | "false" => Ok(fallback),
        "min2" => Ok(Grouping::Min2),
        "auto" => Ok(Grouping::Auto),
        "always" => Ok(Grouping::Always),
        _ => Err(vm.range_error(&format!("Value {s} out of range for option useGrouping"))),
    }
}

/// InitializeNumberFormat (§15.1.2).
pub(crate) fn create(vm: &mut Vm, locales: &Value, options: &Value) -> JsResult<NumberFormatData> {
    let requested = canonicalize_locale_list(vm, locales)?;
    let opts = coerce_options_to_object(vm, options)?;
    get_string_option(
        vm,
        opts,
        "localeMatcher",
        &["lookup", "best fit"],
        Some("best fit"),
    )?;
    let nu = get_type_option(vm, opts, "numberingSystem")?;
    let nu_opt = nu.filter(|n| is_numbering_system(n));
    let r = resolve_locale(&requested, &["nu"], &[nu_opt], key_data);
    let numbering_system = r
        .value(0)
        .map_or_else(|| "latn".to_string(), str::to_string);

    // SetNumberFormatUnitOptions.
    let style = get_string_option(
        vm,
        opts,
        "style",
        &["decimal", "percent", "currency", "unit"],
        Some("decimal"),
    )?
    .unwrap_or_default();
    let currency = get_string_option(vm, opts, "currency", &[], None)?;
    match &currency {
        None if style == "currency" => {
            return Err(vm.type_error("Currency code is required with currency style."));
        }
        Some(c) if !is_well_formed_currency(c) => {
            return Err(vm.range_error(&format!("Invalid currency code : {c}")));
        }
        _ => {}
    }
    let currency_display = get_string_option(
        vm,
        opts,
        "currencyDisplay",
        &["code", "symbol", "narrowSymbol", "name"],
        Some("symbol"),
    )?
    .unwrap_or_default();
    let currency_sign = get_string_option(
        vm,
        opts,
        "currencySign",
        &["standard", "accounting"],
        Some("standard"),
    )?
    .unwrap_or_default();
    let unit = get_string_option(vm, opts, "unit", &[], None)?;
    match &unit {
        None if style == "unit" => {
            return Err(vm.type_error("Unit is required with unit style."));
        }
        Some(u) if !is_well_formed_unit(u) => {
            return Err(vm.range_error(&format!(
                "Invalid unit argument for Intl.NumberFormat() '{u}'"
            )));
        }
        _ => {}
    }
    let unit_display = get_string_option(
        vm,
        opts,
        "unitDisplay",
        &["short", "narrow", "long"],
        Some("short"),
    )?
    .unwrap_or_default();
    let currency = currency
        .filter(|_| style == "currency")
        .map(|c| c.to_ascii_uppercase());
    let unit = unit.filter(|_| style == "unit");

    let notation = get_string_option(
        vm,
        opts,
        "notation",
        &["standard", "scientific", "engineering", "compact"],
        Some("standard"),
    )?
    .unwrap_or_default();
    let (mnfd, mxfd) = if style == "currency" && notation == "standard" {
        let cd = currency.as_deref().map_or(2, currency_digits);
        (cd, cd)
    } else {
        (0, if style == "percent" { 0 } else { 3 })
    };
    let digits = set_digit_options(vm, opts, mnfd, mxfd, notation == "compact")?;
    let compact_display = get_string_option(
        vm,
        opts,
        "compactDisplay",
        &["short", "long"],
        Some("short"),
    )?
    .unwrap_or_default();
    let default_grouping = if notation == "compact" {
        Grouping::Min2
    } else {
        Grouping::Auto
    };
    let use_grouping = get_use_grouping(vm, opts, default_grouping)?;
    let sign_display = get_string_option(
        vm,
        opts,
        "signDisplay",
        &["auto", "never", "always", "exceptZero", "negative"],
        Some("auto"),
    )?
    .unwrap_or_default();

    let formatter = decimal_formatter(&r.data_locale, &numbering_system, use_grouping.strategy());
    let plurals = plural_rules(&r.data_locale);
    Ok(NumberFormatData {
        locale: r.locale,
        data_locale: r.data_locale,
        numbering_system,
        style,
        currency: if currency.is_some() { currency } else { None },
        currency_display,
        currency_sign,
        unit,
        unit_display,
        digits,
        use_grouping,
        notation,
        compact_display,
        sign_display,
        formatter,
        plurals,
    })
}

fn construct(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let nt = c.new_target.unwrap_or(c.callee);
    let d = create(vm, &c.arg(0), &c.arg(1))?;
    let o = alloc_intl(vm, Some(nt), PROTO, &CLASS, d)?;
    // ChainNumberFormat: legacy behaviour for `Intl.NumberFormat.call(obj)`.
    if c.new_target.is_none()
        && let Value::Object(this) = &c.this
        && let Some(ctor) = vm.intrinsic("Intl.NumberFormat")
        && vm.ordinary_has_instance(&Value::Object(ctor), &c.this)?
    {
        let sym = super::fallback_symbol(vm);
        let desc = oxide_js_vm::PropertyDescriptor::data(Value::Object(o), 0);
        vm.define_property_or_throw(*this, PropertyKey::Symbol(sym), desc)?;
        return Ok(c.this.clone());
    }
    Ok(Value::Object(o))
}

// ------------------------------------------------------------ formatting

/// English fallback names of units ICU4X has no data for:
/// `(unit, short, narrow, long singular, long plural)`.
const UNIT_FALLBACK: &[(&str, &str, &str, &str, &str)] = &[
    ("bit", "bit", "bit", "bit", "bits"),
    ("byte", "byte", "B", "byte", "bytes"),
    ("celsius", "°C", "°C", "degree Celsius", "degrees Celsius"),
    ("degree", "deg", "°", "degree", "degrees"),
    (
        "fahrenheit",
        "°F",
        "°",
        "degree Fahrenheit",
        "degrees Fahrenheit",
    ),
    ("gigabit", "Gb", "Gb", "gigabit", "gigabits"),
    ("gigabyte", "GB", "GB", "gigabyte", "gigabytes"),
    ("kilobit", "kb", "kb", "kilobit", "kilobits"),
    ("kilobyte", "kB", "kB", "kilobyte", "kilobytes"),
    ("megabit", "Mb", "Mb", "megabit", "megabits"),
    ("megabyte", "MB", "MB", "megabyte", "megabytes"),
    ("percent", "%", "%", "percent", "percent"),
    ("petabyte", "PB", "PB", "petabyte", "petabytes"),
    ("terabit", "Tb", "Tb", "terabit", "terabits"),
    ("terabyte", "TB", "TB", "terabyte", "terabytes"),
    ("acre", "ac", "ac", "acre", "acres"),
    ("hectare", "ha", "ha", "hectare", "hectares"),
    ("centimeter", "cm", "cm", "centimeter", "centimeters"),
    ("foot", "ft", "′", "foot", "feet"),
    ("inch", "in", "″", "inch", "inches"),
    ("kilometer", "km", "km", "kilometer", "kilometers"),
    ("meter", "m", "m", "meter", "meters"),
    ("mile", "mi", "mi", "mile", "miles"),
    (
        "mile-scandinavian",
        "smi",
        "smi",
        "mile-scandinavian",
        "miles-scandinavian",
    ),
    ("millimeter", "mm", "mm", "millimeter", "millimeters"),
    ("yard", "yd", "yd", "yard", "yards"),
    ("gram", "g", "g", "gram", "grams"),
    ("kilogram", "kg", "kg", "kilogram", "kilograms"),
    ("ounce", "oz", "oz", "ounce", "ounces"),
    ("pound", "lb", "lb", "pound", "pounds"),
    ("stone", "st", "st", "stone", "stones"),
    ("day", "day", "d", "day", "days"),
    ("hour", "hr", "h", "hour", "hours"),
    ("microsecond", "μs", "μs", "microsecond", "microseconds"),
    ("millisecond", "ms", "ms", "millisecond", "milliseconds"),
    ("minute", "min", "m", "minute", "minutes"),
    ("month", "mth", "m", "month", "months"),
    ("nanosecond", "ns", "ns", "nanosecond", "nanoseconds"),
    ("second", "sec", "s", "second", "seconds"),
    ("week", "wk", "w", "week", "weeks"),
    ("year", "yr", "y", "year", "years"),
    (
        "fluid-ounce",
        "fl oz",
        "fl oz",
        "fluid ounce",
        "fluid ounces",
    ),
    ("gallon", "gal", "gal", "gallon", "gallons"),
    ("liter", "L", "L", "liter", "liters"),
    ("milliliter", "mL", "mL", "milliliter", "milliliters"),
];

/// Well-known compound units with their own CLDR names (English).
const COMPOUND_FALLBACK: &[(&str, &str, &str, &str, &str)] = &[
    (
        "kilometer-per-hour",
        "km/h",
        "km/h",
        "kilometer per hour",
        "kilometers per hour",
    ),
    (
        "mile-per-hour",
        "mph",
        "mph",
        "mile per hour",
        "miles per hour",
    ),
    (
        "meter-per-second",
        "m/s",
        "m/s",
        "meter per second",
        "meters per second",
    ),
    (
        "liter-per-kilometer",
        "L/km",
        "L/km",
        "liter per kilometer",
        "liters per kilometer",
    ),
    (
        "mile-per-gallon",
        "mpg",
        "mpg",
        "mile per gallon",
        "miles per gallon",
    ),
];

/// `(prefix, suffix)` of a unit pattern for `unit` (English fallback).
fn unit_fallback(unit: &str, display: &str, one: bool) -> (String, String) {
    let find = |u: &str| {
        UNIT_FALLBACK
            .iter()
            .chain(COMPOUND_FALLBACK)
            .find(|e| e.0 == u)
            .copied()
    };
    let name = |e: (&str, &str, &str, &str, &str)| -> String {
        match display {
            "narrow" => e.2.to_string(),
            "long" => {
                if one {
                    e.3.to_string()
                } else {
                    e.4.to_string()
                }
            }
            _ => e.1.to_string(),
        }
    };
    let (text, tight) = match find(unit) {
        Some(e) => {
            let tight = display == "narrow"
                || (display == "short" && matches!(unit, "percent" | "celsius" | "fahrenheit"));
            (name(e), tight)
        }
        None => match unit.split_once("-per-") {
            Some((a, b)) => {
                let an = find(a).map(name).unwrap_or_else(|| a.to_string());
                let bn = find(b)
                    .map(|e| match display {
                        "long" => e.3.to_string(),
                        "narrow" => e.2.to_string(),
                        _ => e.1.to_string(),
                    })
                    .unwrap_or_else(|| b.to_string());
                if display == "long" {
                    (format!("{an} per {bn}"), false)
                } else {
                    (format!("{an}/{bn}"), display == "narrow")
                }
            }
            None => (unit.to_string(), false),
        },
    };
    if display == "narrow" && matches!(unit, "degree" | "fahrenheit" | "foot" | "inch") {
        return (String::new(), text);
    }
    if tight {
        (String::new(), text)
    } else {
        (String::new(), format!(" {text}"))
    }
}

impl NumberFormatData {
    fn sign_for(&self, negative: bool, zero: bool) -> Sign {
        match self.sign_display.as_str() {
            "never" => Sign::None,
            "always" => {
                if negative {
                    Sign::Negative
                } else {
                    Sign::Positive
                }
            }
            "exceptZero" => {
                if zero {
                    Sign::None
                } else if negative {
                    Sign::Negative
                } else {
                    Sign::Positive
                }
            }
            "negative" => {
                if negative && !zero {
                    Sign::Negative
                } else {
                    Sign::None
                }
            }
            _ => {
                if negative {
                    Sign::Negative
                } else {
                    Sign::None
                }
            }
        }
    }

    /// The localized NaN symbol.
    fn nan_symbol(&self) -> String {
        let l = &self.data_locale.id;
        let hant = l.script.is_some_and(|s| s.as_str() == "Hant")
            || l.region
                .is_some_and(|r| matches!(r.as_str(), "TW" | "HK" | "MO"));
        if l.language.as_str() == "zh" && hant {
            "非數值".to_string()
        } else {
            "NaN".to_string()
        }
    }

    /// Formats an unsigned decimal into number parts (digits, grouping…).
    fn number_core(&self, d: &UnsignedDecimal) -> Vec<FmtPart> {
        let dec = Decimal::new(Sign::None, d.clone());
        let mut parts = match &self.formatter {
            Some(f) => writeable_parts(&f.format(&dec), |t| t),
            None => vec![("integer", dec.to_string())],
        };
        if self.numbering_system != "latn" {
            // Numbering systems ICU4X has no digits for.
            for (t, v) in parts.iter_mut() {
                if matches!(*t, "integer" | "fraction") && v.bytes().any(|b| b.is_ascii_digit()) {
                    *v = super::transliterate_digits(v, &self.numbering_system);
                }
            }
        }
        parts
    }

    /// The sign's prefix/suffix parts as rendered by the decimal formatter.
    fn sign_parts(&self, sign: Sign) -> (Vec<FmtPart>, Vec<FmtPart>) {
        if sign == Sign::None {
            return (Vec::new(), Vec::new());
        }
        let mut dec = Decimal::from(1);
        dec.sign = sign;
        let parts = match &self.formatter {
            Some(f) => writeable_parts(&f.format(&dec), |t| t),
            None => vec![(
                if sign == Sign::Negative {
                    "minusSign"
                } else {
                    "plusSign"
                },
                if sign == Sign::Negative { "-" } else { "+" }.to_string(),
            )],
        };
        let mut pre = Vec::new();
        let mut post = Vec::new();
        let mut seen_num = false;
        for p in parts {
            if p.0 == "integer" {
                seen_num = true;
                continue;
            }
            if seen_num {
                post.push(p);
            } else {
                pre.push(p);
            }
        }
        (pre, post)
    }

    fn compact_pattern(
        &self,
        magnitude: i16,
        significand: &UnsignedDecimal,
    ) -> (u8, Option<Vec<(bool, String)>>) {
        use icu_decimal::provider::{DecimalCompactLongV1, DecimalCompactShortV1};
        let loc = &self.data_locale;
        macro_rules! pick {
            ($m:ty) => {{
                let Some(p) = load_loc::<$m>(&icu_decimal::provider::Baked, loc) else {
                    return (0, None);
                };
                let data = p.get();
                let Some(t) = data
                    .0
                    .iter()
                    .filter(|t| magnitude >= i16::from(t.sized))
                    .last()
                else {
                    return (0, None);
                };
                let exp = t.sized.saturating_sub(t.variable.get_default().0.get());
                let dec = Decimal::new(Sign::None, significand.clone());
                let op: PluralOperands = (&dec).into();
                let pat = match &self.plurals {
                    Some(r) => t.variable.get(op, r).1,
                    None => t.variable.get_default().1,
                };
                let mut items = Vec::new();
                for it in pat.iter() {
                    match it {
                        PatternItem::Literal(s) => items.push((false, s.to_string())),
                        PatternItem::Placeholder(_) => items.push((true, String::new())),
                    }
                }
                if items.len() == 1 && items[0].0 {
                    (exp, None)
                } else {
                    (exp, Some(items))
                }
            }};
        }
        if self.compact_display == "long" {
            pick!(DecimalCompactLongV1)
        } else {
            pick!(DecimalCompactShortV1)
        }
    }

    fn compact_exponent(&self, magnitude: i16) -> u8 {
        let one = UnsignedDecimal::from(1u32);
        self.compact_pattern(magnitude, &one).0
    }

    /// ComputeExponentForMagnitude.
    fn exponent_for_magnitude(&self, m: i16) -> i16 {
        match self.notation.as_str() {
            "scientific" => m,
            "engineering" => m.div_euclid(3) * 3,
            "compact" => i16::from(self.compact_exponent(m)),
            _ => 0,
        }
    }

    /// ComputeExponent + rounding: `(rounded significand, exponent)`.
    fn round_with_exponent(&self, x: &Decimal) -> (Decimal, i16) {
        if self.notation == "standard" || x.absolute.is_zero() {
            return (round_decimal(&self.digits, x), 0);
        }
        let m = x.absolute.nonzero_magnitude_start();
        let e = self.exponent_for_magnitude(m);
        let mut scaled = x.clone();
        scaled.absolute.multiply_pow10(-e);
        let r = round_decimal(&self.digits, &scaled);
        if r.absolute.is_zero() {
            return (r, e);
        }
        let nm = r.absolute.nonzero_magnitude_start();
        if nm == m - e {
            return (r, e);
        }
        let e2 = self.exponent_for_magnitude(m + 1);
        let mut scaled = x.clone();
        scaled.absolute.multiply_pow10(-e2);
        (round_decimal(&self.digits, &scaled), e2)
    }

    /// PartitionNumberPattern (§15.5.4).
    pub(crate) fn format_parts(&self, x: &MathValue) -> Vec<FmtPart> {
        let negative = x.is_negative();
        let (core, rounded_zero, counted): (Vec<FmtPart>, bool, Counted) = match x {
            MathValue::NaN => (vec![("nan", self.nan_symbol())], true, Counted::default()),
            MathValue::Inf(_) => (
                vec![("infinity", "∞".to_string())],
                false,
                Counted::default(),
            ),
            MathValue::Finite(d) => {
                let mut v = d.clone();
                if self.style == "percent" {
                    v.absolute.multiply_pow10(2);
                }
                let (r, e) = self.round_with_exponent(&v);
                let zero = r.absolute.is_zero();
                let mut parts = self.number_core(&r.absolute);
                match self.notation.as_str() {
                    "scientific" | "engineering" => {
                        parts.push(("exponentSeparator", "E".to_string()));
                        if e < 0 {
                            parts.push(("exponentMinusSign", "-".to_string()));
                        }
                        let ed = UnsignedDecimal::from(u32::from(e.unsigned_abs()));
                        let ep = self.number_core(&ed);
                        let s = join_parts(&ep);
                        parts.push(("exponentInteger", s));
                    }
                    "compact" if e > 0 || self.compact_pattern(e, &r.absolute).1.is_some() => {
                        let mag = r.absolute.nonzero_magnitude_start() + e;
                        if let (_, Some(items)) = self.compact_pattern(mag, &r.absolute) {
                            let mut out = Vec::new();
                            for (ph, lit) in items {
                                if ph {
                                    out.extend(parts.iter().cloned());
                                } else {
                                    push_affix(&mut out, &lit, "compact");
                                }
                            }
                            parts = out;
                        }
                    }
                    _ => {}
                }
                (parts, zero, Counted::new(r.absolute, e))
            }
        };
        let zero = rounded_zero;
        let sign = if matches!(x, MathValue::NaN) {
            self.sign_for(false, true)
        } else {
            self.sign_for(negative, zero)
        };
        match self.style.as_str() {
            "percent" => self.wrap_percent(core, sign),
            "currency" => self.wrap_currency(core, sign, &counted),
            "unit" => self.wrap_unit(core, sign, &counted),
            _ => {
                let (pre, post) = self.sign_parts(sign);
                let mut out = pre;
                out.extend(core);
                out.extend(post);
                out
            }
        }
    }

    fn wrap_percent(&self, core: Vec<FmtPart>, sign: Sign) -> Vec<FmtPart> {
        use icu_experimental::dimension::provider::percent::DecimalPercentV1;
        let loc = locale_with_nu(&self.data_locale, &self.numbering_system);
        let data = load_attr::<DecimalPercentV1>(
            &icu_experimental::provider::Baked,
            &self.numbering_system,
            &loc,
        )
        .or_else(|| load_loc::<DecimalPercentV1>(&icu_experimental::provider::Baked, &loc));
        let Some(data) = data else {
            let (pre, post) = self.sign_parts(sign);
            let mut out = pre;
            out.extend(core);
            out.push(("percentSign", "%".to_string()));
            out.extend(post);
            return out;
        };
        let p = data.get();
        let mut out = Vec::new();
        if sign == Sign::None {
            for it in p.unsigned_pattern.iter() {
                match it {
                    PatternItem::Literal(s) => push_affix(&mut out, s, "percentSign"),
                    PatternItem::Placeholder(_) => out.extend(core.iter().cloned()),
                }
            }
        } else {
            let (st, sv) = if sign == Sign::Negative {
                ("minusSign", p.minus_sign.to_string())
            } else {
                ("plusSign", p.plus_sign.to_string())
            };
            for it in p.signed_pattern.iter() {
                match it {
                    PatternItem::Literal(s) => push_affix(&mut out, s, "percentSign"),
                    PatternItem::Placeholder(DoublePlaceholderKey::Place0) => {
                        out.extend(core.iter().cloned())
                    }
                    PatternItem::Placeholder(DoublePlaceholderKey::Place1) => {
                        out.push((st, sv.clone()))
                    }
                }
            }
        }
        out
    }

    fn currency_symbol(&self, code: &str, narrow: bool) -> (String, bool, bool) {
        use icu_experimental::dimension::provider::currency::symbols::CurrencySymbolsV1;
        let attr = if narrow {
            format!("{code}n")
        } else {
            code.to_string()
        };
        match load_attr::<CurrencySymbolsV1>(
            &icu_experimental::provider::Baked,
            &attr,
            &self.data_locale,
        ) {
            Some(p) if !p.get().as_str().is_empty() => {
                let s = p.get();
                (
                    s.as_str().to_string(),
                    s.starts_with_letter(),
                    s.ends_with_letter(),
                )
            }
            _ => (code.to_string(), true, true),
        }
    }

    fn wrap_currency(&self, core: Vec<FmtPart>, sign: Sign, value: &Counted) -> Vec<FmtPart> {
        use icu_experimental::dimension::provider::currency::essentials::CurrencyEssentialsV1;
        use icu_experimental::dimension::provider::currency::extended::CurrencyExtendedDataV1;
        use icu_experimental::dimension::provider::currency::patterns::CurrencyPatternsDataV1;
        let code = self.currency.clone().unwrap_or_else(|| "XXX".into());
        let (sp, ss) = self.sign_parts(sign);
        let wrap_sign = |mut body: Vec<FmtPart>| -> Vec<FmtPart> {
            let mut out = sp.clone();
            out.append(&mut body);
            out.extend(ss.iter().cloned());
            out
        };
        if self.currency_display == "name" {
            let ext = load_attr::<CurrencyExtendedDataV1>(
                &icu_experimental::provider::Baked,
                &code,
                &self.data_locale,
            );
            let op = value.operands();
            let name = match (&ext, &self.plurals) {
                (Some(e), Some(r)) => e.get().get(op, r).to_string(),
                _ => code.clone(),
            };
            let pats = load_loc::<CurrencyPatternsDataV1>(
                &icu_experimental::provider::Baked,
                &self.data_locale,
            );
            let mut body = Vec::new();
            match (&pats, &self.plurals) {
                (Some(p), Some(r)) => {
                    let pat = p.get().get(op, r);
                    for it in pat.iter() {
                        match it {
                            PatternItem::Literal(s) => push_affix(&mut body, s, "literal"),
                            PatternItem::Placeholder(DoublePlaceholderKey::Place0) => {
                                body.extend(core.iter().cloned())
                            }
                            PatternItem::Placeholder(DoublePlaceholderKey::Place1) => {
                                body.push(("currency", name.clone()))
                            }
                        }
                    }
                }
                _ => {
                    body.extend(core.iter().cloned());
                    body.push(("literal", " ".into()));
                    body.push(("currency", name));
                }
            }
            return wrap_sign(body);
        }
        let (sym, starts, ends) = match self.currency_display.as_str() {
            "code" => (code.clone(), true, true),
            "narrowSymbol" => self.currency_symbol(&code, true),
            _ => self.currency_symbol(&code, false),
        };
        let Some(ess) =
            load_loc::<CurrencyEssentialsV1>(&icu_experimental::provider::Baked, &self.data_locale)
        else {
            let mut body = vec![("currency", sym)];
            body.extend(core);
            return wrap_sign(body);
        };
        let e = ess.get();
        let accounting = self.currency_sign == "accounting";
        let mut sign_in_pattern = false;
        let pattern = if sign == Sign::Negative {
            let neg = if accounting {
                e.get_negative_accounting(starts, ends)
            } else {
                e.get_negative(starts, ends)
            };
            match neg {
                Some(p) => {
                    sign_in_pattern = true;
                    p
                }
                None => {
                    if accounting {
                        e.get_positive_accounting(starts, ends)
                    } else {
                        e.get_positive(starts, ends)
                    }
                }
            }
        } else if accounting {
            e.get_positive_accounting(starts, ends)
        } else {
            e.get_positive(starts, ends)
        };
        let mut body = Vec::new();
        for it in pattern.iter() {
            match it {
                PatternItem::Literal(s) => push_affix(&mut body, s, "literal"),
                PatternItem::Placeholder(DoublePlaceholderKey::Place0) => {
                    body.extend(core.iter().cloned())
                }
                PatternItem::Placeholder(DoublePlaceholderKey::Place1) => {
                    body.push(("currency", sym.clone()))
                }
            }
        }
        if sign_in_pattern {
            body
        } else {
            wrap_sign(body)
        }
    }

    fn unit_pattern(&self, unit: &str, value: &Counted) -> Option<Vec<(bool, String)>> {
        use icu_experimental::dimension::provider::units::categorized_display_names::*;
        let width = match self.unit_display.as_str() {
            "long" => "long",
            "narrow" => "narrow",
            _ => "short",
        };
        let attr = format!("{width}-{unit}");
        let loc = &self.data_locale;
        let b = &icu_experimental::provider::Baked;
        macro_rules! try_markers {
            ($($m:ty),*) => {{
                let mut found = None;
                $(
                    if found.is_none() {
                        if let Some(p) = load_attr_no_root::<$m>(b, &attr, loc) {
                            let op = value.operands();
                            let items: Vec<(bool, String)> = match &self.plurals {
                                Some(r) => p.get().get(op, r).iter().map(|it| match it {
                                    PatternItem::Literal(s) => (false, s.to_string()),
                                    PatternItem::Placeholder(_) => (true, String::new()),
                                }).collect(),
                                None => Vec::new(),
                            };
                            if !items.is_empty() {
                                found = Some(items);
                            }
                        }
                    }
                )*
                found
            }};
        }
        try_markers!(
            UnitsNamesLengthCoreV1,
            UnitsNamesLengthExtendedV1,
            UnitsNamesLengthOutlierV1,
            UnitsNamesMassCoreV1,
            UnitsNamesMassExtendedV1,
            UnitsNamesMassOutlierV1,
            UnitsNamesDurationCoreV1,
            UnitsNamesDurationExtendedV1,
            UnitsNamesDurationOutlierV1,
            UnitsNamesVolumeCoreV1,
            UnitsNamesVolumeExtendedV1,
            UnitsNamesVolumeOutlierV1,
            UnitsNamesAreaCoreV1,
            UnitsNamesAreaExtendedV1,
            UnitsNamesAreaOutlierV1
        )
    }

    fn wrap_unit(&self, core: Vec<FmtPart>, sign: Sign, value: &Counted) -> Vec<FmtPart> {
        let unit = self.unit.clone().unwrap_or_default();
        let (sp, ss) = self.sign_parts(sign);
        let mut num = sp;
        num.extend(core);
        num.extend(ss);
        let items = if unit.contains("-per-") {
            None
        } else {
            self.unit_pattern(&unit, value)
        };
        let mut out = Vec::new();
        match items {
            Some(items) => {
                for (ph, lit) in items {
                    if ph {
                        out.extend(num.iter().cloned());
                    } else {
                        push_affix(&mut out, &lit, "unit");
                    }
                }
            }
            None => {
                let one = value.exponent == 0 && value.significand.to_string() == "1";
                let (pre, post) = speed_pattern(&self.data_locale, &unit, &self.unit_display)
                    .unwrap_or_else(|| unit_fallback(&unit, &self.unit_display, one));
                push_affix(&mut out, &pre, "unit");
                out.extend(num);
                push_affix(&mut out, &post, "unit");
            }
        }
        out
    }

    /// The formatted string.
    pub(crate) fn format_string(&self, x: &MathValue) -> String {
        join_parts(&self.format_parts(x))
    }

    /// The range separator (CLDR `range` pattern), spaced when the ends
    /// carry affixes.
    fn range_separator(&self, spaced: bool) -> String {
        match self.data_locale.id.language.as_str() {
            "pt" => " - ".to_string(),
            _ => if spaced { " – " } else { "–" }.to_string(),
        }
    }

    /// The approximately sign of the locale.
    fn approximately_sign(&self) -> String {
        use icu_experimental::dimension::provider::percent::DecimalPercentV1;
        load_loc::<DecimalPercentV1>(&icu_experimental::provider::Baked, &self.data_locale)
            .map_or_else(
                || "~".to_string(),
                |p| p.get().approximately_sign.to_string(),
            )
    }
}

/// Pushes a pattern literal, splitting whitespace (→ "literal") from the
/// text (→ `kind`), and recognising sign characters.
fn push_affix(out: &mut Vec<FmtPart>, s: &str, kind: &'static str) {
    if s.is_empty() {
        return;
    }
    if matches!(kind, "unit" | "compact") {
        // Words keep their inner spaces ("kilometers per hour").
        let is_ws = |c: char| c.is_whitespace() || c == '\u{200f}' || c == '\u{200e}';
        let start = s.len() - s.trim_start_matches(is_ws).len();
        let end = s.trim_end_matches(is_ws).len();
        if start > 0 {
            out.push(("literal", s[..start].to_string()));
        }
        if end > start {
            out.push((kind, s[start..end].to_string()));
        }
        if end < s.len() && end >= start {
            out.push(("literal", s[end.max(start)..].to_string()));
        }
        let mut merged: Vec<FmtPart> = Vec::with_capacity(out.len());
        for p in out.drain(..) {
            match merged.last_mut() {
                Some((t, v)) if *t == "literal" && p.0 == "literal" => v.push_str(&p.1),
                _ => merged.push(p),
            }
        }
        *out = merged;
        return;
    }
    let mut cur_ty: Option<&'static str> = None;
    let mut cur = String::new();
    for ch in s.chars() {
        let ty = if ch.is_whitespace() || ch == '\u{200f}' || ch == '\u{200e}' || ch == '\u{a0}' {
            "literal"
        } else if ch == '-' || ch == '\u{2212}' {
            "minusSign"
        } else if ch == '+' {
            "plusSign"
        } else if kind == "literal"
            || ch == '('
            || ch == ')'
            || (kind == "percentSign" && ch != '%' && ch != '٪' && ch != '‰')
        {
            "literal"
        } else {
            kind
        };
        if cur_ty == Some(ty) && ty != "minusSign" && ty != "plusSign" {
            cur.push(ch);
        } else {
            if let Some(t) = cur_ty {
                out.push((t, std::mem::take(&mut cur)));
            }
            cur_ty = Some(ty);
            cur.push(ch);
        }
    }
    if let Some(t) = cur_ty {
        out.push((t, cur));
    }
    // Merge adjacent literals produced across calls.
    let mut merged: Vec<FmtPart> = Vec::with_capacity(out.len());
    for p in out.drain(..) {
        match merged.last_mut() {
            Some((t, v)) if *t == "literal" && p.0 == "literal" => v.push_str(&p.1),
            _ => merged.push(p),
        }
    }
    *out = merged;
}

const NUMBER_TYPES: &[&str] = &[
    "integer",
    "group",
    "decimal",
    "fraction",
    "nan",
    "infinity",
    "exponentSeparator",
    "exponentMinusSign",
    "exponentInteger",
    "compact",
];

/// PartitionNumberRangePattern (§15.5.21) with source labels.
fn range_parts(
    vm: &mut Vm,
    d: &NumberFormatData,
    start: &Value,
    end: &Value,
) -> JsResult<Vec<(&'static str, String, &'static str)>> {
    if start.is_undefined() || end.is_undefined() {
        return Err(vm.type_error("start and end are required"));
    }
    let x = to_intl_mv(vm, start)?;
    let y = to_intl_mv(vm, end)?;
    if matches!(x, MathValue::NaN) || matches!(y, MathValue::NaN) {
        return Err(vm.range_error("Invalid range: NaN"));
    }
    let px = d.format_parts(&x);
    let py = d.format_parts(&y);
    if join_parts(&px) == join_parts(&py) {
        // FormatApproximately.
        let approx = d.approximately_sign();
        let mut out = Vec::new();
        let mut inserted = false;
        for (t, v) in px {
            if !inserted && (NUMBER_TYPES.contains(&t) || t == "currency" && false) {
                out.push(("approximatelySign", approx.clone(), "shared"));
                inserted = true;
            }
            out.push((t, v, "shared"));
        }
        // Put the sign before the number but after leading sign parts only.
        let mut fixed = Vec::new();
        let pos = out
            .iter()
            .position(|(t, _, _)| *t == "approximatelySign")
            .unwrap_or(0);
        let ap = out.remove(pos);
        let lead = out
            .iter()
            .take_while(|(t, _, _)| matches!(*t, "minusSign" | "plusSign"))
            .count();
        let lead = if lead == 0 { 0 } else { lead };
        for (i, p) in out.into_iter().enumerate() {
            if i == lead {
                fixed.push(ap.clone());
            }
            fixed.push(p);
        }
        if fixed.iter().all(|(t, _, _)| *t != "approximatelySign") {
            fixed.push(ap);
        }
        return Ok(fixed);
    }
    let split = |p: &[FmtPart]| -> (usize, usize) {
        let first = p
            .iter()
            .position(|(t, _)| NUMBER_TYPES.contains(t))
            .unwrap_or(0);
        let last = p
            .iter()
            .rposition(|(t, _)| NUMBER_TYPES.contains(t))
            .map_or(p.len(), |i| i + 1);
        (first, last)
    };
    let (xs, xe) = split(&px);
    let (ys, ye) = split(&py);
    let xpre = &px[..xs];
    let xsuf = &px[xe..];
    let ypre = &py[..ys];
    let ysuf = &py[ye..];
    let affix_len: usize = xpre
        .iter()
        .chain(xsuf)
        .map(|(_, v)| v.chars().count())
        .sum();
    let mut out = Vec::new();
    if xpre == ypre && xsuf == ysuf && affix_len > 1 {
        for (t, v) in xpre {
            out.push((*t, v.clone(), "shared"));
        }
        for (t, v) in &px[xs..xe] {
            out.push((*t, v.clone(), "startRange"));
        }
        out.push(("literal", d.range_separator(false), "shared"));
        for (t, v) in &py[ys..ye] {
            out.push((*t, v.clone(), "endRange"));
        }
        for (t, v) in xsuf {
            out.push((*t, v.clone(), "shared"));
        }
        return Ok(out);
    }
    let spaced = !(xpre.is_empty() && xsuf.is_empty() && ypre.is_empty() && ysuf.is_empty());
    for (t, v) in px {
        out.push((t, v, "startRange"));
    }
    out.push(("literal", d.range_separator(spaced), "shared"));
    for (t, v) in py {
        out.push((t, v, "endRange"));
    }
    Ok(out)
}

/// `Number.prototype.toLocaleString` / `BigInt.prototype.toLocaleString`.
pub(crate) fn to_locale_string(
    vm: &mut Vm,
    x: MathValue,
    locales: &Value,
    options: &Value,
) -> JsResult<Value> {
    if locales.is_undefined() && options.is_undefined() {
        thread_local! {
            static DEFAULT: std::cell::OnceCell<std::rc::Rc<NumberFormatData>> =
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
        return Ok(Value::str(&d.format_string(&x)));
    }
    let d = create(vm, locales, options)?;
    Ok(Value::str(&d.format_string(&x)))
}

/// The compact-notation exponent for `magnitude` in `loc` (PluralRules).
pub(crate) fn compact_exponent_for(loc: &Locale, long: bool, magnitude: i16) -> u8 {
    use icu_decimal::provider::{DecimalCompactLongV1, DecimalCompactShortV1};
    macro_rules! pick {
        ($m:ty) => {{
            let Some(p) = load_loc::<$m>(&icu_decimal::provider::Baked, loc) else {
                return 0;
            };
            p.get()
                .0
                .iter()
                .filter(|t| magnitude >= i16::from(t.sized))
                .last()
                .map_or(0, |t| {
                    t.sized.saturating_sub(t.variable.get_default().0.get())
                })
        }};
    }
    if long {
        pick!(DecimalCompactLongV1)
    } else {
        pick!(DecimalCompactShortV1)
    }
}

/// CLDR `kilometer-per-hour` patterns for a few locales ICU4X has no speed
/// unit data for: `(prefix, suffix)` around the number.
fn speed_pattern(loc: &Locale, unit: &str, display: &str) -> Option<(String, String)> {
    if unit != "kilometer-per-hour" {
        return None;
    }
    let lang = loc.id.language.as_str();
    let hant = loc.id.script.is_some_and(|s| s.as_str() == "Hant")
        || loc
            .id
            .region
            .is_some_and(|r| matches!(r.as_str(), "TW" | "HK" | "MO"));
    let (pre, post) = match (lang, display) {
        ("de", "long") => ("", " Kilometer pro Stunde"),
        ("de", _) => ("", " km/h"),
        ("ko", "long") => ("시속 ", "킬로미터"),
        ("ko", _) => ("", "km/h"),
        ("ja", "long") => ("時速 ", " キロメートル"),
        ("ja", "narrow") => ("", "km/h"),
        ("ja", _) => ("", " km/h"),
        ("zh", "long") if hant => ("每小時 ", " 公里"),
        ("zh", "narrow") if hant => ("", "公里/小時"),
        ("zh", _) if hant => ("", " 公里/小時"),
        _ => return None,
    };
    Some((pre.to_string(), post.to_string()))
}
