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
}

impl MediaContext {
    /// The context of `device` on this thread's screen (see
    /// [`set_screen_size`]).
    pub fn new(device: Device, scripting: bool) -> MediaContext {
        MediaContext {
            device,
            scripting,
            screen: screen_size(),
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
            MediaType::Screen => !print_media(),
            MediaType::Print => print_media(),
            MediaType::Other => false,
        };
        let cond_ok = self.condition.as_ref().is_none_or(|c| c.evaluate(ctx));
        (type_ok && cond_ok) != self.negated
    }
}

impl MediaCondition {
    /// Evaluates the condition.
    pub fn evaluate(&self, ctx: &MediaContext) -> bool {
        match self {
            MediaCondition::Feature(f) => f.evaluate(ctx),
            MediaCondition::Not(c) => !c.evaluate(ctx),
            MediaCondition::And(cs) => cs.iter().all(|c| c.evaluate(ctx)),
            MediaCondition::Or(cs) => cs.iter().any(|c| c.evaluate(ctx)),
            MediaCondition::Unknown => false,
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
    if input.peek().is_some_and(|v| v.is_ident("not"))
        && let Some(ComponentValue::Block(_)) = Input::new(input.rest()).try_parse(|i| {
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
                Some(f) if inner.is_exhausted() => MediaCondition::Feature(f),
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

fn parse_value(input: &mut Input<'_>) -> Option<FeatureValue> {
    input.try_parse(|i| {
        let v = i.next()?;
        Some(match v.token()? {
            Token::Number(n) => {
                // `<ratio>`: number [/ number]
                let mut num = n.value;
                if let Some(d) = i.try_parse(|i| {
                    if !i.delim('/') {
                        return None;
                    }
                    i.number_token().map(|n| n.value)
                }) {
                    num = if d == 0.0 { f64::INFINITY } else { num / d };
                }
                FeatureValue::Number(num)
            }
            Token::Dimension(n, unit) => {
                let lower = unit.to_ascii_lowercase();
                let v = match lower.as_str() {
                    "dpi" => n.value / 96.0,
                    "dpcm" => n.value * 2.54 / 96.0,
                    "dppx" | "x" => n.value,
                    _ => {
                        let unit = LengthUnit::from_name(unit)?;
                        f64::from(
                            crate::values::Length {
                                value: n.f32(),
                                unit,
                            }
                            .to_px(&Context::default()),
                        )
                    }
                };
                FeatureValue::Number(v)
            }
            Token::Ident(s) => FeatureValue::Ident(s.to_ascii_lowercase().into()),
            _ => return None,
        })
    })
}

fn parse_feature(input: &mut Input<'_>) -> Option<MediaFeature> {
    // `name`, `name: value`, `name op value`, `value op name [op value]`.
    if let Some(name) = input.try_parse(|i| i.ident().map(str::to_ascii_lowercase)) {
        if input.is_exhausted() {
            return Some(MediaFeature {
                name: name.into(),
                tests: None,
            });
        }
        if input
            .try_parse(|i| matches!(i.next()?.token()?, Token::Colon).then_some(()))
            .is_some()
        {
            let value = parse_value(input)?;
            let (name, op) = if let Some(n) = name.strip_prefix("min-") {
                (n.to_owned(), RangeOp::Ge)
            } else if let Some(n) = name.strip_prefix("max-") {
                (n.to_owned(), RangeOp::Le)
            } else if let Some(n) = name.strip_prefix("-webkit-min-") {
                (n.to_owned(), RangeOp::Ge)
            } else if let Some(n) = name.strip_prefix("-webkit-max-") {
                (n.to_owned(), RangeOp::Le)
            } else {
                (name, RangeOp::Eq)
            };
            return Some(MediaFeature {
                name: name.into(),
                tests: Some(vec![(op, value)]),
            });
        }
        let op = parse_op(input)?;
        let value = parse_value(input)?;
        return Some(MediaFeature {
            name: name.into(),
            tests: Some(vec![(op, value)]),
        });
    }
    // value op name [op value]
    let v1 = parse_value(input)?;
    let op1 = parse_op(input)?;
    let name = input.ident()?.to_ascii_lowercase();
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
        tests.push((op2, parse_value(input)?));
    }
    Some(MediaFeature {
        name: name.into(),
        tests: Some(tests),
    })
}

impl MediaFeature {
    /// Evaluates the feature.
    pub fn evaluate(&self, ctx: &MediaContext) -> bool {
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
            "update" => ident("fast"),
            "overflow-block" | "overflow-inline" => ident("scroll"),
            "color-gamut" => ident("srgb"),
            "dynamic-range" | "video-dynamic-range" => ident("standard"),
            "transform-3d" => num(1.0),
            _ => None,
        };
        let Some(current) = current else {
            return false;
        };
        match &self.tests {
            None => match &current {
                FeatureValue::Number(n) => *n != 0.0,
                FeatureValue::Ident(s) => !matches!(&**s, "none" | "no-preference"),
            },
            Some(tests) => tests.iter().all(|(op, v)| match (&current, v) {
                (FeatureValue::Number(a), FeatureValue::Number(b)) => op.test(*a, *b),
                (FeatureValue::Ident(a), FeatureValue::Ident(b)) => *op == RangeOp::Eq && a == b,
                _ => false,
            }),
        }
    }
}
