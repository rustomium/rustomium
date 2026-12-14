//! CSS Anchor Positioning 1: `anchor()` / `anchor-size()`, `anchor-name`,
//! `anchor-scope`, `position-anchor`, `position-area`, the
//! `position-try-*` properties and `position-visibility`.
//!
//! <https://drafts.csswg.org/css-anchor-position-1/>
//!
//! Anchor functions are lengths only layout can resolve: a declaration
//! using them computes to the property's initial value plus an
//! [`AnchorCalc`] kept in [`AnchorValues::exprs`], which layout evaluates
//! for absolutely positioned boxes once their anchors are laid out (and
//! which falls back to the initial value when the function is invalid
//! there, as a declaration invalid at computed-value time does).

use std::sync::Arc;

use rustomium_css_parser::{ComponentValue, Function, Token};

use crate::computed::{ComputedValues, LengthPercentage};
use crate::input::{Input, split_commas};
use crate::properties::{LonghandId, SpecifiedValue};
use crate::values::{AnchorMode, CalcNode, Context, SpecifiedLP, css_number};

// ------------------------------------------------------------ functions

/// `<anchor-side>` of `anchor()`.
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(missing_docs)]
pub enum AnchorSide {
    Inside,
    Outside,
    Top,
    Left,
    Right,
    Bottom,
    Start,
    End,
    SelfStart,
    SelfEnd,
    Center,
    /// A percentage (`50%` is 50.0), written as a math function when `calc`.
    Percent {
        value: f32,
        calc: bool,
    },
}

impl AnchorSide {
    fn to_css(self) -> String {
        match self {
            AnchorSide::Inside => "inside".into(),
            AnchorSide::Outside => "outside".into(),
            AnchorSide::Top => "top".into(),
            AnchorSide::Left => "left".into(),
            AnchorSide::Right => "right".into(),
            AnchorSide::Bottom => "bottom".into(),
            AnchorSide::Start => "start".into(),
            AnchorSide::End => "end".into(),
            AnchorSide::SelfStart => "self-start".into(),
            AnchorSide::SelfEnd => "self-end".into(),
            AnchorSide::Center => "center".into(),
            AnchorSide::Percent { value, calc: false } => format!("{}%", css_number(value)),
            AnchorSide::Percent { value, calc: true } => format!("calc({}%)", css_number(value)),
        }
    }
}

/// `<anchor-size>` of `anchor-size()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum AnchorSizeKind {
    /// Omitted: the size of the axis of the property.
    Implicit,
    Width,
    Height,
    Block,
    Inline,
    SelfBlock,
    SelfInline,
}

impl AnchorSizeKind {
    fn name(self) -> &'static str {
        match self {
            AnchorSizeKind::Implicit => "",
            AnchorSizeKind::Width => "width",
            AnchorSizeKind::Height => "height",
            AnchorSizeKind::Block => "block",
            AnchorSizeKind::Inline => "inline",
            AnchorSizeKind::SelfBlock => "self-block",
            AnchorSizeKind::SelfInline => "self-inline",
        }
    }
}

/// What an anchor function measures.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AnchorQuery {
    /// `anchor()`: a position.
    Side(AnchorSide),
    /// `anchor-size()`: a size.
    Size(AnchorSizeKind),
}

/// A specified `anchor()` or `anchor-size()`.
#[derive(Debug, Clone, PartialEq)]
pub struct AnchorFunction {
    /// `<anchor-name>` (`None`: the default anchor).
    pub name: Option<Arc<str>>,
    /// Side or size.
    pub query: AnchorQuery,
    /// The fallback `<length-percentage>`.
    pub fallback: Option<SpecifiedLP>,
}

impl AnchorFunction {
    /// Serialization (CSSOM).
    pub fn to_css(&self) -> String {
        let mut out = String::new();
        let fallback = self.fallback.as_ref().map(SpecifiedLP::to_css);
        match self.query {
            AnchorQuery::Side(side) => {
                out.push_str("anchor(");
                if let Some(n) = &self.name {
                    out.push_str(n);
                    out.push(' ');
                }
                out.push_str(&side.to_css());
                if let Some(f) = fallback {
                    out.push_str(", ");
                    out.push_str(&f);
                }
            }
            AnchorQuery::Size(size) => {
                out.push_str("anchor-size(");
                let mut parts: Vec<&str> = Vec::new();
                if let Some(n) = &self.name {
                    parts.push(n);
                }
                if size != AnchorSizeKind::Implicit {
                    parts.push(size.name());
                }
                out.push_str(&parts.join(" "));
                if let Some(f) = fallback {
                    if !parts.is_empty() {
                        out.push_str(", ");
                    }
                    out.push_str(&f);
                }
            }
        }
        out.push(')');
        out
    }
}

fn dashed_ident(v: &ComponentValue) -> Option<Arc<str>> {
    let id = v.ident()?;
    (id.starts_with("--") && id.len() > 2).then(|| Arc::from(id))
}

fn parse_side(v: &ComponentValue) -> Option<AnchorSide> {
    Some(match v {
        ComponentValue::Token(Token::Ident(s), _) => match s.to_ascii_lowercase().as_str() {
            "inside" => AnchorSide::Inside,
            "outside" => AnchorSide::Outside,
            "top" => AnchorSide::Top,
            "left" => AnchorSide::Left,
            "right" => AnchorSide::Right,
            "bottom" => AnchorSide::Bottom,
            "start" => AnchorSide::Start,
            "end" => AnchorSide::End,
            "self-start" => AnchorSide::SelfStart,
            "self-end" => AnchorSide::SelfEnd,
            "center" => AnchorSide::Center,
            _ => return None,
        },
        ComponentValue::Token(Token::Percentage(n), _) => AnchorSide::Percent {
            value: n.f32(),
            calc: false,
        },
        ComponentValue::Function(_) => {
            let value = crate::values::parse_percentage(&mut Input::new(std::slice::from_ref(v)))?;
            AnchorSide::Percent { value, calc: true }
        }
        _ => return None,
    })
}

fn parse_size_kind(v: &ComponentValue) -> Option<AnchorSizeKind> {
    Some(match v.ident()?.to_ascii_lowercase().as_str() {
        "width" => AnchorSizeKind::Width,
        "height" => AnchorSizeKind::Height,
        "block" => AnchorSizeKind::Block,
        "inline" => AnchorSizeKind::Inline,
        "self-block" => AnchorSizeKind::SelfBlock,
        "self-inline" => AnchorSizeKind::SelfInline,
        _ => return None,
    })
}

/// `<anchor-name> || <X>` where `item` parses an `X`: the name and the
/// item (both optional unless `need_item`).
fn name_and<T>(
    values: &[ComponentValue],
    item: impl Fn(&ComponentValue) -> Option<T>,
) -> Option<(Option<Arc<str>>, Option<T>)> {
    let mut input = Input::new(values);
    let (mut name, mut it) = (None, None);
    while let Some(v) = input.next() {
        if name.is_none()
            && let Some(n) = dashed_ident(v)
        {
            name = Some(n);
        } else if it.is_none()
            && let Some(x) = item(v)
        {
            it = Some(x);
        } else {
            return None;
        }
    }
    Some((name, it))
}

/// A `<length-percentage>` (anchor functions as `mode` allows) taking all of
/// `values`.
fn parse_fallback(values: &[ComponentValue], mode: AnchorMode, depth: u32) -> Option<SpecifiedLP> {
    let mut input = Input::new(values);
    let v = match input.next()? {
        ComponentValue::Function(f) if mode.allows(&f.name) => SpecifiedLP::Calc(Box::new(
            CalcNode::Anchor(Box::new(parse_anchor_function(f, mode, depth + 1)?)),
        )),
        ComponentValue::Function(f) if crate::values::is_math_function(&f.name) => {
            let c = crate::values::parse_math(f, depth + 1, mode)?;
            if !matches!(
                c.kind()?,
                crate::values::CalcKind::Length
                    | crate::values::CalcKind::Percentage
                    | crate::values::CalcKind::LengthPercentage
            ) {
                return None;
            }
            SpecifiedLP::Calc(Box::new(c))
        }
        _ => crate::values::parse_length_percentage(&mut Input::new(values))?,
    };
    if let SpecifiedLP::Calc(_) = v
        && !input.is_exhausted()
    {
        return None;
    }
    // (A plain length or percentage was parsed from the start: check the
    // whole input.)
    let mut check = Input::new(values);
    check.next()?;
    check.is_exhausted().then_some(v)
}

/// Parses `anchor()` or `anchor-size()` (the caller checked the name is one
/// `mode` allows).
pub(crate) fn parse_anchor_function(
    f: &Function,
    mode: AnchorMode,
    depth: u32,
) -> Option<AnchorFunction> {
    if depth > 32 {
        return None;
    }
    let size = f.name.eq_ignore_ascii_case("anchor-size");
    let parts = split_commas(&f.arguments);
    let fallback = |p: &[ComponentValue]| parse_fallback(p, mode, depth);
    if size {
        let empty = |p: &[ComponentValue]| p.iter().all(ComponentValue::is_whitespace);
        let (head, fb) = match parts.as_slice() {
            [one] => match name_and(one, parse_size_kind) {
                Some(h) => (h, None),
                None => ((None, None), Some(fallback(one)?)),
            },
            [one, two] if !empty(one) => (name_and(one, parse_size_kind)?, Some(fallback(two)?)),
            _ => return None,
        };
        return Some(AnchorFunction {
            name: head.0,
            query: AnchorQuery::Size(head.1.unwrap_or(AnchorSizeKind::Implicit)),
            fallback: fb,
        });
    }
    let (head, fb) = match parts.as_slice() {
        [one] => (name_and(one, parse_side)?, None),
        [one, two] => (name_and(one, parse_side)?, Some(fallback(two)?)),
        _ => return None,
    };
    Some(AnchorFunction {
        name: head.0,
        query: AnchorQuery::Side(head.1?),
        fallback: fb,
    })
}

// ------------------------------------------------------- serialization

enum TermKey {
    Unit(&'static str),
    Other(String),
}

/// Collects the terms of `n` × `k` (CSS Values 4 §10.10 simplification,
/// with anchor functions as opaque terms).
fn terms(n: &CalcNode, k: f64, out: &mut Vec<(TermKey, f64)>) {
    let mut add = |key: TermKey, v: f64| {
        if let TermKey::Unit(u) = key
            && let Some(t) = out
                .iter_mut()
                .find(|t| matches!(t.0, TermKey::Unit(x) if x == u))
        {
            t.1 += v;
            return;
        }
        out.push((key, v));
    };
    match n {
        CalcNode::Number(v) => add(TermKey::Unit(""), k * f64::from(*v)),
        CalcNode::Percentage(v) => add(TermKey::Unit("%"), k * f64::from(*v)),
        CalcNode::Length(l) => add(TermKey::Unit(l.unit.name()), k * f64::from(l.value)),
        CalcNode::Angle(v) => add(TermKey::Unit("deg"), k * f64::from(*v)),
        CalcNode::Anchor(a) => add(TermKey::Other(a.to_css()), k),
        CalcNode::Sum(items) => {
            for i in items {
                terms(i, k, out);
            }
        }
        CalcNode::Product(items) => {
            let mut factor = k;
            let mut rest = Vec::new();
            for i in items {
                match i {
                    CalcNode::Number(v) => factor *= f64::from(*v),
                    CalcNode::Invert(inv) if matches!(**inv, CalcNode::Number(_)) => {
                        if let CalcNode::Number(v) = **inv {
                            factor /= f64::from(v);
                        }
                    }
                    other => rest.push(other),
                }
            }
            match rest.as_slice() {
                [] => add(TermKey::Unit(""), factor),
                [CalcNode::Sum(items)] if items.iter().any(CalcNode::has_anchor) => add(
                    TermKey::Other(format!("({})", inner(&CalcNode::Sum(items.clone())))),
                    factor,
                ),
                [one] => terms(one, factor, out),
                _ => add(TermKey::Other(tree(n)), k),
            }
        }
        CalcNode::Invert(_) => add(TermKey::Other(tree(n)), k),
        CalcNode::Min(_) | CalcNode::Max(_) | CalcNode::Clamp(_) => add(TermKey::Other(tree(n)), k),
    }
}

fn tree(n: &CalcNode) -> String {
    let list = |name: &str, items: &[CalcNode]| {
        format!(
            "{name}({})",
            items.iter().map(inner).collect::<Vec<_>>().join(", ")
        )
    };
    match n {
        CalcNode::Min(items) => list("min", items),
        CalcNode::Max(items) => list("max", items),
        CalcNode::Clamp(items) => list("clamp", &items[..]),
        CalcNode::Invert(i) => format!("1 / {}", inner(i)),
        CalcNode::Product(items) => items.iter().map(inner).collect::<Vec<_>>().join(" * "),
        _ => inner(n),
    }
}

fn ordered(n: &CalcNode) -> Vec<(TermKey, f64)> {
    let mut t = Vec::new();
    terms(n, 1.0, &mut t);
    let rank = |k: &TermKey| match k {
        TermKey::Unit("") => (0, ""),
        TermKey::Unit("%") => (1, ""),
        TermKey::Unit(u) => (2, *u),
        TermKey::Other(_) => (3, ""),
    };
    // (Stable: opaque terms keep their order.)
    t.sort_by(|a, b| rank(&a.0).cmp(&rank(&b.0)));
    t
}

fn term_css(key: &TermKey, v: f64) -> String {
    match key {
        TermKey::Unit(u) => format!("{}{u}", css_number(v as f32)),
        TermKey::Other(s) if v == 1.0 => s.clone(),
        TermKey::Other(s) => format!("{} * {s}", css_number(v as f32)),
    }
}

/// The expression without a `calc()` around it.
fn inner(n: &CalcNode) -> String {
    let t = ordered(n);
    let mut out = String::new();
    for (i, (key, v)) in t.iter().enumerate() {
        if i == 0 {
            out.push_str(&term_css(key, *v));
        } else if *v < 0.0 {
            out.push_str(" - ");
            out.push_str(&term_css(key, -*v));
        } else {
            out.push_str(" + ");
            out.push_str(&term_css(key, *v));
        }
    }
    if out.is_empty() { "0".into() } else { out }
}

/// Serializes a math expression containing anchor functions.
pub(crate) fn calc_to_css(n: &CalcNode) -> String {
    let t = ordered(n);
    if let [(TermKey::Other(s), v)] = t.as_slice()
        && *v == 1.0
        && !s.starts_with('(')
    {
        return s.clone();
    }
    format!("calc({})", inner(n))
}

// ------------------------------------------------------------ computed

/// A computed expression with anchor functions: lengths are absolute, the
/// functions are left for layout.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum AnchorCalc {
    /// `px + fraction × basis`.
    Leaf(LengthPercentage),
    Number(f32),
    Sum(Vec<AnchorCalc>),
    Product(Vec<AnchorCalc>),
    Invert(Box<AnchorCalc>),
    Min(Vec<AnchorCalc>),
    Max(Vec<AnchorCalc>),
    Clamp(Box<[AnchorCalc; 3]>),
    Anchor(Box<ComputedAnchor>),
}

/// A computed anchor function.
#[derive(Debug, Clone, PartialEq)]
pub struct ComputedAnchor {
    /// The anchor name (`None`: the default anchor).
    pub name: Option<Arc<str>>,
    /// Side or size.
    pub query: AnchorQuery,
    /// The fallback.
    pub fallback: Option<AnchorCalc>,
}

impl AnchorCalc {
    /// Computes `n` against `ctx`.
    pub fn compute(n: &CalcNode, ctx: &Context) -> AnchorCalc {
        let all = |v: &[CalcNode]| v.iter().map(|x| AnchorCalc::compute(x, ctx)).collect();
        match n {
            CalcNode::Number(v) | CalcNode::Angle(v) => AnchorCalc::Number(*v),
            CalcNode::Percentage(p) => AnchorCalc::Leaf(LengthPercentage::percent(*p)),
            CalcNode::Length(l) => AnchorCalc::Leaf(LengthPercentage::px(l.to_px(ctx))),
            CalcNode::Sum(v) => AnchorCalc::Sum(all(v)),
            CalcNode::Product(v) => AnchorCalc::Product(all(v)),
            CalcNode::Invert(v) => AnchorCalc::Invert(Box::new(AnchorCalc::compute(v, ctx))),
            CalcNode::Min(v) => AnchorCalc::Min(all(v)),
            CalcNode::Max(v) => AnchorCalc::Max(all(v)),
            CalcNode::Clamp(v) => AnchorCalc::Clamp(Box::new([
                AnchorCalc::compute(&v[0], ctx),
                AnchorCalc::compute(&v[1], ctx),
                AnchorCalc::compute(&v[2], ctx),
            ])),
            CalcNode::Anchor(a) => AnchorCalc::Anchor(Box::new(ComputedAnchor {
                name: a.name.clone(),
                query: a.query,
                fallback: a.fallback.as_ref().map(|f| AnchorCalc::compute_lp(f, ctx)),
            })),
        }
    }

    /// Computes a `<length-percentage>`.
    pub fn compute_lp(v: &SpecifiedLP, ctx: &Context) -> AnchorCalc {
        match v {
            SpecifiedLP::Calc(c) if c.has_anchor() => AnchorCalc::compute(c, ctx),
            other => AnchorCalc::Leaf(other.compute(ctx)),
        }
    }

    /// Evaluates against a percentage `basis`; `resolve` gives the value
    /// of an anchor function (`None`: invalid, its fallback is used). `None`
    /// when an invalid function has no fallback.
    pub fn eval(
        &self,
        basis: f32,
        resolve: &mut dyn FnMut(&ComputedAnchor) -> Option<f32>,
    ) -> Option<f32> {
        Some(match self {
            AnchorCalc::Leaf(l) => l.resolve(basis),
            AnchorCalc::Number(n) => *n,
            AnchorCalc::Sum(v) => {
                let mut s = 0.0;
                for x in v {
                    s += x.eval(basis, resolve)?;
                }
                s
            }
            AnchorCalc::Product(v) => {
                let mut s = 1.0;
                for x in v {
                    s *= x.eval(basis, resolve)?;
                }
                s
            }
            AnchorCalc::Invert(v) => {
                let x = v.eval(basis, resolve)?;
                if x == 0.0 { 0.0 } else { 1.0 / x }
            }
            AnchorCalc::Min(v) | AnchorCalc::Max(v) => {
                let mut best: Option<f32> = None;
                for x in v {
                    let x = x.eval(basis, resolve)?;
                    best = Some(match best {
                        None => x,
                        Some(b) if matches!(self, AnchorCalc::Min(_)) => b.min(x),
                        Some(b) => b.max(x),
                    });
                }
                best.unwrap_or(0.0)
            }
            AnchorCalc::Clamp(v) => {
                let lo = v[0].eval(basis, resolve)?;
                let x = v[1].eval(basis, resolve)?;
                let hi = v[2].eval(basis, resolve)?;
                x.min(hi).max(lo)
            }
            AnchorCalc::Anchor(a) => match resolve(a) {
                Some(v) => v,
                None => a.fallback.as_ref()?.eval(basis, resolve)?,
            },
        })
    }

    /// Whether the expression uses `anchor()` (a position) or, with
    /// `sizes`, `anchor-size()`.
    pub fn uses(&self, sizes: bool) -> bool {
        match self {
            AnchorCalc::Leaf(_) | AnchorCalc::Number(_) => false,
            AnchorCalc::Sum(v)
            | AnchorCalc::Product(v)
            | AnchorCalc::Min(v)
            | AnchorCalc::Max(v) => v.iter().any(|x| x.uses(sizes)),
            AnchorCalc::Invert(v) => v.uses(sizes),
            AnchorCalc::Clamp(v) => v.iter().any(|x| x.uses(sizes)),
            AnchorCalc::Anchor(a) => {
                matches!(a.query, AnchorQuery::Side(_))
                    || sizes
                    || a.fallback.as_ref().is_some_and(|f| f.uses(sizes))
            }
        }
    }
}

/// The properties whose values may hold anchor functions: the index of
/// each in [`AnchorValues::exprs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum AnchorProp {
    Top = 0,
    Right,
    Bottom,
    Left,
    Width,
    Height,
    MinWidth,
    MinHeight,
    MaxWidth,
    MaxHeight,
    MarginTop,
    MarginRight,
    MarginBottom,
    MarginLeft,
}

/// Number of [`AnchorProp`]s.
pub const ANCHOR_PROPS: usize = 14;

impl AnchorProp {
    /// The physical longhand's slot.
    pub fn of(id: LonghandId) -> Option<AnchorProp> {
        use LonghandId as L;
        Some(match id {
            L::Top => AnchorProp::Top,
            L::Right => AnchorProp::Right,
            L::Bottom => AnchorProp::Bottom,
            L::Left => AnchorProp::Left,
            L::Width => AnchorProp::Width,
            L::Height => AnchorProp::Height,
            L::MinWidth => AnchorProp::MinWidth,
            L::MinHeight => AnchorProp::MinHeight,
            L::MaxWidth => AnchorProp::MaxWidth,
            L::MaxHeight => AnchorProp::MaxHeight,
            L::MarginTop => AnchorProp::MarginTop,
            L::MarginRight => AnchorProp::MarginRight,
            L::MarginBottom => AnchorProp::MarginBottom,
            L::MarginLeft => AnchorProp::MarginLeft,
            _ => return None,
        })
    }
}

// ----------------------------------------------------------- properties

/// `anchor-scope`.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum AnchorScope {
    /// `none`.
    #[default]
    None,
    /// `all`.
    All,
    /// A list of names.
    Names(Arc<[Arc<str>]>),
}

/// `position-anchor`.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum PositionAnchor {
    /// `normal`: `auto` with a `position-area`, else `none`.
    #[default]
    Normal,
    /// `none`.
    None,
    /// `auto`: the implicit anchor element.
    Auto,
    /// `match-parent`: the parent's default anchor.
    MatchParent,
    /// A name.
    Name(Arc<str>),
}

/// The axis a `position-area` keyword refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AreaAxis {
    /// `left`, `x-start`, `self-x-start`, …
    X,
    /// `top`, `y-start`, …
    Y,
    /// `block-start`, …
    Block,
    /// `inline-start`, …
    Inline,
    /// `self-block-start`, …
    SelfBlock,
    /// `self-inline-start`, …
    SelfInline,
    /// `start`, `end`, `span-start`, `span-end` (block axis first).
    Either,
    /// `self-start`, …
    SelfEither,
    /// `center`, `span-all`.
    Neutral,
}

/// Which tiles of an axis a `position-area` keyword covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AreaSpan {
    /// The start tile.
    Start,
    /// The end tile.
    End,
    /// The start and center tiles.
    SpanStart,
    /// The center and end tiles.
    SpanEnd,
    /// The center tile.
    Center,
    /// All three.
    SpanAll,
}

/// What the start of an X/Y keyword's axis is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AreaRef {
    /// Physical (`left`/`top` are the start).
    Physical,
    /// The containing block's writing mode (`x-start`).
    Cb,
    /// The box's own writing mode (`self-x-start`).
    Own,
}

/// A `position-area` keyword: its index in [`AREA_KEYWORDS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AreaKeyword(u8);

/// The `position-area` keywords.
pub const AREA_KEYWORDS: &[(&str, AreaAxis, AreaSpan, AreaRef)] = {
    use AreaAxis::*;
    use AreaRef::*;
    use AreaSpan::*;
    &[
        ("left", X, Start, Physical),
        ("right", X, End, Physical),
        ("span-left", X, SpanStart, Physical),
        ("span-right", X, SpanEnd, Physical),
        ("x-start", X, Start, Cb),
        ("x-end", X, End, Cb),
        ("span-x-start", X, SpanStart, Cb),
        ("span-x-end", X, SpanEnd, Cb),
        ("self-x-start", X, Start, Own),
        ("self-x-end", X, End, Own),
        ("span-self-x-start", X, SpanStart, Own),
        ("span-self-x-end", X, SpanEnd, Own),
        ("top", Y, Start, Physical),
        ("bottom", Y, End, Physical),
        ("span-top", Y, SpanStart, Physical),
        ("span-bottom", Y, SpanEnd, Physical),
        ("y-start", Y, Start, Cb),
        ("y-end", Y, End, Cb),
        ("span-y-start", Y, SpanStart, Cb),
        ("span-y-end", Y, SpanEnd, Cb),
        ("self-y-start", Y, Start, Own),
        ("self-y-end", Y, End, Own),
        ("span-self-y-start", Y, SpanStart, Own),
        ("span-self-y-end", Y, SpanEnd, Own),
        ("block-start", Block, Start, Cb),
        ("block-end", Block, End, Cb),
        ("span-block-start", Block, SpanStart, Cb),
        ("span-block-end", Block, SpanEnd, Cb),
        ("inline-start", Inline, Start, Cb),
        ("inline-end", Inline, End, Cb),
        ("span-inline-start", Inline, SpanStart, Cb),
        ("span-inline-end", Inline, SpanEnd, Cb),
        ("self-block-start", SelfBlock, Start, Own),
        ("self-block-end", SelfBlock, End, Own),
        ("span-self-block-start", SelfBlock, SpanStart, Own),
        ("span-self-block-end", SelfBlock, SpanEnd, Own),
        ("self-inline-start", SelfInline, Start, Own),
        ("self-inline-end", SelfInline, End, Own),
        ("span-self-inline-start", SelfInline, SpanStart, Own),
        ("span-self-inline-end", SelfInline, SpanEnd, Own),
        ("start", Either, Start, Cb),
        ("end", Either, End, Cb),
        ("span-start", Either, SpanStart, Cb),
        ("span-end", Either, SpanEnd, Cb),
        ("self-start", SelfEither, Start, Own),
        ("self-end", SelfEither, End, Own),
        ("span-self-start", SelfEither, SpanStart, Own),
        ("span-self-end", SelfEither, SpanEnd, Own),
        ("center", Neutral, Center, Cb),
        ("span-all", Neutral, SpanAll, Cb),
    ]
};

impl AreaKeyword {
    fn parse(s: &str) -> Option<AreaKeyword> {
        let l = s.to_ascii_lowercase();
        AREA_KEYWORDS
            .iter()
            .position(|k| k.0 == l)
            .map(|i| AreaKeyword(i as u8))
    }

    /// The keyword.
    pub fn name(self) -> &'static str {
        AREA_KEYWORDS[self.0 as usize].0
    }

    /// Its axis.
    pub fn axis(self) -> AreaAxis {
        AREA_KEYWORDS[self.0 as usize].1
    }

    /// The tiles it covers.
    pub fn span(self) -> AreaSpan {
        AREA_KEYWORDS[self.0 as usize].2
    }

    /// What its axis's start is.
    pub fn reference(self) -> AreaRef {
        AREA_KEYWORDS[self.0 as usize].3
    }

    fn is_span_all(self) -> bool {
        self.span() == AreaSpan::SpanAll
    }

    /// Whether it sorts second (vertical or inline axis).
    fn second(self) -> bool {
        matches!(
            self.axis(),
            AreaAxis::Y | AreaAxis::Inline | AreaAxis::SelfInline
        )
    }

    /// Whether it names a definite axis.
    fn definite(self) -> bool {
        !matches!(
            self.axis(),
            AreaAxis::Either | AreaAxis::SelfEither | AreaAxis::Neutral
        )
    }

    /// The short logical form (`block-start` → `start`).
    fn short(self) -> &'static str {
        let n = self.name();
        match self.axis() {
            AreaAxis::Block | AreaAxis::Inline | AreaAxis::SelfBlock | AreaAxis::SelfInline => {
                match n {
                    "block-start" | "inline-start" => "start",
                    "block-end" | "inline-end" => "end",
                    "span-block-start" | "span-inline-start" => "span-start",
                    "span-block-end" | "span-inline-end" => "span-end",
                    "self-block-start" | "self-inline-start" => "self-start",
                    "self-block-end" | "self-inline-end" => "self-end",
                    "span-self-block-start" | "span-self-inline-start" => "span-self-start",
                    _ => "span-self-end",
                }
            }
            _ => n,
        }
    }

    /// The long logical form of an `Either` keyword in the block
    /// (`block`) or inline axis.
    fn long(self, block: bool) -> String {
        let n = self.name();
        let axis = if block { "block" } else { "inline" };
        match self.axis() {
            AreaAxis::Either => match n.strip_prefix("span-") {
                Some(rest) => format!("span-{axis}-{rest}"),
                None => format!("{axis}-{n}"),
            },
            AreaAxis::SelfEither => match n.strip_prefix("span-self-") {
                Some(rest) => format!("span-self-{axis}-{rest}"),
                None => format!("self-{axis}-{}", &n[5..]),
            },
            _ => n.to_owned(),
        }
    }
}

/// `position-area` (`None` = `none`): the keywords as written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PositionArea(pub Option<(AreaKeyword, Option<AreaKeyword>)>);

impl PositionArea {
    /// `none`.
    pub const NONE: PositionArea = PositionArea(None);

    /// Whether this is `none`.
    pub fn is_none(&self) -> bool {
        self.0.is_none()
    }

    /// The pair in canonical order: the horizontal / block axis first
    /// (ambiguous and neutral pairs as written). A single keyword is
    /// returned alone.
    pub fn ordered(&self) -> Option<(AreaKeyword, Option<AreaKeyword>)> {
        let (a, b) = self.0?;
        let Some(b) = b else {
            return Some((a, None));
        };
        if a == b {
            return Some((a, None));
        }
        if a.second() || (b.definite() && !b.second() && !a.definite()) {
            Some((b, Some(a)))
        } else {
            Some((a, Some(b)))
        }
    }

    /// The specified value's serialization.
    pub fn to_css(&self) -> String {
        let Some((a, b)) = self.ordered() else {
            return "none".into();
        };
        match b {
            None => a.name().into(),
            Some(b) if b.is_span_all() && a.definite() => a.name().into(),
            Some(b) if a.is_span_all() && b.definite() => b.name().into(),
            Some(b) => format!("{} {}", a.name(), b.name()),
        }
    }

    /// The computed value's serialization.
    pub fn computed_css(&self) -> String {
        let Some((a, b)) = self.ordered() else {
            return "none".into();
        };
        let Some(b) = b else {
            return a.name().into();
        };
        let logical = |k: AreaKeyword| {
            matches!(
                k.axis(),
                AreaAxis::Block | AreaAxis::Inline | AreaAxis::SelfBlock | AreaAxis::SelfInline
            )
        };
        let either = |k: AreaKeyword| matches!(k.axis(), AreaAxis::Either | AreaAxis::SelfEither);
        if a.is_span_all() && b.definite() {
            return b.name().into();
        }
        if b.is_span_all() && a.definite() {
            return a.name().into();
        }
        if either(a) && b.is_span_all() {
            return a.long(true);
        }
        if either(b) && a.is_span_all() {
            return b.long(false);
        }
        if logical(a) || logical(b) {
            let (x, y) = (a.short(), b.short());
            return if x == y { x.into() } else { format!("{x} {y}") };
        }
        format!("{} {}", a.name(), b.name())
    }
}

/// Parses `position-area` (`none` or one or two keywords).
pub fn parse_position_area(input: &mut Input<'_>) -> Option<PositionArea> {
    if input.expect_ident("none") {
        return Some(PositionArea::NONE);
    }
    let a = input.try_parse(|i| AreaKeyword::parse(i.ident()?))?;
    let b = input.try_parse(|i| AreaKeyword::parse(i.ident()?));
    if let Some(b) = b {
        use AreaAxis::*;
        let ok = matches!(
            (a.axis(), b.axis()),
            (Neutral, _)
                | (_, Neutral)
                | (X, Y)
                | (Y, X)
                | (Block, Inline)
                | (Inline, Block)
                | (SelfBlock, SelfInline)
                | (SelfInline, SelfBlock)
                | (Either, Either)
                | (SelfEither, SelfEither)
        );
        if !ok {
            return None;
        }
    }
    Some(PositionArea(Some((a, b))))
}

/// A `<try-tactic>` set of `position-try-fallbacks`, in written order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TryTactics(pub [Option<TryTactic>; 5]);

/// One `<try-tactic>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum TryTactic {
    FlipBlock,
    FlipInline,
    FlipStart,
    FlipX,
    FlipY,
}

impl TryTactic {
    fn name(self) -> &'static str {
        match self {
            TryTactic::FlipBlock => "flip-block",
            TryTactic::FlipInline => "flip-inline",
            TryTactic::FlipStart => "flip-start",
            TryTactic::FlipX => "flip-x",
            TryTactic::FlipY => "flip-y",
        }
    }

    fn parse(s: &str) -> Option<TryTactic> {
        Some(match s.to_ascii_lowercase().as_str() {
            "flip-block" => TryTactic::FlipBlock,
            "flip-inline" => TryTactic::FlipInline,
            "flip-start" => TryTactic::FlipStart,
            "flip-x" => TryTactic::FlipX,
            "flip-y" => TryTactic::FlipY,
            _ => return None,
        })
    }
}

impl TryTactics {
    /// The tactics.
    pub fn iter(&self) -> impl Iterator<Item = TryTactic> + '_ {
        self.0.iter().flatten().copied()
    }

    fn is_empty(&self) -> bool {
        self.0[0].is_none()
    }
}

/// One entry of `position-try-fallbacks`.
#[derive(Debug, Clone, PartialEq)]
pub enum TryFallback {
    /// `<dashed-ident> || <try-tactic>`.
    Rule(Option<Arc<str>>, TryTactics),
    /// `<position-area>`.
    Area(PositionArea),
}

impl TryFallback {
    fn to_css(&self) -> String {
        match self {
            TryFallback::Rule(name, tactics) => {
                let mut parts: Vec<&str> = Vec::new();
                if let Some(n) = name {
                    parts.push(n);
                }
                for t in tactics.iter() {
                    parts.push(t.name());
                }
                parts.join(" ")
            }
            TryFallback::Area(a) => a.to_css(),
        }
    }
}

/// `position-try-order`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub enum TryOrder {
    #[default]
    Normal,
    MostWidth,
    MostHeight,
    MostBlockSize,
    MostInlineSize,
}

impl TryOrder {
    fn name(self) -> &'static str {
        match self {
            TryOrder::Normal => "normal",
            TryOrder::MostWidth => "most-width",
            TryOrder::MostHeight => "most-height",
            TryOrder::MostBlockSize => "most-block-size",
            TryOrder::MostInlineSize => "most-inline-size",
        }
    }

    fn parse(s: &str) -> Option<TryOrder> {
        Some(match s.to_ascii_lowercase().as_str() {
            "normal" => TryOrder::Normal,
            "most-width" => TryOrder::MostWidth,
            "most-height" => TryOrder::MostHeight,
            "most-block-size" => TryOrder::MostBlockSize,
            "most-inline-size" => TryOrder::MostInlineSize,
            _ => return None,
        })
    }
}

/// `position-visibility` bits (0 = `always`).
pub mod visibility {
    /// `anchor-valid`.
    pub const ANCHOR_VALID: u8 = 1;
    /// `anchor-visible`.
    pub const ANCHOR_VISIBLE: u8 = 2;
    /// `no-overflow`.
    pub const NO_OVERFLOW: u8 = 4;
}

fn visibility_css(v: u8) -> String {
    if v == 0 {
        return "always".into();
    }
    let mut parts = Vec::new();
    if v & visibility::ANCHOR_VALID != 0 {
        parts.push("anchor-valid");
    }
    if v & visibility::ANCHOR_VISIBLE != 0 {
        parts.push("anchor-visible");
    }
    if v & visibility::NO_OVERFLOW != 0 {
        parts.push("no-overflow");
    }
    parts.join(" ")
}

/// Computed anchor positioning properties.
#[derive(Debug, Clone, PartialEq)]
pub struct AnchorValues {
    /// `anchor-name` (empty = `none`).
    pub names: Arc<[Arc<str>]>,
    /// `anchor-scope`.
    pub scope: AnchorScope,
    /// `position-anchor`.
    pub position_anchor: PositionAnchor,
    /// `position-area`.
    pub area: PositionArea,
    /// `position-try-fallbacks` (empty = `none`).
    pub try_fallbacks: Arc<[TryFallback]>,
    /// `position-try-order`.
    pub try_order: TryOrder,
    /// `position-visibility` (see [`visibility`]).
    pub visibility: u8,
    /// Insets, sizes and margins that use anchor functions (see
    /// [`AnchorProp`]); the plain computed fields hold the initial value.
    pub exprs: [Option<Arc<AnchorCalc>>; ANCHOR_PROPS],
    /// The computed values with each `position-try-fallbacks` entry's
    /// `@position-try` rule applied (`None`: no rule), for absolutely
    /// positioned boxes.
    pub try_styles: Arc<[Option<Arc<ComputedValues>>]>,
}

impl Default for AnchorValues {
    fn default() -> Self {
        AnchorValues {
            names: Arc::from([]),
            scope: AnchorScope::None,
            position_anchor: PositionAnchor::Normal,
            area: PositionArea::NONE,
            try_fallbacks: Arc::from([]),
            try_order: TryOrder::Normal,
            visibility: visibility::ANCHOR_VISIBLE,
            exprs: Default::default(),
            try_styles: Arc::from([]),
        }
    }
}

impl AnchorValues {
    /// The expression of `p`, if it uses anchor functions.
    pub fn expr(&self, p: AnchorProp) -> Option<&AnchorCalc> {
        self.exprs[p as usize].as_deref()
    }

    /// Whether any inset, size or margin uses an anchor function.
    pub fn has_exprs(&self) -> bool {
        self.exprs.iter().any(Option::is_some)
    }
}

/// Whether `cv` needs the styles of its `@position-try` options.
pub(crate) fn wants_try_styles(cv: &ComputedValues) -> bool {
    matches!(
        cv.position,
        crate::computed::Position::Absolute | crate::computed::Position::Fixed
    ) && cv
        .anchor
        .try_fallbacks
        .iter()
        .any(|f| matches!(f, TryFallback::Rule(Some(_), _)))
}

/// The shared initial [`AnchorValues`].
pub fn initial() -> Arc<AnchorValues> {
    static INITIAL: std::sync::LazyLock<Arc<AnchorValues>> =
        std::sync::LazyLock::new(|| Arc::new(AnchorValues::default()));
    Arc::clone(&INITIAL)
}

/// A specified anchor positioning longhand.
#[derive(Debug, Clone, PartialEq)]
pub enum AnchorValue {
    /// `anchor-name`.
    Names(Vec<Arc<str>>),
    /// `anchor-scope`.
    Scope(AnchorScope),
    /// `position-anchor`.
    PositionAnchor(PositionAnchor),
    /// `position-area`.
    Area(PositionArea),
    /// `position-try-fallbacks`.
    Fallbacks(Vec<TryFallback>),
    /// `position-try-order`.
    Order(TryOrder),
    /// `position-visibility`.
    Visibility(u8),
}

/// Whether `id` is handled here.
pub(crate) fn is_anchor_longhand(id: LonghandId) -> bool {
    use LonghandId as L;
    matches!(
        id,
        L::AnchorName
            | L::AnchorScope
            | L::PositionAnchor
            | L::PositionArea
            | L::PositionTryFallbacks
            | L::PositionTryOrder
            | L::PositionVisibility
    )
}

/// The longhands of `position-try`.
pub(crate) const POSITION_TRY_LONGHANDS: &[LonghandId] = &[
    LonghandId::PositionTryOrder,
    LonghandId::PositionTryFallbacks,
];

fn dashed_list(input: &mut Input<'_>) -> Option<Vec<Arc<str>>> {
    let mut out = Vec::new();
    loop {
        let v = input.next()?;
        out.push(dashed_ident(v)?);
        if !input.comma() {
            break;
        }
    }
    Some(out)
}

fn parse_fallbacks(input: &mut Input<'_>) -> Option<Vec<TryFallback>> {
    if input.expect_ident("none") {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    for part in split_commas(input.rest()) {
        let mut i = Input::new(part);
        if let Some(a) = i.try_parse(|i| {
            let a = parse_position_area(i)?;
            (i.is_exhausted() && !a.is_none()).then_some(a)
        }) {
            out.push(TryFallback::Area(a));
            continue;
        }
        let mut name = None;
        let mut tactics = TryTactics::default();
        let mut n = 0;
        while let Some(v) = i.next() {
            if let Some(d) = dashed_ident(v) {
                if name.is_some() {
                    return None;
                }
                // `<dashed-ident> || <try-tactic>`: the tactics are together.
                if n > 0 && i.peek().is_some() {
                    return None;
                }
                name = Some(d);
                continue;
            }
            let t = TryTactic::parse(v.ident()?)?;
            if tactics.iter().any(|x| x == t) || n == 5 {
                return None;
            }
            // Tactics after the name, or before it only when it ends.
            tactics.0[n] = Some(t);
            n += 1;
        }
        if name.is_none() && tactics.is_empty() {
            return None;
        }
        out.push(TryFallback::Rule(name, tactics));
    }
    // (The parts consumed the rest.)
    while input.next_raw().is_some() {}
    Some(out)
}

fn parse_visibility(input: &mut Input<'_>) -> Option<u8> {
    if input.expect_ident("always") {
        return Some(0);
    }
    let mut v = 0u8;
    while let Some(id) = input.try_parse(|i| i.ident()) {
        let bit = match id.to_ascii_lowercase().as_str() {
            "anchor-valid" => visibility::ANCHOR_VALID,
            "anchor-visible" => visibility::ANCHOR_VISIBLE,
            "no-overflow" => visibility::NO_OVERFLOW,
            _ => return None,
        };
        if v & bit != 0 {
            return None;
        }
        v |= bit;
    }
    (v != 0).then_some(v)
}

/// Parses an anchor positioning longhand.
pub(crate) fn parse_longhand(id: LonghandId, value: &[ComponentValue]) -> Option<AnchorValue> {
    use LonghandId as L;
    let mut input = Input::new(value);
    let v = match id {
        L::AnchorName => {
            if input.expect_ident("none") {
                AnchorValue::Names(Vec::new())
            } else {
                AnchorValue::Names(dashed_list(&mut input)?)
            }
        }
        L::AnchorScope => {
            if input.expect_ident("none") {
                AnchorValue::Scope(AnchorScope::None)
            } else if input.expect_ident("all") {
                AnchorValue::Scope(AnchorScope::All)
            } else {
                AnchorValue::Scope(AnchorScope::Names(dashed_list(&mut input)?.into()))
            }
        }
        L::PositionAnchor => {
            let v = input.next()?;
            AnchorValue::PositionAnchor(match dashed_ident(v) {
                Some(n) => PositionAnchor::Name(n),
                None => match v.ident()?.to_ascii_lowercase().as_str() {
                    "normal" => PositionAnchor::Normal,
                    "none" => PositionAnchor::None,
                    "auto" => PositionAnchor::Auto,
                    "match-parent" => PositionAnchor::MatchParent,
                    _ => return None,
                },
            })
        }
        L::PositionArea => AnchorValue::Area(parse_position_area(&mut input)?),
        L::PositionTryFallbacks => AnchorValue::Fallbacks(parse_fallbacks(&mut input)?),
        L::PositionTryOrder => AnchorValue::Order(TryOrder::parse(input.ident()?)?),
        L::PositionVisibility => AnchorValue::Visibility(parse_visibility(&mut input)?),
        _ => return None,
    };
    input.is_exhausted().then_some(v)
}

/// Parses `position-try: <position-try-order>? <position-try-fallbacks>`.
pub(crate) fn parse_position_try(
    value: &[ComponentValue],
) -> Option<Vec<(LonghandId, SpecifiedValue)>> {
    let mut input = Input::new(value);
    let order = input
        .try_parse(|i| TryOrder::parse(i.ident()?))
        .unwrap_or_default();
    let fallbacks = parse_fallbacks(&mut input)?;
    if !input.is_exhausted() {
        return None;
    }
    let v = |a: AnchorValue| SpecifiedValue::Anchor(Box::new(a));
    Some(vec![
        (LonghandId::PositionTryOrder, v(AnchorValue::Order(order))),
        (
            LonghandId::PositionTryFallbacks,
            v(AnchorValue::Fallbacks(fallbacks)),
        ),
    ])
}

fn names_css(names: &[Arc<str>]) -> String {
    if names.is_empty() {
        return "none".into();
    }
    names.iter().map(|n| &**n).collect::<Vec<_>>().join(", ")
}

fn fallbacks_css(f: &[TryFallback]) -> String {
    if f.is_empty() {
        return "none".into();
    }
    f.iter()
        .map(TryFallback::to_css)
        .collect::<Vec<_>>()
        .join(", ")
}

fn position_anchor_css(p: &PositionAnchor) -> String {
    match p {
        PositionAnchor::Normal => "normal".into(),
        PositionAnchor::None => "none".into(),
        PositionAnchor::Auto => "auto".into(),
        PositionAnchor::MatchParent => "match-parent".into(),
        PositionAnchor::Name(n) => n.to_string(),
    }
}

fn scope_css(s: &AnchorScope) -> String {
    match s {
        AnchorScope::None => "none".into(),
        AnchorScope::All => "all".into(),
        AnchorScope::Names(n) => names_css(n),
    }
}

impl AnchorValue {
    /// The specified value's serialization.
    pub fn to_css(&self) -> String {
        match self {
            AnchorValue::Names(n) => names_css(n),
            AnchorValue::Scope(s) => scope_css(s),
            AnchorValue::PositionAnchor(p) => position_anchor_css(p),
            AnchorValue::Area(a) => a.to_css(),
            AnchorValue::Fallbacks(f) => fallbacks_css(f),
            AnchorValue::Order(o) => o.name().into(),
            AnchorValue::Visibility(v) => visibility_css(*v),
        }
    }
}

/// Applies a specified value.
pub(crate) fn apply(v: &AnchorValue, cv: &mut ComputedValues) {
    let a = Arc::make_mut(&mut cv.anchor);
    match v {
        AnchorValue::Names(n) => a.names = n.clone().into(),
        AnchorValue::Scope(s) => a.scope = s.clone(),
        AnchorValue::PositionAnchor(p) => a.position_anchor = p.clone(),
        AnchorValue::Area(x) => a.area = *x,
        AnchorValue::Fallbacks(f) => a.try_fallbacks = f.clone().into(),
        AnchorValue::Order(o) => a.try_order = *o,
        AnchorValue::Visibility(x) => a.visibility = *x,
    }
}

/// Copies a longhand's computed value (anchor longhands, and the anchor
/// expression of insets, sizes and margins).
pub(crate) fn copy_field(id: LonghandId, src: &ComputedValues, dst: &mut ComputedValues) -> bool {
    use LonghandId as L;
    if Arc::ptr_eq(&src.anchor, &dst.anchor) {
        return is_anchor_longhand(id);
    }
    if let Some(p) = AnchorProp::of(id) {
        if src.anchor.exprs[p as usize] != dst.anchor.exprs[p as usize] {
            Arc::make_mut(&mut dst.anchor).exprs[p as usize] = src.anchor.exprs[p as usize].clone();
        }
        return false;
    }
    if !is_anchor_longhand(id) {
        return false;
    }
    let (s, d) = (&src.anchor, Arc::make_mut(&mut dst.anchor));
    match id {
        L::AnchorName => d.names = s.names.clone(),
        L::AnchorScope => d.scope = s.scope.clone(),
        L::PositionAnchor => d.position_anchor = s.position_anchor.clone(),
        L::PositionArea => d.area = s.area,
        L::PositionTryFallbacks => d.try_fallbacks = s.try_fallbacks.clone(),
        L::PositionTryOrder => d.try_order = s.try_order,
        L::PositionVisibility => d.visibility = s.visibility,
        _ => {}
    }
    true
}

/// Sets the anchor expression of `p` (`None` clears it).
pub(crate) fn set_expr(cv: &mut ComputedValues, p: AnchorProp, e: Option<AnchorCalc>) {
    let i = p as usize;
    if e.is_none() && cv.anchor.exprs[i].is_none() {
        return;
    }
    Arc::make_mut(&mut cv.anchor).exprs[i] = e.map(Arc::new);
}

/// The anchor expression of a specified `<length-percentage>`, if it has
/// anchor functions.
pub(crate) fn expr_of(v: &SpecifiedLP, ctx: &Context) -> Option<AnchorCalc> {
    match v {
        SpecifiedLP::Calc(c) if c.has_anchor() => Some(AnchorCalc::compute(c, ctx)),
        _ => None,
    }
}

/// Resolved values of the anchor positioning longhands
/// (`getComputedStyle()`).
pub fn serialize_computed(cv: &ComputedValues, p: &mut impl FnMut(&str, String)) {
    let a = &cv.anchor;
    p("anchor-name", names_css(&a.names));
    p("anchor-scope", scope_css(&a.scope));
    p("position-anchor", position_anchor_css(&a.position_anchor));
    p("position-area", a.area.computed_css());
    p("position-try-fallbacks", fallbacks_css(&a.try_fallbacks));
    p("position-try-order", a.try_order.name().into());
    p(
        "position-try",
        if a.try_order == TryOrder::Normal {
            fallbacks_css(&a.try_fallbacks)
        } else {
            format!("{} {}", a.try_order.name(), fallbacks_css(&a.try_fallbacks))
        },
    );
    p("position-visibility", visibility_css(a.visibility));
}

/// The specified value of `name` written as `text`, serialized
/// canonically, for the anchor positioning properties and values with
/// anchor functions (`None`: not one of those, or invalid).
pub fn specified_value(name: &str, text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let id = LonghandId::from_name(name);
    let shorthand = crate::properties::ShorthandId::from_name(name);
    let anchor_prop = id.is_some_and(is_anchor_longhand)
        || shorthand == Some(crate::properties::ShorthandId::PositionTry);
    if !anchor_prop && !lower.contains("anchor") {
        return None;
    }
    let tokens = rustomium_css_parser::parse_component_values(text).output;
    if crate::input::contains_var(&tokens) {
        return None;
    }
    // (CSS-wide keywords stay as written.)
    let mut first = Input::new(&tokens);
    if first
        .ident()
        .and_then(crate::properties::CssWide::from_ident)
        .is_some()
        && first.is_exhausted()
    {
        return None;
    }
    if let Some(id) = id {
        if is_anchor_longhand(id) {
            return parse_longhand(id, &tokens).map(|v| v.to_css());
        }
        let v = crate::properties::parse_longhand_value(id, &tokens)?;
        return specified_css(&v);
    }
    let sh = shorthand?;
    if sh == crate::properties::ShorthandId::PositionTry {
        let mut input = Input::new(&tokens);
        let order = input
            .try_parse(|i| TryOrder::parse(i.ident()?))
            .unwrap_or_default();
        let f = parse_fallbacks(&mut input)?;
        return Some(if order == TryOrder::Normal {
            fallbacks_css(&f)
        } else {
            format!("{} {}", order.name(), fallbacks_css(&f))
        });
    }
    // Box shorthands (`inset`, `margin-block`, …): each component.
    let parsed = crate::properties::parse_shorthand(sh, &tokens)?;
    let parts: Vec<String> = parsed
        .iter()
        .map(|(_, v)| specified_css(v))
        .collect::<Option<_>>()?;
    Some(match parts.as_slice() {
        [a, b, c, d] if a == b && b == c && c == d => a.clone(),
        [a, b, c, d] if a == c && b == d => format!("{a} {b}"),
        [a, b, c, d] if b == d => format!("{a} {b} {c}"),
        [a, b, c, d] => format!("{a} {b} {c} {d}"),
        [a, b] if a == b => a.clone(),
        [a, b] => format!("{a} {b}"),
        _ => return None,
    })
}

/// The serialization of an inset, size or margin value (`None` for
/// others).
fn specified_css(v: &SpecifiedValue) -> Option<String> {
    use crate::properties::{LPAuto, MaxSizeSpec, SizeSpec};
    Some(match v {
        SpecifiedValue::LPAuto(LPAuto::Auto) | SpecifiedValue::Size(SizeSpec::Auto) => {
            "auto".into()
        }
        SpecifiedValue::LPAuto(LPAuto::LP(l))
        | SpecifiedValue::Size(SizeSpec::LP(l))
        | SpecifiedValue::MaxSize(MaxSizeSpec::LP(l)) => l.to_css(),
        SpecifiedValue::MaxSize(MaxSizeSpec::None) => "none".into(),
        SpecifiedValue::Size(SizeSpec::MinContent)
        | SpecifiedValue::MaxSize(MaxSizeSpec::MinContent) => "min-content".into(),
        SpecifiedValue::Size(SizeSpec::MaxContent)
        | SpecifiedValue::MaxSize(MaxSizeSpec::MaxContent) => "max-content".into(),
        SpecifiedValue::Size(SizeSpec::FitContent)
        | SpecifiedValue::MaxSize(MaxSizeSpec::FitContent) => "fit-content".into(),
        SpecifiedValue::Size(SizeSpec::Stretch) => "stretch".into(),
        _ => return None,
    })
}

/// The value of `position-try-order` / `position-try-fallbacks` declared
/// through `position-try` (`decl` gives a declaration's text and priority).
pub fn cssom_value(
    name: &str,
    decl: impl Fn(&str) -> Option<(String, bool)>,
) -> Option<(String, bool)> {
    let id = LonghandId::from_name(name)?;
    if !POSITION_TRY_LONGHANDS.contains(&id) {
        return None;
    }
    let (text, important) = decl("position-try")?;
    if crate::properties::CssWide::from_ident(text.trim()).is_some() {
        return Some((text.trim().to_ascii_lowercase(), important));
    }
    let tokens = rustomium_css_parser::parse_component_values(&text).output;
    let parsed = parse_position_try(&tokens)?;
    let v = parsed.iter().find(|(l, _)| *l == id)?;
    match &v.1 {
        SpecifiedValue::Anchor(a) => Some((a.to_css(), important)),
        _ => None,
    }
}
