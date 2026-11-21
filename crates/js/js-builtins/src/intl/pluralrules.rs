//! `Intl.PluralRules` (ECMA-402 §16).

use fixed_decimal::{Decimal, UnsignedDecimal};
use icu_plurals::{
    PluralCategory, PluralOperands, PluralRules, PluralRulesPreferences, PluralRulesWithRanges,
};
use oxide_js_vm::{CallCtx, HostClass, JsResult, ObjRef, Value, Vm};

use super::decimal::{
    DigitOptions, MathValue, from_f64, put_digit_props, put_rounding_props, round_decimal,
    set_digit_options,
};
use super::{
    alloc_intl, canonicalize_locale_list, coerce_options_to_object, get_string_option,
    make_service, put, put_str, resolve_locale, this_data,
};

pub(crate) static CLASS: HostClass = HostClass {
    name: "Intl.PluralRules",
    parent: None,
    exotic: None,
};

const PROTO: &str = "Intl.PluralRules.prototype";

/// The resolved state of a plural rules object.
#[derive(Debug)]
pub(crate) struct PluralRulesData {
    locale: String,
    ordinal: bool,
    notation: String,
    compact_display: String,
    digits: DigitOptions,
    rules: Option<PluralRulesWithRanges<PluralRules>>,
    data_locale: icu_locale::Locale,
}

/// The CLDR name of a plural category.
pub(crate) fn category_name(c: PluralCategory) -> &'static str {
    match c {
        PluralCategory::Zero => "zero",
        PluralCategory::One => "one",
        PluralCategory::Two => "two",
        PluralCategory::Few => "few",
        PluralCategory::Many => "many",
        PluralCategory::Other => "other",
    }
}

impl PluralRulesData {
    /// The operands of `x` after rounding (and compact/scientific scaling).
    fn operands(&self, x: f64) -> Option<PluralOperands> {
        let MathValue::Finite(d) = from_f64(x) else {
            return None;
        };
        let mut v: Decimal = d;
        v.sign = fixed_decimal::Sign::None;
        let exp: i16 = if self.notation == "standard" || v.absolute.is_zero() {
            0
        } else {
            let m = v.absolute.nonzero_magnitude_start();
            match self.notation.as_str() {
                "scientific" => m,
                "engineering" => m.div_euclid(3) * 3,
                _ => i16::from(super::numberformat::compact_exponent_for(
                    &self.data_locale,
                    self.compact_display == "long",
                    m,
                )),
            }
        };
        if exp != 0 {
            v.absolute.multiply_pow10(-exp);
        }
        let r = round_decimal(&self.digits, &v);
        let abs: UnsignedDecimal = r.absolute;
        if exp > 0 && self.notation == "compact" {
            Some(PluralOperands::from_significand_and_exponent(
                &abs,
                exp.clamp(0, 255) as u8,
            ))
        } else {
            Some(PluralOperands::from(&Decimal::new(
                fixed_decimal::Sign::None,
                abs,
            )))
        }
    }

    fn select(&self, x: f64) -> &'static str {
        let (Some(rules), Some(op)) = (&self.rules, self.operands(x)) else {
            return "other";
        };
        category_name(rules.rules().category_for(op))
    }

    fn select_range(&self, x: f64, y: f64) -> &'static str {
        let (Some(rules), Some(a), Some(b)) = (&self.rules, self.operands(x), self.operands(y))
        else {
            return "other";
        };
        category_name(rules.category_for_range(a, b))
    }

    fn categories(&self) -> Vec<&'static str> {
        let Some(r) = &self.rules else {
            return vec!["other"];
        };
        let cats: Vec<PluralCategory> = r.rules().categories().collect();
        [
            PluralCategory::Zero,
            PluralCategory::One,
            PluralCategory::Two,
            PluralCategory::Few,
            PluralCategory::Many,
            PluralCategory::Other,
        ]
        .into_iter()
        .filter(|c| cats.contains(c))
        .map(category_name)
        .collect()
    }
}

pub(super) fn init(vm: &mut Vm, intl: ObjRef) {
    let (_c, proto) = make_service(vm, intl, "PluralRules", 0, construct, PROTO);
    vm.define_method(proto, "select", 1, |vm, c| {
        let d =
            this_data::<PluralRulesData>(vm, &c.this, &CLASS, "Intl.PluralRules.prototype.select")?;
        let n = vm.to_number(&c.arg(0))?;
        Ok(Value::str(d.select(n)))
    });
    vm.define_method(proto, "selectRange", 2, |vm, c| {
        let d = this_data::<PluralRulesData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.PluralRules.prototype.selectRange",
        )?;
        if c.arg(0).is_undefined() || c.arg(1).is_undefined() {
            return Err(vm.type_error("start and end are required"));
        }
        let x = vm.to_number(&c.arg(0))?;
        let y = vm.to_number(&c.arg(1))?;
        if x.is_nan() || y.is_nan() {
            return Err(vm.range_error("Invalid range: NaN"));
        }
        Ok(Value::str(d.select_range(x, y)))
    });
    vm.define_method(proto, "resolvedOptions", 0, |vm, c| {
        let d = this_data::<PluralRulesData>(
            vm,
            &c.this,
            &CLASS,
            "Intl.PluralRules.prototype.resolvedOptions",
        )?;
        let o = vm.new_object();
        put_str(vm, o, "locale", &d.locale);
        put_str(
            vm,
            o,
            "type",
            if d.ordinal { "ordinal" } else { "cardinal" },
        );
        put_str(vm, o, "notation", &d.notation);
        if d.notation == "compact" {
            put_str(vm, o, "compactDisplay", &d.compact_display);
        }
        put_digit_props(vm, o, &d.digits);
        let cats: Vec<Value> = d.categories().into_iter().map(Value::str).collect();
        let arr = vm.new_array(cats);
        put(vm, o, "pluralCategories", Value::Object(arr));
        put_rounding_props(vm, o, &d.digits);
        Ok(Value::Object(o))
    });
}

fn construct(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Constructor Intl.PluralRules requires 'new'"));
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
    let ty = get_string_option(vm, opts, "type", &["cardinal", "ordinal"], Some("cardinal"))?
        .unwrap_or_default();
    let notation = get_string_option(
        vm,
        opts,
        "notation",
        &["standard", "scientific", "engineering", "compact"],
        Some("standard"),
    )?
    .unwrap_or_default();
    let compact_display = get_string_option(
        vm,
        opts,
        "compactDisplay",
        &["short", "long"],
        Some("short"),
    )?
    .unwrap_or_default();
    let digits = set_digit_options(vm, opts, 0, 3, notation == "compact")?;
    let r = resolve_locale(&requested, &[], &[], |_, _| Vec::new());
    let ordinal = ty == "ordinal";
    let prefs: PluralRulesPreferences = (&r.data_locale).into();
    let rules = if ordinal {
        PluralRulesWithRanges::try_new_ordinal(prefs)
    } else {
        PluralRulesWithRanges::try_new_cardinal(prefs)
    }
    .ok();
    let d = PluralRulesData {
        locale: r.locale,
        ordinal,
        notation,
        compact_display,
        digits,
        rules,
        data_locale: r.data_locale,
    };
    let o = alloc_intl(vm, Some(nt), PROTO, &CLASS, d)?;
    Ok(Value::Object(o))
}
