//! Media queries: parsing and evaluation against a [`Device`].
//!
//! <https://www.w3.org/TR/mediaqueries-4/> (and the `prefers-*` features of
//! <https://www.w3.org/TR/mediaqueries-5/>).
//!
//! Lengths in media queries use the initial font size (16px) for `em`/`rem`.

use rustomium_css_parser::{BlockKind, ComponentValue, Token, parse_component_values};

use crate::computed::{ColorScheme, Device};
use crate::input::{Input, split_commas};
use crate::values::{Context, LengthUnit};

/// The environment media queries are evaluated in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MediaContext {
    /// The device.
    pub device: Device,
    /// Whether scripting is enabled (`@media (scripting)`).
    pub scripting: bool,
    /// The screen's width and height in CSS px (`device-width`,
    /// `device-height`, `device-aspect-ratio`); `None`: unknown, the
    /// viewport's are used.
    pub screen: Option<(f32, f32)>,
    /// The media type is `print` (paged media, see [`set_print_media`]),
    /// not `screen`.
    pub print: bool,
}

impl MediaContext {
    /// The context of `device` on this thread's screen (see
    /// [`set_screen_size`]).
    pub fn new(device: Device, scripting: bool) -> MediaContext {
        MediaContext {
            device,
            scripting,
            screen: screen_size(),
            print: print_media(),
        }
    }
}

thread_local! {
    /// The screen the documents styled on this thread are shown on.
    static SCREEN_SIZE: std::cell::Cell<Option<(f32, f32)>> = const { std::cell::Cell::new(None) };
}

/// Sets the size in CSS px of the screen the documents styled on this
/// thread are shown on (`None`: unknown). Returns whether it changed.
pub fn set_screen_size(size: Option<(f32, f32)>) -> bool {
    let size = size.filter(|&(w, h)| w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0);
    SCREEN_SIZE.with(|s| s.replace(size) != size)
}

/// The size of this thread's screen (see [`set_screen_size`]).
pub fn screen_size() -> Option<(f32, f32)> {
    SCREEN_SIZE.with(std::cell::Cell::get)
}

static REDUCED_MOTION: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Sets the user's `prefers-reduced-motion` preference (process-wide).
pub fn set_prefers_reduced_motion(reduce: bool) {
    REDUCED_MOTION.store(reduce, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the user prefers reduced motion (`prefers-reduced-motion: reduce`).
pub fn prefers_reduced_motion() -> bool {
    REDUCED_MOTION.load(std::sync::atomic::Ordering::Relaxed)
}

thread_local! {
    /// Documents styled on this thread are printed (`@media print`
    /// matches, `screen` does not).
    static PRINT_MEDIA: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Styles documents of this thread for printing (the media type is `print`
/// instead of `screen`). A renderer that prints does nothing else.
pub fn set_print_media(print: bool) {
    PRINT_MEDIA.with(|p| p.set(print));
}

/// Whether the media type is `print` on this thread.
pub fn print_media() -> bool {
    PRINT_MEDIA.with(std::cell::Cell::get)
}

/// A media type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaType {
    /// `all`
    All,
    /// `screen`
    Screen,
    /// `print`
    Print,
    /// Any other (deprecated or unknown) type: never matches.
    Other,
}

/// A comparison in a range feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeOp {
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `=`
    Eq,
    /// `>=`
    Ge,
    /// `>`
    Gt,
}

impl RangeOp {
    fn flip(self) -> RangeOp {
        match self {
            RangeOp::Lt => RangeOp::Gt,
            RangeOp::Le => RangeOp::Ge,
            RangeOp::Eq => RangeOp::Eq,
            RangeOp::Ge => RangeOp::Le,
            RangeOp::Gt => RangeOp::Lt,
        }
    }

    fn test(self, a: f64, b: f64) -> bool {
        const EPS: f64 = 1e-6;
        match self {
            RangeOp::Lt => a < b - EPS,
            RangeOp::Le => a <= b + EPS,
            RangeOp::Eq => (a - b).abs() <= EPS,
            RangeOp::Ge => a >= b - EPS,
            RangeOp::Gt => a > b + EPS,
        }
    }
}

/// A media feature value.
#[derive(Debug, Clone, PartialEq)]
pub enum FeatureValue {
    /// A number, a length in px, a resolution in dppx or a ratio, as f64.
    Number(f64),
    /// An identifier (lowercased).
    Ident(Box<str>),
}

/// A media feature test.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaFeature {
    /// The feature name, lowercased, without `min-`/`max-`.
    pub name: Box<str>,
    /// `None` for boolean context; otherwise comparisons `feature <op> value`.
    pub tests: Option<Vec<(RangeOp, FeatureValue)>>,
}

/// A media condition.
#[derive(Debug, Clone, PartialEq)]
pub enum MediaCondition {
    /// A feature test.
    Feature(MediaFeature),
    /// `not`
    Not(Box<MediaCondition>),
    /// `and`
    And(Vec<MediaCondition>),
    /// `or`
    Or(Vec<MediaCondition>),
    /// Unknown syntax (`<general-enclosed>`): evaluates to false.
    Unknown,
}

/// One media query.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaQuery {
    /// `not`
    pub negated: bool,
    /// The media type.
    pub media_type: MediaType,
    /// The condition after `and` (or the whole query).
    pub condition: Option<MediaCondition>,
    /// The query failed to parse: it matches nothing (`not all`).
    pub invalid: bool,
}

/// A media query list. An empty list matches everything.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MediaQueryList {
    /// The queries.
    pub queries: Vec<MediaQuery>,
}

impl MediaQueryList {
    /// Parses a media query list from component values.
    pub fn parse(values: &[ComponentValue]) -> MediaQueryList {
        if values.iter().all(ComponentValue::is_whitespace) {
            return MediaQueryList::default();
        }
        let queries = split_commas(values)
            .into_iter()
            .map(|q| {
                parse_query(q).unwrap_or(MediaQuery {
                    negated: false,
                    media_type: MediaType::All,
                    condition: None,
                    invalid: true,
                })
            })
            .collect();
        MediaQueryList { queries }
    }

    /// Parses a media query list from text (e.g. a `media` attribute).
    pub fn parse_str(text: &str) -> MediaQueryList {
        MediaQueryList::parse(&parse_component_values(text).output)
    }

    /// Whether the list matches.
    pub fn evaluate(&self, ctx: &MediaContext) -> bool {
        self.queries.is_empty() || self.queries.iter().any(|q| q.evaluate(ctx))
    }
}

impl MediaQuery {
    /// Whether the query matches.
    pub fn evaluate(&self, ctx: &MediaContext) -> bool {
        if self.invalid {
            return false;
        }
        let type_ok = match self.media_type {
            MediaType::All => true,
            MediaType::Screen => !ctx.print,
            MediaType::Print => ctx.print,
            MediaType::Other => false,
        };
        // An unknown condition makes the query false, `not` or not
        // (Media Queries 4 §3.2: three-valued logic).
        let cond_ok = match &self.condition {
            None => true,
            Some(c) => match c.evaluate3(ctx) {
                Some(b) => b,
                None => return false,
            },
        };
        (type_ok && cond_ok) != self.negated
    }
}

impl MediaCondition {
    /// Evaluates the condition (unknown is false).
    pub fn evaluate(&self, ctx: &MediaContext) -> bool {
        self.evaluate3(ctx) == Some(true)
    }

    /// Evaluates the condition with three-valued logic (`None`: unknown):
    /// `<general-enclosed>` and unknown features are unknown, `not
    /// unknown` is unknown, `and` and `or` follow Kleene logic.
    pub fn evaluate3(&self, ctx: &MediaContext) -> Option<bool> {
        match self {
            MediaCondition::Feature(f) => f.evaluate3(ctx),
            MediaCondition::Not(c) => c.evaluate3(ctx).map(|b| !b),
            MediaCondition::And(cs) => {
                let mut unknown = false;
                for c in cs {
                    match c.evaluate3(ctx) {
                        Some(false) => return Some(false),
                        None => unknown = true,
                        Some(true) => {}
                    }
                }
                (!unknown).then_some(true)
            }
            MediaCondition::Or(cs) => {
                let mut unknown = false;
                for c in cs {
                    match c.evaluate3(ctx) {
                        Some(true) => return Some(true),
                        None => unknown = true,
                        Some(false) => {}
                    }
                }
                (!unknown).then_some(false)
            }
            MediaCondition::Unknown => None,
        }
    }
}

fn parse_query(values: &[ComponentValue]) -> Option<MediaQuery> {
    let mut input = Input::new(values);
    // A query starting with a condition.
    if let Some(ComponentValue::Block(_)) = input.peek() {
        let cond = parse_condition(&mut input, true)?;
        return input.is_exhausted().then_some(MediaQuery {
            negated: false,
            media_type: MediaType::All,
            condition: Some(cond),
            invalid: false,
        });
    }
    // `not <media-in-parens>` (a `<general-enclosed>` function too).
    if input.peek().is_some_and(|v| v.is_ident("not"))
        && let Some(ComponentValue::Block(_) | ComponentValue::Function(_)) =
            Input::new(input.rest()).try_parse(|i| {
                i.next()?;
                i.next()
            })
    {
        let cond = parse_condition(&mut input, true)?;
        return input.is_exhausted().then_some(MediaQuery {
            negated: false,
            media_type: MediaType::All,
            condition: Some(cond),
            invalid: false,
        });
    }
    let mut negated = false;
    if input.expect_ident("not") {
        negated = true;
    } else {
        input.expect_ident("only");
    }
    let ty = input.ident()?.to_ascii_lowercase();
    let media_type = match ty.as_str() {
        "all" => MediaType::All,
        "screen" => MediaType::Screen,
        "print" => MediaType::Print,
        "only" | "not" | "and" | "or" | "layer" => return None,
        _ => MediaType::Other,
    };
    let condition = if input.expect_ident("and") {
        Some(parse_condition(&mut input, false)?)
    } else {
        None
    };
    input.is_exhausted().then_some(MediaQuery {
        negated,
        media_type,
        condition,
        invalid: false,
    })
}

/// Parses a `<media-condition>` (also the size queries of `@container`).
pub fn parse_media_condition(input: &mut Input<'_>) -> Option<MediaCondition> {
    parse_condition(input, true)
}

/// `<media-condition>` (with `or` allowed when `allow_or`).
fn parse_condition(input: &mut Input<'_>, allow_or: bool) -> Option<MediaCondition> {
    if input.expect_ident("not") {
        return Some(MediaCondition::Not(Box::new(parse_in_parens(input)?)));
    }
    let first = parse_in_parens(input)?;
    let mut items = vec![first];
    let mut op: Option<&str> = None;
    loop {
        let this = if input.expect_ident("and") {
            "and"
        } else if allow_or && input.expect_ident("or") {
            "or"
        } else {
            break;
        };
        if op.is_some_and(|o| o != this) {
            return None;
        }
        op = Some(this);
        items.push(parse_in_parens(input)?);
    }
    Some(match op {
        None => items.pop()?,
        Some("and") => MediaCondition::And(items),
        _ => MediaCondition::Or(items),
    })
}

fn parse_in_parens(input: &mut Input<'_>) -> Option<MediaCondition> {
    match input.next()? {
        ComponentValue::Block(b) if b.kind == BlockKind::Paren => {
            let mut inner = Input::new(&b.contents);
            if let Some(c) = inner.try_parse(|i| {
                let c = parse_condition(i, true)?;
                i.is_exhausted().then_some(c)
            }) {
                return Some(c);
            }
            let mut inner = Input::new(&b.contents);
            Some(match parse_feature(&mut inner) {
                Some((f, true)) if inner.is_exhausted() => MediaCondition::Feature(f),
                _ => MediaCondition::Unknown,
            })
        }
        // `<general-enclosed>`: a function.
        ComponentValue::Function(_) => Some(MediaCondition::Unknown),
        _ => None,
    }
}

fn parse_op(input: &mut Input<'_>) -> Option<RangeOp> {
    input.try_parse(|i| {
        let first = i.next()?;
        let c = match first.token()? {
            Token::Delim(c @ ('<' | '>' | '=')) => *c,
            _ => return None,
        };
        if c == '=' {
            return Some(RangeOp::Eq);
        }
        // `<=`/`>=` must be adjacent.
        let eq = matches!(i.peek_raw(), Some(v) if v.is_delim('='));
        if eq {
            i.next_raw();
        }
        Some(match (c, eq) {
            ('<', false) => RangeOp::Lt,
            ('<', true) => RangeOp::Le,
            ('>', false) => RangeOp::Gt,
            _ => RangeOp::Ge,
        })
    })
}

/// What kind of value a media feature value was written as (for checking
/// it against the feature's type).
#[derive(Debug, Clone, Copy, PartialEq)]
enum ValueKind {
    /// An `<integer>` token.
    Integer,
    /// A `<number>` that is not an integer token (or a math function).
    Number,
    /// `<number> / <number>`.
    Ratio,
    /// A `<length>`.
    Length,
    /// A `<resolution>`.
    Resolution,
    /// An identifier.
    Ident,
}

/// A number of a media feature value: a number token, or a math function
/// that resolves to a number (`calc(-1)`), with whether it was a
/// negative literal.
fn feature_number(input: &mut Input<'_>) -> Option<(f64, bool, bool)> {
    input.try_parse(|i| match i.next()? {
        ComponentValue::Token(Token::Number(n), _) => Some((n.value, n.value < 0.0, n.is_integer)),
        ComponentValue::Function(f) if crate::values::is_math_function(&f.name) => {
            let c = crate::values::parse_math_function(f)?;
            (c.kind()? == crate::values::CalcKind::Number && c.is_context_free())
                .then(|| (c.eval(&Context::default(), 0.0).number, false, false))
        }
        _ => None,
    })
}

fn parse_value(input: &mut Input<'_>) -> Option<(FeatureValue, ValueKind, bool)> {
    input.try_parse(|i| {
        if let Some((n, negative, integer)) = feature_number(i) {
            // `<ratio>`: number [/ number] (math functions below zero
            // clamp to zero, negative literals are invalid).
            if let Some((d, d_negative, _)) = i.try_parse(|i| {
                if !i.delim('/') {
                    return None;
                }
                feature_number(i)
            }) {
                let (n, d) = (n.max(0.0), d.max(0.0));
                let v = if d == 0.0 { f64::INFINITY } else { n / d };
                return Some((
                    FeatureValue::Number(v),
                    ValueKind::Ratio,
                    negative || d_negative,
                ));
            }
            let kind = if integer {
                ValueKind::Integer
            } else {
                ValueKind::Number
            };
            return Some((FeatureValue::Number(n), kind, negative));
        }
        if let Some(r) = i.try_parse(|i| match i.next()? {
            ComponentValue::Function(f) if crate::values::is_math_function(&f.name) => {
                match crate::values::parse_math_function(f) {
                    Some(c) => (c.kind()? == crate::values::CalcKind::Length).then(|| {
                        let px = c.eval(&Context::default(), 0.0).px;
                        (FeatureValue::Number(px), ValueKind::Length, false)
                    }),
                    // A math function of a type the calc engine lacks
                    // (`calc(6x / 2)`): a resolution that matches nothing.
                    None => Some((FeatureValue::Number(f64::NAN), ValueKind::Resolution, false)),
                }
            }
            _ => None,
        }) {
            return Some(r);
        }
        let v = i.next()?;
        Some(match v.token()? {
            Token::Dimension(n, unit) => {
                let lower = unit.to_ascii_lowercase();
                let (v, kind) = match lower.as_str() {
                    "dpi" => (n.value / 96.0, ValueKind::Resolution),
                    "dpcm" => (n.value * 2.54 / 96.0, ValueKind::Resolution),
                    "dppx" | "x" => (n.value, ValueKind::Resolution),
                    _ => {
                        let unit = LengthUnit::from_name(unit)?;
                        let px = crate::values::Length {
                            value: n.f32(),
                            unit,
                        }
                        .to_px(&Context::default());
                        (f64::from(px), ValueKind::Length)
                    }
                };
                (FeatureValue::Number(v), kind, n.value < 0.0)
            }
            Token::Ident(s) => (
                FeatureValue::Ident(s.to_ascii_lowercase().into()),
                ValueKind::Ident,
                false,
            ),
            _ => return None,
        })
    })
}

/// The type of a known media feature.
#[derive(Debug, Clone, Copy, PartialEq)]
enum FeatureType {
    /// A range feature taking lengths.
    Length,
    /// A range feature taking ratios.
    Ratio,
    /// A range feature taking non-negative integers.
    Integer,
    /// A range feature taking resolutions.
    Resolution,
    /// A range feature taking numbers.
    Number,
    /// A discrete feature taking `0` or `1` (`grid`).
    Boolean,
    /// A discrete feature taking one of these keywords.
    Keywords(&'static [&'static str]),
}

fn feature_type(name: &str) -> Option<FeatureType> {
    use FeatureType::*;
    Some(match name {
        "width" | "height" | "device-width" | "device-height" => Length,
        "aspect-ratio" | "device-aspect-ratio" => Ratio,
        "color" | "color-index" | "monochrome" => Integer,
        "resolution" => Resolution,
        "device-pixel-ratio" | "transform-3d" => Number,
        "grid" => Boolean,
        "orientation" => Keywords(&["portrait", "landscape"]),
        "scan" => Keywords(&["interlace", "progressive"]),
        "update" => Keywords(&["none", "slow", "fast"]),
        "overflow-block" => Keywords(&["none", "scroll", "paged"]),
        "overflow-inline" => Keywords(&["none", "scroll"]),
        "color-gamut" => Keywords(&["srgb", "p3", "rec2020"]),
        "pointer" | "any-pointer" => Keywords(&["none", "coarse", "fine"]),
        "hover" | "any-hover" => Keywords(&["none", "hover"]),
        "scripting" => Keywords(&["none", "initial-only", "enabled"]),
        "prefers-color-scheme" => Keywords(&["light", "dark"]),
        "prefers-reduced-motion" | "prefers-reduced-transparency" | "prefers-reduced-data" => {
            Keywords(&["no-preference", "reduce"])
        }
        "prefers-contrast" => Keywords(&["no-preference", "less", "more", "custom"]),
        "forced-colors" => Keywords(&["none", "active"]),
        "inverted-colors" => Keywords(&["none", "inverted"]),
        "dynamic-range" | "video-dynamic-range" => Keywords(&["standard", "high"]),
        "display-mode" => Keywords(&[
            "fullscreen",
            "standalone",
            "minimal-ui",
            "browser",
            "picture-in-picture",
            "window-controls-overlay",
            "unframed",
            "tabbed",
        ]),
        "display-state" => Keywords(&["fullscreen", "normal", "minimized", "maximized"]),
        "resizable" => Keywords(&["true", "false"]),
        "navigation-controls" => Keywords(&["none", "back-button"]),
        _ => return None,
    })
}

/// Whether a value is valid for a known feature (unknown features are
/// not checked: they evaluate to unknown anyway). `range`: the value is
/// compared with a range operator or a `min-`/`max-` prefix.
fn value_valid(
    name: &str,
    kind: ValueKind,
    negative: bool,
    range: bool,
    value: &FeatureValue,
) -> bool {
    let Some(ty) = feature_type(name) else {
        return true;
    };
    match ty {
        // (Negative lengths are valid; a unitless number only as zero.)
        FeatureType::Length => {
            kind == ValueKind::Length
                || (matches!(kind, ValueKind::Integer | ValueKind::Number)
                    && *value == FeatureValue::Number(0.0))
        }
        FeatureType::Ratio => {
            matches!(
                kind,
                ValueKind::Ratio | ValueKind::Integer | ValueKind::Number
            ) && !negative
        }
        // (Negative integers are valid values that match nothing.)
        FeatureType::Integer => kind == ValueKind::Integer,
        FeatureType::Resolution => kind == ValueKind::Resolution && !negative,
        FeatureType::Number => matches!(kind, ValueKind::Integer | ValueKind::Number) && !negative,
        FeatureType::Boolean => !range && kind == ValueKind::Integer && !negative,
        FeatureType::Keywords(_) => !range && kind == ValueKind::Ident,
    }
}

/// Whether a parsed keyword value is one the feature takes.
fn keyword_valid(name: &str, value: &FeatureValue) -> bool {
    match (feature_type(name), value) {
        (Some(FeatureType::Keywords(words)), FeatureValue::Ident(v)) => words.contains(&&**v),
        (Some(FeatureType::Boolean), FeatureValue::Number(n)) => *n == 0.0 || *n == 1.0,
        _ => true,
    }
}

/// Parses a media feature; `None` when it does not parse, `Some((f,
/// false))` when it parses but its value is not valid for the feature
/// (it is then unknown, like `<general-enclosed>`).
fn parse_feature(input: &mut Input<'_>) -> Option<(MediaFeature, bool)> {
    // `name`, `name: value`, `name op value`, `value op name [op value]`.
    if let Some(name) = input.try_parse(|i| i.ident().map(str::to_ascii_lowercase)) {
        if input.is_exhausted() {
            // (`min-`/`max-` features have no boolean context.)
            let valid = !(name.starts_with("min-") || name.starts_with("max-"));
            return Some((
                MediaFeature {
                    name: name.into(),
                    tests: None,
                },
                valid,
            ));
        }
        if input
            .try_parse(|i| matches!(i.next()?.token()?, Token::Colon).then_some(()))
            .is_some()
        {
            let (value, kind, negative) = parse_value(input)?;
            let (name, op, prefixed) = if let Some(n) = name.strip_prefix("min-") {
                (n.to_owned(), RangeOp::Ge, true)
            } else if let Some(n) = name.strip_prefix("max-") {
                (n.to_owned(), RangeOp::Le, true)
            } else if let Some(n) = name.strip_prefix("-webkit-min-") {
                (n.to_owned(), RangeOp::Ge, true)
            } else if let Some(n) = name.strip_prefix("-webkit-max-") {
                (n.to_owned(), RangeOp::Le, true)
            } else {
                (name, RangeOp::Eq, false)
            };
            let valid = value_valid(&name, kind, negative, prefixed, &value)
                && keyword_valid(&name, &value);
            return Some((
                MediaFeature {
                    name: name.into(),
                    tests: Some(vec![(op, value)]),
                },
                valid,
            ));
        }
        let op = parse_op(input)?;
        let (value, kind, negative) = parse_value(input)?;
        let valid = !(name.starts_with("min-") || name.starts_with("max-"))
            && value_valid(&name, kind, negative, true, &value);
        return Some((
            MediaFeature {
                name: name.into(),
                tests: Some(vec![(op, value)]),
            },
            valid,
        ));
    }
    // value op name [op value]
    let (v1, k1, n1) = parse_value(input)?;
    let op1 = parse_op(input)?;
    let name = input.ident()?.to_ascii_lowercase();
    let mut valid = !(name.starts_with("min-") || name.starts_with("max-"))
        && value_valid(&name, k1, n1, true, &v1);
    let mut tests = vec![(op1.flip(), v1)];
    if let Some(op2) = parse_op(input) {
        // Both operators must point the same way.
        let same_dir = matches!(
            (op1, op2),
            (RangeOp::Lt | RangeOp::Le, RangeOp::Lt | RangeOp::Le)
                | (RangeOp::Gt | RangeOp::Ge, RangeOp::Gt | RangeOp::Ge)
        );
        if !same_dir {
            return None;
        }
        let (v2, k2, n2) = parse_value(input)?;
        valid &= value_valid(&name, k2, n2, true, &v2);
        tests.push((op2, v2));
    }
    Some((
        MediaFeature {
            name: name.into(),
            tests: Some(tests),
        },
        valid,
    ))
}

impl MediaFeature {
    /// Evaluates the feature (unknown is false).
    pub fn evaluate(&self, ctx: &MediaContext) -> bool {
        self.evaluate3(ctx) == Some(true)
    }

    /// Evaluates the feature: `None` when it is unknown (an unknown name,
    /// or a value of the wrong type).
    pub fn evaluate3(&self, ctx: &MediaContext) -> Option<bool> {
        let d = &ctx.device;
        let w = f64::from(d.viewport_width);
        let h = f64::from(d.viewport_height);
        let (sw, sh) = ctx
            .screen
            .map_or((w, h), |(sw, sh)| (f64::from(sw), f64::from(sh)));
        let num = |v: f64| Some(FeatureValue::Number(v));
        let ident = |s: &str| Some(FeatureValue::Ident(s.into()));
        let ratio = |w: f64, h: f64| num(if h > 0.0 { w / h } else { 0.0 });
        // The feature's current value; `None` = unknown feature.
        let current: Option<FeatureValue> = match &*self.name {
            "width" => num(w),
            "height" => num(h),
            "aspect-ratio" => ratio(w, h),
            // (Deprecated, still evaluated by browsers.)
            "device-width" => num(sw),
            "device-height" => num(sh),
            "device-aspect-ratio" => ratio(sw, sh),
            "orientation" => ident(if h >= w { "portrait" } else { "landscape" }),
            "resolution" | "device-pixel-ratio" => num(f64::from(d.device_pixel_ratio)),
            "prefers-color-scheme" => ident(match d.color_scheme {
                ColorScheme::Light => "light",
                ColorScheme::Dark => "dark",
            }),
            "color" => num(8.0),
            "color-index" | "monochrome" | "grid" => num(0.0),
            "hover" | "any-hover" => ident("hover"),
            "pointer" | "any-pointer" => ident("fine"),
            "scripting" => ident(if ctx.scripting { "enabled" } else { "none" }),
            "prefers-reduced-motion" => ident(if prefers_reduced_motion() {
                "reduce"
            } else {
                "no-preference"
            }),
            "prefers-reduced-transparency" | "prefers-reduced-data" | "prefers-contrast" => {
                ident("no-preference")
            }
            "forced-colors" | "inverted-colors" => ident("none"),
            "display-mode" => ident("browser"),
            // (Media Queries 5, tentative: a normal, resizable browser
            // window with a back button.)
            "display-state" => ident("normal"),
            "resizable" => ident("true"),
            "navigation-controls" => ident("back-button"),
            "update" => ident("fast"),
            // (Not a scanning display: `(scan)` and its values are false.)
            "scan" => ident("none"),
            "overflow-block" | "overflow-inline" => ident("scroll"),
            "color-gamut" => ident("srgb"),
            "dynamic-range" | "video-dynamic-range" => ident("standard"),
            "transform-3d" => num(1.0),
            _ => None,
        };
        let current = current?;
        match &self.tests {
            None => Some(match &current {
                FeatureValue::Number(n) => *n != 0.0,
                FeatureValue::Ident(s) => !matches!(&**s, "none" | "no-preference"),
            }),
            Some(tests) => {
                let mut all = true;
                for (op, v) in tests {
                    all &= match (&current, v) {
                        (FeatureValue::Number(a), FeatureValue::Number(b)) => op.test(*a, *b),
                        (FeatureValue::Ident(a), FeatureValue::Ident(b)) if *op == RangeOp::Eq => {
                            a == b
                        }
                        // A value of the wrong type, or a range test of a
                        // discrete feature.
                        _ => return None,
                    };
                }
                Some(all)
            }
        }
    }
}
