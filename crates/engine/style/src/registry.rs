//! Registered custom properties (CSS Properties and Values API Level 1):
//! `@property` rules and `CSS.registerProperty()`.
//!
//! A registered custom property has a syntax, an initial value and an
//! inheritance flag. Elements where it is not declared get its initial
//! value (or, when it inherits, their parent's value), so `var()` of a
//! registered property is never the guaranteed-invalid value unless the
//! registration has no initial value (`syntax: "*"` without
//! `initial-value`). Declared values are checked against the syntax at
//! computed-value time (after `var()` substitution): an invalid one acts
//! as `unset`. Typed values are stored in their computed form (lengths
//! in `px`, colours resolved, ...), which is what children inherit and
//! what `getComputedStyle()` shows.
//!
//! <https://drafts.css-houdini.org/css-properties-values-api/>

use std::sync::Arc;

use rustomium_css_parser::{
    BlockItem, ComponentValue, Token, parse_block_contents_from, parse_component_values,
    serialize_component_values,
};

use crate::fxhash::FxHashMap;
use crate::input::{Input, split_commas};
use crate::values::{self, Context, LengthUnit, SpecifiedLP};

/// A data type name of a syntax component (`<length>`, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataType {
    /// `<length>`
    Length,
    /// `<number>`
    Number,
    /// `<percentage>`
    Percentage,
    /// `<length-percentage>`
    LengthPercentage,
    /// `<color>`
    Color,
    /// `<image>`
    Image,
    /// `<url>`
    Url,
    /// `<integer>`
    Integer,
    /// `<angle>`
    Angle,
    /// `<time>`
    Time,
    /// `<resolution>`
    Resolution,
    /// `<transform-function>`
    TransformFunction,
    /// `<custom-ident>`
    CustomIdent,
    /// `<transform-list>` (no multiplier allowed: it is one already)
    TransformList,
    /// `<string>`
    String,
    /// A literal identifier.
    Ident(Box<str>),
}

/// The multiplier of a syntax component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Multiplier {
    /// One value.
    One,
    /// `+`: a space-separated list.
    Space,
    /// `#`: a comma-separated list.
    Comma,
}

/// A syntax component: a type and its multiplier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxComponent {
    /// The type.
    pub ty: DataType,
    /// The multiplier.
    pub multiplier: Multiplier,
}

/// A syntax definition (the `syntax` descriptor).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Syntax {
    /// `*`: any token sequence.
    Universal,
    /// Alternatives (`<length> | auto`), tried in order.
    Components(Vec<SyntaxComponent>),
}

/// Whether `name` is a CSS-wide keyword (or `default`), which a
/// `<custom-ident>` and a syntax's literal identifiers may not be.
fn reserved_ident(name: &str) -> bool {
    [
        "initial",
        "inherit",
        "unset",
        "revert",
        "revert-layer",
        "default",
    ]
    .iter()
    .any(|k| name.eq_ignore_ascii_case(k))
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_' || !c.is_ascii()
}

impl Syntax {
    /// Parses a syntax string (CSS Properties and Values API §5.4).
    pub fn parse(text: &str) -> Option<Syntax> {
        let ws = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c');
        let text = text.trim_matches(ws);
        if text.is_empty() {
            return None;
        }
        if text == "*" {
            return Some(Syntax::Universal);
        }
        let mut out = Vec::new();
        for part in text.split('|') {
            let part = part.trim_matches(ws);
            if part.is_empty() {
                return None;
            }
            let (body, multiplier) = if let Some(b) = part.strip_suffix('+') {
                (b, Multiplier::Space)
            } else if let Some(b) = part.strip_suffix('#') {
                (b, Multiplier::Comma)
            } else {
                (part, Multiplier::One)
            };
            let ty = if let Some(inner) = body.strip_prefix('<') {
                let name = inner.strip_suffix('>')?;
                match name {
                    "length" => DataType::Length,
                    "number" => DataType::Number,
                    "percentage" => DataType::Percentage,
                    "length-percentage" => DataType::LengthPercentage,
                    "color" => DataType::Color,
                    "image" => DataType::Image,
                    "url" => DataType::Url,
                    "integer" => DataType::Integer,
                    "angle" => DataType::Angle,
                    "time" => DataType::Time,
                    "resolution" => DataType::Resolution,
                    "transform-function" => DataType::TransformFunction,
                    "custom-ident" => DataType::CustomIdent,
                    "string" => DataType::String,
                    "transform-list" if multiplier == Multiplier::One => DataType::TransformList,
                    _ => return None,
                }
            } else {
                // A literal identifier (no escapes, no CSS-wide keyword).
                let mut chars = body.chars();
                let first = chars.next()?;
                let starts_ok = first.is_ascii_alphabetic()
                    || first == '_'
                    || !first.is_ascii()
                    || (first == '-'
                        && body[1..].chars().next().is_some_and(|c| {
                            c == '-' || c.is_ascii_alphabetic() || c == '_' || !c.is_ascii()
                        }));
                if !starts_ok || !body.chars().all(is_name_char) || reserved_ident(body) {
                    return None;
                }
                DataType::Ident(body.into())
            };
            out.push(SyntaxComponent { ty, multiplier });
        }
        Some(Syntax::Components(out))
    }

    /// Whether this is `*`.
    pub fn is_universal(&self) -> bool {
        matches!(self, Syntax::Universal)
    }

    /// The computed value of `values` for this syntax, or `None` when it
    /// does not match. With `ctx`, relative lengths are computed against
    /// it; without one (initial values), only computationally independent
    /// values match.
    pub fn compute(
        &self,
        values: &[ComponentValue],
        ctx: Option<&Context>,
    ) -> Option<Arc<[ComponentValue]>> {
        let values = trim(values);
        match self {
            Syntax::Universal => Some(values.into()),
            Syntax::Components(cs) => {
                if values.is_empty() {
                    return None;
                }
                let text = cs.iter().find_map(|c| compute_component(c, values, ctx))?;
                Some(parse_component_values(&text).output.into())
            }
        }
    }

    /// Whether `values` match this syntax (with relative lengths allowed).
    pub fn matches(&self, values: &[ComponentValue]) -> bool {
        match self {
            Syntax::Universal => true,
            Syntax::Components(cs) => {
                let values = trim(values);
                !values.is_empty()
                    && cs
                        .iter()
                        .any(|c| compute_component(c, values, Some(&Context::default())).is_some())
            }
        }
    }
}

fn trim(values: &[ComponentValue]) -> &[ComponentValue] {
    let start = values
        .iter()
        .position(|v| !v.is_whitespace())
        .unwrap_or(values.len());
    let end = values
        .iter()
        .rposition(|v| !v.is_whitespace())
        .map_or(start, |e| e + 1);
    &values[start..end.max(start)]
}

/// Splits on top-level whitespace (for `+` lists).
fn split_spaces(values: &[ComponentValue]) -> Vec<&[ComponentValue]> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, v) in values.iter().enumerate() {
        if v.is_whitespace() {
            if let Some(s) = start.take() {
                out.push(&values[s..i]);
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(s) = start {
        out.push(&values[s..]);
    }
    out
}

fn compute_component(
    c: &SyntaxComponent,
    values: &[ComponentValue],
    ctx: Option<&Context>,
) -> Option<String> {
    match c.multiplier {
        Multiplier::One => compute_single(&c.ty, values, ctx),
        Multiplier::Space => {
            let parts = split_spaces(values);
            if parts.is_empty() {
                return None;
            }
            let items: Option<Vec<String>> = parts
                .into_iter()
                .map(|p| compute_single(&c.ty, p, ctx))
                .collect();
            Some(items?.join(" "))
        }
        Multiplier::Comma => {
            let items: Option<Vec<String>> = split_commas(values)
                .into_iter()
                .map(|p| compute_single(&c.ty, trim(p), ctx))
                .collect();
            Some(items?.join(", "))
        }
    }
}

/// Formats a number as computed values serialize them.
fn num(v: f64) -> String {
    if !v.is_finite() {
        return if v.is_nan() {
            "NaN".into()
        } else if v > 0.0 {
            "infinity".into()
        } else {
            "-infinity".into()
        };
    }
    let r = (v * 1_000_000.0).round() / 1_000_000.0;
    if r == r.trunc() && r.abs() < 1e15 {
        format!("{}", r as i64)
    } else {
        let s = format!("{r}");
        s
    }
}

/// Whether a length unit computes without context.
fn absolute_unit(u: LengthUnit) -> bool {
    matches!(
        u,
        LengthUnit::Px
            | LengthUnit::Cm
            | LengthUnit::Mm
            | LengthUnit::In
            | LengthUnit::Pt
            | LengthUnit::Pc
            | LengthUnit::Q
    )
}

/// Whether a specified length-percentage is computationally independent.
fn lp_independent(lp: &SpecifiedLP) -> bool {
    match lp {
        SpecifiedLP::Length(l) => absolute_unit(l.unit),
        SpecifiedLP::Percentage(_) => true,
        SpecifiedLP::Calc(c) => c.is_context_free(),
    }
}

/// One value of type `ty` that is all of `values`.
fn compute_single(
    ty: &DataType,
    values: &[ComponentValue],
    ctx: Option<&Context>,
) -> Option<String> {
    let values = trim(values);
    let mut input = Input::new(values);
    let whole = |input: &Input<'_>| input.is_exhausted();
    let dflt = Context::default();
    let c = ctx.unwrap_or(&dflt);
    let out = match ty {
        DataType::Length => {
            let lp = values::parse_length(&mut input)?;
            if ctx.is_none() && !lp_independent(&lp) {
                return None;
            }
            let v = lp.compute(c);
            format!("{}px", num(f64::from(v.px)))
        }
        DataType::LengthPercentage => {
            let lp = values::parse_length_percentage(&mut input)?;
            if ctx.is_none() && !lp_independent(&lp) {
                return None;
            }
            let v = lp.compute(c);
            match (v.px != 0.0, v.fraction != 0.0) {
                (_, false) if !matches!(lp, SpecifiedLP::Percentage(_)) => {
                    format!("{}px", num(f64::from(v.px)))
                }
                (false, _) => format!("{}%", num(f64::from(v.fraction) * 100.0)),
                _ => {
                    let sign = if v.px < 0.0 { '-' } else { '+' };
                    format!(
                        "calc({}% {sign} {}px)",
                        num(f64::from(v.fraction) * 100.0),
                        num(f64::from(v.px.abs()))
                    )
                }
            }
        }
        DataType::Number => num(f64::from(values::parse_number(&mut input)?)),
        DataType::Integer => format!("{}", values::parse_integer(&mut input)?),
        DataType::Percentage => {
            format!("{}%", num(f64::from(values::parse_percentage(&mut input)?)))
        }
        DataType::Angle => format!(
            "{}deg",
            num(f64::from(values::parse_angle(&mut input, false)?))
        ),
        DataType::Time => format!("{}s", num(parse_time(&mut input)?)),
        DataType::Resolution => format!("{}dppx", num(parse_resolution(&mut input)?)),
        DataType::Color => {
            let color = crate::color::parse_color(&mut input)?;
            match color {
                crate::color::SpecifiedColor::CurrentColor => "currentcolor".into(),
                other => other.to_css_string(),
            }
        }
        DataType::CustomIdent => {
            let name = input.ident()?;
            if reserved_ident(name) {
                return None;
            }
            let mut s = String::new();
            rustomium_css_parser::serialize_identifier(name, &mut s);
            s
        }
        DataType::Ident(name) => {
            let got = input.ident()?;
            if got != &**name {
                return None;
            }
            got.to_owned()
        }
        DataType::String => {
            let s = input.string()?;
            let mut out = String::new();
            rustomium_css_parser::serialize_string(s, &mut out);
            out
        }
        DataType::Url => {
            let v = input.next()?;
            let ok = match v {
                ComponentValue::Token(Token::Url(_), _) => true,
                ComponentValue::Function(f) => f.name.eq_ignore_ascii_case("url"),
                _ => false,
            };
            if !ok {
                return None;
            }
            serialize_component_values(std::slice::from_ref(v))
        }
        DataType::Image => {
            let v = input.next()?;
            let ok = match v {
                ComponentValue::Token(Token::Url(_), _) => true,
                ComponentValue::Function(f) => {
                    let n = f.name.to_ascii_lowercase();
                    n == "url"
                        || n.ends_with("gradient")
                        || n == "image-set"
                        || n == "-webkit-image-set"
                        || n == "cross-fade"
                        || n == "image"
                }
                _ => false,
            };
            if !ok {
                return None;
            }
            serialize_component_values(std::slice::from_ref(v))
        }
        DataType::TransformFunction => {
            let f = input.function()?;
            if !whole(&input) {
                return None;
            }
            // Valid when it parses as a one-function transform list.
            let mut i = Input::new(values);
            crate::transform::parse_longhand(crate::properties::LonghandId::Transform, &mut i)?;
            if !i.is_exhausted() {
                return None;
            }
            if ctx.is_none() && !transform_independent(values) {
                return None;
            }
            compute_transform_text(f, c)?
        }
        DataType::TransformList => {
            let mut i = Input::new(values);
            crate::transform::parse_longhand(crate::properties::LonghandId::Transform, &mut i)?;
            if !i.is_exhausted() || values.iter().any(|v| v.is_ident("none")) {
                return None;
            }
            if ctx.is_none() && !transform_independent(values) {
                return None;
            }
            let mut parts = Vec::new();
            let mut i = Input::new(values);
            while let Some(f) = i.function() {
                parts.push(compute_transform_text(f, c)?);
            }
            parts.join(" ")
        }
    };
    whole(&input).then_some(out)
}

/// Whether a transform has no relative lengths.
fn transform_independent(values: &[ComponentValue]) -> bool {
    values.iter().all(|v| match v {
        ComponentValue::Token(Token::Dimension(_, u), _) => {
            LengthUnit::from_name(u).is_none_or(absolute_unit)
        }
        ComponentValue::Function(f) => transform_independent(&f.arguments),
        ComponentValue::Block(b) => transform_independent(&b.contents),
        _ => true,
    })
}

/// A transform function with its lengths computed (`translateX(2em)` →
/// `translateX(32px)`), other arguments as written.
fn compute_transform_text(f: &rustomium_css_parser::Function, ctx: &Context) -> Option<String> {
    let mut args = Vec::new();
    for part in split_commas(&f.arguments) {
        let part = trim(part);
        let mut words = Vec::new();
        for w in split_spaces(part) {
            let mut i = Input::new(w);
            let text = match values::parse_length(&mut i) {
                Some(lp)
                    if i.is_exhausted()
                        && !matches!(w, [ComponentValue::Token(Token::Number(_), _)]) =>
                {
                    format!("{}px", num(f64::from(lp.compute(ctx).px)))
                }
                _ => serialize_component_values(w).trim().to_owned(),
            };
            words.push(text);
        }
        args.push(words.join(" "));
    }
    Some(format!(
        "{}({})",
        f.name.to_ascii_lowercase(),
        args.join(", ")
    ))
}

/// `<time>` in seconds.
fn parse_time(input: &mut Input<'_>) -> Option<f64> {
    input.try_parse(|i| match i.next()? {
        ComponentValue::Token(Token::Dimension(n, unit), _) => {
            match unit.to_ascii_lowercase().as_str() {
                "s" => Some(n.value),
                "ms" => Some(n.value / 1000.0),
                _ => None,
            }
        }
        _ => None,
    })
}

/// `<resolution>` in dppx.
fn parse_resolution(input: &mut Input<'_>) -> Option<f64> {
    input.try_parse(|i| match i.next()? {
        ComponentValue::Token(Token::Dimension(n, unit), _) => {
            match unit.to_ascii_lowercase().as_str() {
                "dppx" | "x" => Some(n.value),
                "dpi" => Some(n.value / 96.0),
                "dpcm" => Some(n.value * 2.54 / 96.0),
                _ => None,
            }
        }
        _ => None,
    })
}

/// A registered custom property.
#[derive(Debug, Clone, PartialEq)]
pub struct PropertyRegistration {
    /// The property name (`--x`).
    pub name: Arc<str>,
    /// The syntax.
    pub syntax: Syntax,
    /// The syntax as given.
    pub syntax_text: Arc<str>,
    /// Whether the property inherits.
    pub inherits: bool,
    /// The initial value, computed (`None`: the guaranteed-invalid value,
    /// only with the universal syntax).
    pub initial: Option<Arc<[ComponentValue]>>,
    /// The initial value as given (for the CSSOM).
    pub initial_text: Option<Arc<str>>,
}

/// Why a registration is invalid (`CSS.registerProperty()` throws a
/// `SyntaxError` for these).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationError {
    /// The name is not a custom property name.
    Name,
    /// The syntax string is invalid.
    Syntax,
    /// The initial value is missing (required unless the syntax is `*`).
    MissingInitial,
    /// The initial value does not match the syntax or is not
    /// computationally independent.
    Initial,
}

/// Whether `name` is a custom property name.
pub fn is_custom_property_name(name: &str) -> bool {
    name.starts_with("--")
}

impl PropertyRegistration {
    /// A registration from its parts (`initial`: the initial value's
    /// text).
    pub fn new(
        name: &str,
        syntax: &str,
        inherits: bool,
        initial: Option<&str>,
    ) -> Result<PropertyRegistration, RegistrationError> {
        if !is_custom_property_name(name) {
            return Err(RegistrationError::Name);
        }
        let syn = Syntax::parse(syntax).ok_or(RegistrationError::Syntax)?;
        let initial_values = initial.map(|t| parse_component_values(t).output);
        Self::from_values(name, syn, syntax, inherits, initial_values, true)
    }

    fn from_values(
        name: &str,
        syntax: Syntax,
        syntax_text: &str,
        inherits: bool,
        initial: Option<Vec<ComponentValue>>,
        require_initial: bool,
    ) -> Result<PropertyRegistration, RegistrationError> {
        let initial_text = initial
            .as_ref()
            .map(|v| Arc::from(serialize_component_values(trim(v)).trim()));
        let computed = match (&syntax, initial) {
            (Syntax::Universal, None) => None,
            (Syntax::Universal, Some(v)) => {
                if crate::input::contains_var(&v) || contains_relative(&v) {
                    return Err(RegistrationError::Initial);
                }
                Some(Arc::from(trim(&v)))
            }
            (_, None) if require_initial => return Err(RegistrationError::MissingInitial),
            // (An `@property` rule without one: the guaranteed-invalid value.)
            (_, None) => None,
            (s, Some(v)) => {
                if crate::input::contains_var(&v) {
                    return Err(RegistrationError::Initial);
                }
                Some(s.compute(&v, None).ok_or(RegistrationError::Initial)?)
            }
        };
        Ok(PropertyRegistration {
            name: name.into(),
            syntax,
            syntax_text: syntax_text.into(),
            inherits,
            initial: computed,
            initial_text,
        })
    }
}

/// Whether a universal-syntax value has relative lengths (not
/// computationally independent: the spec's own check is about `em` and
/// the like in any token).
fn contains_relative(values: &[ComponentValue]) -> bool {
    values.iter().any(|v| match v {
        ComponentValue::Token(Token::Dimension(_, u), _) => {
            LengthUnit::from_name(u).is_some_and(|u| !absolute_unit(u))
        }
        ComponentValue::Function(f) => contains_relative(&f.arguments),
        ComponentValue::Block(b) => contains_relative(&b.contents),
        _ => false,
    })
}

/// Parses a `@property` rule (`None`: invalid, the rule is ignored).
pub fn parse_property_rule(
    prelude: &[ComponentValue],
    block: Vec<ComponentValue>,
) -> Option<PropertyRegistration> {
    let name = match trim(prelude) {
        [ComponentValue::Token(Token::Ident(n), _)] if is_custom_property_name(n) => n.clone(),
        _ => return None,
    };
    let mut syntax: Option<String> = None;
    let mut inherits: Option<bool> = None;
    let mut initial: Option<Vec<ComponentValue>> = None;
    for item in parse_block_contents_from(block) {
        let BlockItem::Declaration(d) = item else {
            continue;
        };
        if d.important {
            continue;
        }
        match d.name.to_ascii_lowercase().as_str() {
            "syntax" => {
                // (An invalid declaration is dropped, like any other.)
                if let [ComponentValue::Token(Token::String(s), _)] = trim(&d.value)
                    && Syntax::parse(s).is_some()
                {
                    syntax = Some(s.to_string());
                }
            }
            "inherits" => match trim(&d.value) {
                [v] if v.is_ident("true") => inherits = Some(true),
                [v] if v.is_ident("false") => inherits = Some(false),
                _ => {}
            },
            "initial-value" => initial = Some(d.value.clone()),
            _ => {}
        }
    }
    // A missing (or dropped) `syntax` is `"*"` and a missing `inherits` is
    // `true`; only an invalid `initial-value` invalidates the rule.
    let syntax_text = syntax.unwrap_or_else(|| "*".to_string());
    let syn = Syntax::parse(&syntax_text)?;
    PropertyRegistration::from_values(
        &name,
        syn,
        &syntax_text,
        inherits.unwrap_or(true),
        initial,
        false,
    )
    .ok()
}

/// The registered custom properties of a document: `CSS.registerProperty()`
/// registrations, then the last valid `@property` rule of each name.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Registry {
    map: FxHashMap<Arc<str>, Arc<PropertyRegistration>>,
    /// The registrations in a fixed order.
    all: Vec<Arc<PropertyRegistration>>,
}

impl Registry {
    /// A registry of `script` registrations (which win) and `rules` (in
    /// document order: the last of a name wins).
    pub fn new<'a>(
        script: impl IntoIterator<Item = Arc<PropertyRegistration>>,
        rules: impl IntoIterator<Item = &'a Arc<PropertyRegistration>>,
    ) -> Registry {
        let mut map: FxHashMap<Arc<str>, Arc<PropertyRegistration>> = FxHashMap::default();
        for r in rules {
            map.insert(r.name.clone(), r.clone());
        }
        for r in script {
            map.insert(r.name.clone(), r);
        }
        let mut all: Vec<_> = map.values().cloned().collect();
        all.sort_by(|a, b| a.name.cmp(&b.name));
        Registry { map, all }
    }

    /// Whether nothing is registered.
    pub fn is_empty(&self) -> bool {
        self.all.is_empty()
    }

    /// The registration of `name`.
    pub fn get(&self, name: &str) -> Option<&Arc<PropertyRegistration>> {
        if self.all.is_empty() {
            return None;
        }
        self.map.get(name)
    }

    /// Every registration.
    pub fn iter(&self) -> impl Iterator<Item = &Arc<PropertyRegistration>> {
        self.all.iter()
    }
}
