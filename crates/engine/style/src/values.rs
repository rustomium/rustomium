//! Numeric values: lengths, percentages, numbers, angles and math functions.
//!
//! <https://www.w3.org/TR/css-values-4/>
//!
//! Specified lengths keep their unit (or a `calc()` tree) until computed
//! against a [`Context`]. Approximations, documented here once:
//! - `ex` = 0.5em, `ch` = 0.5em, `cap` = 0.7em, `ic` = 1em (no font metrics
//!   are available to style resolution); `rex`/`rch`/`rcap`/`ric` likewise
//!   relative to the root font size;
//! - small/large/dynamic viewport units (`svh`, `lvw`, `dvb`, …) equal the
//!   plain viewport units, container query units (`cqw`, …) use the viewport;
//! - `lh` uses the element's line height (`normal` = 1.2em);
//! - `min()`/`max()`/`clamp()` that mix lengths and percentages cannot be
//!   represented by [`LengthPercentage`]: the winning argument is chosen by
//!   evaluating percentages against the viewport width, and that argument is
//!   kept as `px + %`.

use rustomium_css_parser::{ComponentValue, Function, Token};

use crate::computed::{LengthPercentage, Px};
use crate::input::Input;

/// Maximum nesting depth of math functions (avoids stack overflow on hostile input).
const MAX_CALC_DEPTH: u32 = 32;

/// A length unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LengthUnit {
    /// `px`
    Px,
    /// `cm`
    Cm,
    /// `mm`
    Mm,
    /// `Q`
    Q,
    /// `in`
    In,
    /// `pt`
    Pt,
    /// `pc`
    Pc,
    /// `em`
    Em,
    /// `rem`
    Rem,
    /// `ex`
    Ex,
    /// `rex`
    Rex,
    /// `ch`
    Ch,
    /// `rch`
    Rch,
    /// `cap`
    Cap,
    /// `rcap`
    Rcap,
    /// `ic`
    Ic,
    /// `ric`
    Ric,
    /// `lh`
    Lh,
    /// `rlh`
    Rlh,
    /// `vw` (and `svw`, `lvw`, `dvw`)
    Vw,
    /// `vh` (and variants)
    Vh,
    /// `vmin` (and variants)
    Vmin,
    /// `vmax` (and variants)
    Vmax,
    /// `vi` (and variants)
    Vi,
    /// `vb` (and variants)
    Vb,
    /// `cqw` (container query width; CSS Conditional 5 §9)
    Cqw,
    /// `cqh`
    Cqh,
    /// `cqi`
    Cqi,
    /// `cqb`
    Cqb,
    /// `cqmin`
    Cqmin,
    /// `cqmax`
    Cqmax,
}

impl LengthUnit {
    /// Parses a unit name (ASCII case-insensitive).
    pub fn from_name(unit: &str) -> Option<LengthUnit> {
        let u = unit.to_ascii_lowercase();
        let base = match u.as_str() {
            "px" => return Some(LengthUnit::Px),
            "cm" => return Some(LengthUnit::Cm),
            "mm" => return Some(LengthUnit::Mm),
            "q" => return Some(LengthUnit::Q),
            "in" => return Some(LengthUnit::In),
            "pt" => return Some(LengthUnit::Pt),
            "pc" => return Some(LengthUnit::Pc),
            "em" => return Some(LengthUnit::Em),
            "rem" => return Some(LengthUnit::Rem),
            "ex" => return Some(LengthUnit::Ex),
            "rex" => return Some(LengthUnit::Rex),
            "ch" => return Some(LengthUnit::Ch),
            "rch" => return Some(LengthUnit::Rch),
            "cap" => return Some(LengthUnit::Cap),
            "rcap" => return Some(LengthUnit::Rcap),
            "ic" => return Some(LengthUnit::Ic),
            "ric" => return Some(LengthUnit::Ric),
            "lh" => return Some(LengthUnit::Lh),
            "rlh" => return Some(LengthUnit::Rlh),
            "cqw" => return Some(LengthUnit::Cqw),
            "cqh" => return Some(LengthUnit::Cqh),
            "cqi" => return Some(LengthUnit::Cqi),
            "cqb" => return Some(LengthUnit::Cqb),
            "cqmin" => return Some(LengthUnit::Cqmin),
            "cqmax" => return Some(LengthUnit::Cqmax),
            s => s
                .strip_prefix("sv")
                .or_else(|| s.strip_prefix("lv"))
                .or_else(|| s.strip_prefix("dv"))
                .or_else(|| s.strip_prefix('v'))?,
        };
        Some(match base {
            "w" => LengthUnit::Vw,
            "h" => LengthUnit::Vh,
            "min" => LengthUnit::Vmin,
            "max" => LengthUnit::Vmax,
            "i" => LengthUnit::Vi,
            "b" => LengthUnit::Vb,
            _ => return None,
        })
    }

    /// The canonical (lowercase) unit name (viewport variants as `v*`).
    pub fn name(self) -> &'static str {
        use LengthUnit as U;
        match self {
            U::Px => "px",
            U::Cm => "cm",
            U::Mm => "mm",
            U::Q => "q",
            U::In => "in",
            U::Pt => "pt",
            U::Pc => "pc",
            U::Em => "em",
            U::Rem => "rem",
            U::Ex => "ex",
            U::Rex => "rex",
            U::Ch => "ch",
            U::Rch => "rch",
            U::Cap => "cap",
            U::Rcap => "rcap",
            U::Ic => "ic",
            U::Ric => "ric",
            U::Lh => "lh",
            U::Rlh => "rlh",
            U::Vw => "vw",
            U::Vh => "vh",
            U::Vmin => "vmin",
            U::Vmax => "vmax",
            U::Vi => "vi",
            U::Vb => "vb",
            U::Cqw => "cqw",
            U::Cqh => "cqh",
            U::Cqi => "cqi",
            U::Cqb => "cqb",
            U::Cqmin => "cqmin",
            U::Cqmax => "cqmax",
        }
    }

    /// Whether the unit depends on the element's font size.
    pub fn is_font_relative(self) -> bool {
        matches!(
            self,
            LengthUnit::Em | LengthUnit::Ex | LengthUnit::Ch | LengthUnit::Cap | LengthUnit::Ic
        )
    }
}

/// A length with its unit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Length {
    /// The number.
    pub value: f32,
    /// The unit.
    pub unit: LengthUnit,
}

/// Everything needed to compute lengths to px.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Context {
    /// The font size `em` refers to (the parent's for `font-size` itself).
    pub font_size: Px,
    /// The root element's font size (`rem`).
    pub root_font_size: Px,
    /// The element's line height in px (`lh`).
    pub line_height: Px,
    /// The root element's line height in px (`rlh`).
    pub root_line_height: Px,
    /// Viewport width.
    pub viewport_width: Px,
    /// Viewport height.
    pub viewport_height: Px,
    /// Content-box width of the nearest container with inline-size (or
    /// size) containment (`cqw`, `cqi`); `None`: the small viewport.
    pub container_width: Option<Px>,
    /// Content-box height of the nearest size container (`cqh`, `cqb`).
    pub container_height: Option<Px>,
    /// The effective zoom: every length is multiplied by it (the other
    /// fields are unzoomed; CSS Viewport §4).
    pub zoom: f32,
}

thread_local! {
    static UNZOOM: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
}

/// Runs `f` with the effective zoom that serialized computed lengths are
/// divided by (`getComputedStyle()` reports unzoomed values).
pub fn with_unzoom<R>(zoom: f32, f: impl FnOnce() -> R) -> R {
    let z = if zoom.is_finite() && zoom > 0.0 {
        zoom
    } else {
        1.0
    };
    let old = UNZOOM.with(|c| c.replace(z));
    let r = f();
    UNZOOM.with(|c| c.set(old));
    r
}

/// A computed length in px as serialized (see [`with_unzoom`]).
pub fn unzoom(px: f32) -> f32 {
    let z = UNZOOM.with(|c| c.get());
    if z == 1.0 { px } else { px / z }
}

impl Default for Context {
    fn default() -> Self {
        Context {
            font_size: 16.0,
            root_font_size: 16.0,
            line_height: 19.2,
            root_line_height: 19.2,
            viewport_width: 800.0,
            viewport_height: 600.0,
            container_width: None,
            container_height: None,
            zoom: 1.0,
        }
    }
}

impl Length {
    /// Computes to px.
    pub fn to_px(self, ctx: &Context) -> Px {
        let v = self.value;
        let px = match self.unit {
            LengthUnit::Px => v,
            LengthUnit::Cm => v * 96.0 / 2.54,
            LengthUnit::Mm => v * 96.0 / 25.4,
            LengthUnit::Q => v * 96.0 / 101.6,
            LengthUnit::In => v * 96.0,
            LengthUnit::Pt => v * 96.0 / 72.0,
            LengthUnit::Pc => v * 16.0,
            LengthUnit::Em | LengthUnit::Ic => v * ctx.font_size,
            LengthUnit::Rem | LengthUnit::Ric => v * ctx.root_font_size,
            LengthUnit::Ex | LengthUnit::Ch => v * ctx.font_size * 0.5,
            LengthUnit::Rex | LengthUnit::Rch => v * ctx.root_font_size * 0.5,
            LengthUnit::Cap => v * ctx.font_size * 0.7,
            LengthUnit::Rcap => v * ctx.root_font_size * 0.7,
            LengthUnit::Lh => v * ctx.line_height,
            LengthUnit::Rlh => v * ctx.root_line_height,
            LengthUnit::Vw | LengthUnit::Vi => v * ctx.viewport_width / 100.0,
            LengthUnit::Vh | LengthUnit::Vb => v * ctx.viewport_height / 100.0,
            LengthUnit::Vmin => v * ctx.viewport_width.min(ctx.viewport_height) / 100.0,
            LengthUnit::Vmax => v * ctx.viewport_width.max(ctx.viewport_height) / 100.0,
            LengthUnit::Cqw | LengthUnit::Cqi => {
                v * ctx.container_width.unwrap_or(ctx.viewport_width) / 100.0
            }
            LengthUnit::Cqh | LengthUnit::Cqb => {
                v * ctx.container_height.unwrap_or(ctx.viewport_height) / 100.0
            }
            LengthUnit::Cqmin | LengthUnit::Cqmax => {
                let w = ctx.container_width.unwrap_or(ctx.viewport_width);
                let h = ctx.container_height.unwrap_or(ctx.viewport_height);
                v * if self.unit == LengthUnit::Cqmin {
                    w.min(h)
                } else {
                    w.max(h)
                } / 100.0
            }
        };
        let px = px * ctx.zoom;
        if px.is_finite() {
            px
        } else if px.is_nan() {
            0.0
        } else {
            px.signum() * f32::MAX / 4.0
        }
    }
}

/// The category of a math expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalcKind {
    /// `<number>`
    Number,
    /// `<length>`
    Length,
    /// `<percentage>`
    Percentage,
    /// `<length-percentage>`
    LengthPercentage,
    /// `<angle>` (degrees)
    Angle,
}

/// A math function tree (`calc()`, `min()`, `max()`, `clamp()`).
#[derive(Debug, Clone, PartialEq)]
pub enum CalcNode {
    /// A number.
    Number(f32),
    /// A percentage (`50%` is `50.0`).
    Percentage(f32),
    /// A length.
    Length(Length),
    /// An angle in degrees.
    Angle(f32),
    /// A sum.
    Sum(Vec<CalcNode>),
    /// A product.
    Product(Vec<CalcNode>),
    /// `1 / x` (only of numbers).
    Invert(Box<CalcNode>),
    /// `min()`.
    Min(Vec<CalcNode>),
    /// `max()`.
    Max(Vec<CalcNode>),
    /// `clamp(min, val, max)`.
    Clamp(Box<[CalcNode; 3]>),
    /// `anchor()` or `anchor-size()` (CSS Anchor Positioning 1 §3), a
    /// length resolved by layout.
    Anchor(Box<crate::anchor::AnchorFunction>),
}

/// Which anchor functions a `<length-percentage>` may contain: `anchor()`
/// in insets, `anchor-size()` in insets, sizes and margins (CSS Anchor
/// Positioning 1 §3.2 / §3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AnchorMode {
    /// `anchor()` is allowed.
    pub anchor: bool,
    /// `anchor-size()` is allowed.
    pub size: bool,
}

impl AnchorMode {
    /// Neither.
    pub const NONE: AnchorMode = AnchorMode {
        anchor: false,
        size: false,
    };
    /// Insets: both.
    pub const INSET: AnchorMode = AnchorMode {
        anchor: true,
        size: true,
    };
    /// Sizes and margins: `anchor-size()`.
    pub const SIZE: AnchorMode = AnchorMode {
        anchor: false,
        size: true,
    };

    pub(crate) fn allows(self, name: &str) -> bool {
        if name.eq_ignore_ascii_case("anchor") {
            self.anchor
        } else if name.eq_ignore_ascii_case("anchor-size") {
            self.size
        } else {
            false
        }
    }
}

/// A linear combination: `number + px + fraction × basis` (only one of
/// `number`/`px+fraction`/`deg` is meaningful, depending on the kind).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CalcValue {
    /// Number part (numbers) or angle in degrees (angles).
    pub number: f64,
    /// Length part in px.
    pub px: f64,
    /// Percentage part as a fraction.
    pub fraction: f64,
}

impl CalcNode {
    /// The category, or `None` if the expression is ill-typed.
    pub fn kind(&self) -> Option<CalcKind> {
        use CalcKind as K;
        Some(match self {
            CalcNode::Number(_) => K::Number,
            CalcNode::Percentage(_) => K::Percentage,
            CalcNode::Length(_) | CalcNode::Anchor(_) => K::Length,
            CalcNode::Angle(_) => K::Angle,
            CalcNode::Invert(n) => {
                if n.kind()? != K::Number {
                    return None;
                }
                K::Number
            }
            CalcNode::Product(items) => {
                let mut kind = K::Number;
                for k in items.iter().map(CalcNode::kind) {
                    match (kind, k?) {
                        (K::Number, k) => kind = k,
                        (_, K::Number) => {}
                        _ => return None,
                    }
                }
                kind
            }
            CalcNode::Sum(items) | CalcNode::Min(items) | CalcNode::Max(items) => {
                combine(items.iter().map(CalcNode::kind))?
            }
            CalcNode::Clamp(items) => combine(items.iter().map(CalcNode::kind))?,
        })
    }

    /// Evaluates to a linear combination. `ctx` resolves relative lengths;
    /// `basis_hint` is used to compare mixed lengths/percentages in
    /// `min()`/`max()`/`clamp()`.
    pub fn eval(&self, ctx: &Context, basis_hint: f64) -> CalcValue {
        match self {
            CalcNode::Number(n) => CalcValue {
                number: f64::from(*n),
                ..Default::default()
            },
            CalcNode::Angle(n) => CalcValue {
                number: f64::from(*n),
                ..Default::default()
            },
            CalcNode::Percentage(p) => CalcValue {
                fraction: f64::from(*p) / 100.0,
                ..Default::default()
            },
            CalcNode::Length(l) => CalcValue {
                px: f64::from(l.to_px(ctx)),
                ..Default::default()
            },
            // (Resolved by layout; style-time evaluation takes the fallback.)
            CalcNode::Anchor(a) => match &a.fallback {
                Some(f) => {
                    let v = f.compute(ctx);
                    CalcValue {
                        px: f64::from(v.px),
                        fraction: f64::from(v.fraction),
                        ..Default::default()
                    }
                }
                None => CalcValue::default(),
            },
            CalcNode::Sum(items) => items.iter().fold(CalcValue::default(), |acc, n| {
                let v = n.eval(ctx, basis_hint);
                CalcValue {
                    number: acc.number + v.number,
                    px: acc.px + v.px,
                    fraction: acc.fraction + v.fraction,
                }
            }),
            CalcNode::Product(items) => {
                let mut factor = 1.0;
                let mut dim: Option<CalcValue> = None;
                for n in items {
                    let v = n.eval(ctx, basis_hint);
                    if matches!(n.kind(), Some(CalcKind::Number)) {
                        factor *= v.number;
                    } else {
                        dim = Some(v);
                    }
                }
                match dim {
                    Some(v) => CalcValue {
                        number: v.number * factor,
                        px: v.px * factor,
                        fraction: v.fraction * factor,
                    },
                    None => CalcValue {
                        number: factor,
                        ..Default::default()
                    },
                }
            }
            CalcNode::Invert(n) => {
                let v = n.eval(ctx, basis_hint).number;
                CalcValue {
                    number: if v == 0.0 { f64::INFINITY } else { 1.0 / v },
                    ..Default::default()
                }
            }
            CalcNode::Min(items) | CalcNode::Max(items) => {
                let is_min = matches!(self, CalcNode::Min(_));
                let mut best: Option<(f64, CalcValue)> = None;
                for n in items {
                    let v = n.eval(ctx, basis_hint);
                    let key = v.number + v.px + v.fraction * basis_hint;
                    let better = match best {
                        None => true,
                        Some((b, _)) => {
                            if is_min {
                                key < b
                            } else {
                                key > b
                            }
                        }
                    };
                    if better {
                        best = Some((key, v));
                    }
                }
                best.map(|(_, v)| v).unwrap_or_default()
            }
            CalcNode::Clamp(items) => {
                let [lo, val, hi] = &**items;
                let max = CalcNode::Max(vec![lo.clone(), val.clone()]);
                CalcNode::Min(vec![max, hi.clone()]).eval(ctx, basis_hint)
            }
        }
    }

    /// Whether evaluation needs a [`Context`] (relative lengths).
    pub fn is_context_free(&self) -> bool {
        match self {
            CalcNode::Length(l) => l.unit == LengthUnit::Px,
            CalcNode::Number(_) | CalcNode::Percentage(_) | CalcNode::Angle(_) => true,
            CalcNode::Anchor(_) => false,
            CalcNode::Invert(n) => n.is_context_free(),
            CalcNode::Sum(v) | CalcNode::Product(v) | CalcNode::Min(v) | CalcNode::Max(v) => {
                v.iter().all(CalcNode::is_context_free)
            }
            CalcNode::Clamp(v) => v.iter().all(CalcNode::is_context_free),
        }
    }

    /// Whether the expression contains `anchor()` or `anchor-size()`.
    pub fn has_anchor(&self) -> bool {
        match self {
            CalcNode::Anchor(_) => true,
            CalcNode::Number(_)
            | CalcNode::Percentage(_)
            | CalcNode::Length(_)
            | CalcNode::Angle(_) => false,
            CalcNode::Invert(n) => n.has_anchor(),
            CalcNode::Sum(v) | CalcNode::Product(v) | CalcNode::Min(v) | CalcNode::Max(v) => {
                v.iter().any(CalcNode::has_anchor)
            }
            CalcNode::Clamp(v) => v.iter().any(CalcNode::has_anchor),
        }
    }
}

fn combine(kinds: impl Iterator<Item = Option<CalcKind>>) -> Option<CalcKind> {
    use CalcKind as K;
    let mut acc: Option<CalcKind> = None;
    for k in kinds {
        let k = k?;
        acc = Some(match (acc, k) {
            (None, k) => k,
            (Some(a), b) if a == b => a,
            (Some(K::Length | K::Percentage | K::LengthPercentage), K::Length | K::Percentage)
            | (Some(K::Length | K::Percentage), K::LengthPercentage) => K::LengthPercentage,
            _ => return None,
        });
    }
    acc
}

/// Whether `name` is a math function we support.
pub fn is_math_function(name: &str) -> bool {
    ["calc", "min", "max", "clamp", "-webkit-calc", "-moz-calc"]
        .iter()
        .any(|n| name.eq_ignore_ascii_case(n))
}

/// Parses a math function into a tree.
pub fn parse_math_function(f: &Function) -> Option<CalcNode> {
    parse_math(f, 0, AnchorMode::NONE)
}

/// Parses a math function, or an anchor function `mode` allows, into a
/// tree.
pub fn parse_math_function_in(f: &Function, mode: AnchorMode) -> Option<CalcNode> {
    if mode.allows(&f.name) {
        return crate::anchor::parse_anchor_function(f, mode, 0)
            .map(|a| CalcNode::Anchor(Box::new(a)));
    }
    parse_math(f, 0, mode)
}

pub(crate) fn parse_math(f: &Function, depth: u32, mode: AnchorMode) -> Option<CalcNode> {
    if depth > MAX_CALC_DEPTH {
        return None;
    }
    let name = f.name.to_ascii_lowercase();
    let node = match name.as_str() {
        "calc" | "-webkit-calc" | "-moz-calc" => {
            let mut input = Input::new(&f.arguments);
            let n = parse_sum(&mut input, depth, mode)?;
            if !input.is_exhausted() {
                return None;
            }
            n
        }
        "min" | "max" | "clamp" => {
            let mut args = Vec::new();
            for part in crate::input::split_commas(&f.arguments) {
                let mut input = Input::new(part);
                args.push(parse_sum(&mut input, depth, mode)?);
                if !input.is_exhausted() {
                    return None;
                }
            }
            match name.as_str() {
                "min" if !args.is_empty() => CalcNode::Min(args),
                "max" if !args.is_empty() => CalcNode::Max(args),
                "clamp" if args.len() == 3 => {
                    let mut it = args.into_iter();
                    let (a, b, c) = (it.next()?, it.next()?, it.next()?);
                    CalcNode::Clamp(Box::new([a, b, c]))
                }
                _ => return None,
            }
        }
        _ => return None,
    };
    node.kind()?;
    Some(node)
}

fn parse_sum(input: &mut Input<'_>, depth: u32, mode: AnchorMode) -> Option<CalcNode> {
    let mut items = vec![parse_product(input, depth, mode)?];
    loop {
        // `+`/`-` must be surrounded by whitespace.
        let pos = input.position();
        if !input.peek_raw().is_some_and(ComponentValue::is_whitespace) {
            break;
        }
        input.skip_ws();
        let op = match input.peek_raw() {
            Some(v) if v.is_delim('+') => '+',
            Some(v) if v.is_delim('-') => '-',
            _ => {
                input.reset(pos);
                break;
            }
        };
        input.next_raw();
        if !input.peek_raw().is_some_and(ComponentValue::is_whitespace) {
            return None;
        }
        let rhs = parse_product(input, depth, mode)?;
        items.push(if op == '-' {
            CalcNode::Product(vec![CalcNode::Number(-1.0), rhs])
        } else {
            rhs
        });
    }
    Some(if items.len() == 1 {
        items.pop()?
    } else {
        CalcNode::Sum(items)
    })
}

fn parse_product(input: &mut Input<'_>, depth: u32, mode: AnchorMode) -> Option<CalcNode> {
    let mut items = vec![parse_value(input, depth, mode)?];
    loop {
        let pos = input.position();
        let op = match input.next() {
            Some(v) if v.is_delim('*') => '*',
            Some(v) if v.is_delim('/') => '/',
            _ => {
                input.reset(pos);
                break;
            }
        };
        let rhs = parse_value(input, depth, mode)?;
        items.push(if op == '/' {
            CalcNode::Invert(Box::new(rhs))
        } else {
            rhs
        });
    }
    Some(if items.len() == 1 {
        items.pop()?
    } else {
        CalcNode::Product(items)
    })
}

fn parse_value(input: &mut Input<'_>, depth: u32, mode: AnchorMode) -> Option<CalcNode> {
    let v = input.next()?;
    Some(match v {
        ComponentValue::Token(t, _) => match t {
            Token::Number(n) => CalcNode::Number(n.f32()),
            Token::Percentage(n) => CalcNode::Percentage(n.f32()),
            Token::Dimension(n, unit) => {
                if let Some(unit) = LengthUnit::from_name(unit) {
                    CalcNode::Length(Length {
                        value: n.f32(),
                        unit,
                    })
                } else {
                    CalcNode::Angle(angle_to_deg(n.f32(), unit)?)
                }
            }
            Token::Ident(s) => match s.to_ascii_lowercase().as_str() {
                "e" => CalcNode::Number(std::f32::consts::E),
                "pi" => CalcNode::Number(std::f32::consts::PI),
                "infinity" => CalcNode::Number(f32::MAX),
                "-infinity" => CalcNode::Number(f32::MIN),
                "nan" => CalcNode::Number(0.0),
                _ => return None,
            },
            _ => return None,
        },
        ComponentValue::Block(b) if b.kind == rustomium_css_parser::BlockKind::Paren => {
            let mut inner = Input::new(&b.contents);
            let n = parse_sum(&mut inner, depth + 1, mode)?;
            if !inner.is_exhausted() {
                return None;
            }
            n
        }
        ComponentValue::Function(f) if mode.allows(&f.name) => {
            if depth > MAX_CALC_DEPTH {
                return None;
            }
            CalcNode::Anchor(Box::new(crate::anchor::parse_anchor_function(
                f,
                mode,
                depth + 1,
            )?))
        }
        ComponentValue::Function(f) => parse_math(f, depth + 1, mode)?,
        ComponentValue::Block(_) => return None,
    })
}

/// Converts an angle to degrees.
pub fn angle_to_deg(value: f32, unit: &str) -> Option<f32> {
    let u = unit.to_ascii_lowercase();
    Some(match u.as_str() {
        "deg" => value,
        "grad" => value * 0.9,
        "rad" => value.to_degrees(),
        "turn" => value * 360.0,
        _ => return None,
    })
}

/// A specified `<length-percentage>`.
#[derive(Debug, Clone, PartialEq)]
pub enum SpecifiedLP {
    /// A length.
    Length(Length),
    /// A percentage (`50%` is `50.0`).
    Percentage(f32),
    /// A math expression of kind length, percentage or length-percentage.
    Calc(Box<CalcNode>),
}

impl SpecifiedLP {
    /// Zero.
    pub const ZERO: SpecifiedLP = SpecifiedLP::Length(Length {
        value: 0.0,
        unit: LengthUnit::Px,
    });

    /// A px length.
    pub fn px(v: f32) -> Self {
        SpecifiedLP::Length(Length {
            value: v,
            unit: LengthUnit::Px,
        })
    }

    /// Computes to `px + %`.
    pub fn compute(&self, ctx: &Context) -> LengthPercentage {
        match self {
            SpecifiedLP::Length(l) => LengthPercentage::px(l.to_px(ctx)),
            SpecifiedLP::Percentage(p) => LengthPercentage::percent(*p),
            SpecifiedLP::Calc(c) => {
                let v = c.eval(ctx, f64::from(ctx.viewport_width));
                LengthPercentage {
                    px: finite(v.px as f32),
                    fraction: finite(v.fraction as f32),
                }
            }
        }
    }

    /// The specified value serialized (CSSOM; math functions as a sum of
    /// terms sorted by unit when they reduce to one, CSS Values 4 §10.12).
    pub fn to_css(&self) -> String {
        match self {
            SpecifiedLP::Length(l) => format!("{}{}", css_number(l.value), l.unit.name()),
            SpecifiedLP::Percentage(p) => format!("{}%", css_number(*p)),
            SpecifiedLP::Calc(c) => calc_to_css(c),
        }
    }

    /// Whether the value is negative (best effort for calc).
    pub fn is_negative(&self) -> bool {
        match self {
            SpecifiedLP::Length(l) => l.value < 0.0,
            SpecifiedLP::Percentage(p) => *p < 0.0,
            SpecifiedLP::Calc(_) => false,
        }
    }
}

fn finite(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

/// A number as CSSOM serializes it (at most six decimals, no trailing
/// zeros, no `-0`).
pub fn css_number(v: f32) -> String {
    let v = f64::from(v);
    if !v.is_finite() {
        return "0".into();
    }
    let r = (v * 1e6).round() / 1e6;
    if r == 0.0 {
        return "0".into();
    }
    if r.fract() == 0.0 && r.abs() < 1e15 {
        return format!("{}", r as i64);
    }
    let s = format!("{r:.6}");
    s.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// Adds the terms of a math expression to `terms` (unit → factor),
/// multiplied by `k`; `false` when it is not a sum of plain terms.
fn calc_terms(n: &CalcNode, k: f64, terms: &mut Vec<(&'static str, f64)>) -> bool {
    let mut add = |unit: &'static str, v: f64| match terms.iter_mut().find(|t| t.0 == unit) {
        Some(t) => t.1 += v,
        None => terms.push((unit, v)),
    };
    match n {
        CalcNode::Number(v) => add("", k * f64::from(*v)),
        CalcNode::Percentage(v) => add("%", k * f64::from(*v)),
        CalcNode::Length(l) => add(l.unit.name(), k * f64::from(l.value)),
        CalcNode::Sum(items) => return items.iter().all(|i| calc_terms(i, k, terms)),
        CalcNode::Product(items) => {
            let mut factor = k;
            let mut dim = None;
            for i in items {
                match i {
                    CalcNode::Number(v) => factor *= f64::from(*v),
                    other if dim.is_none() => dim = Some(other),
                    _ => return false,
                }
            }
            return match dim {
                Some(d) => calc_terms(d, factor, terms),
                None => {
                    add("", factor);
                    true
                }
            };
        }
        _ => return false,
    }
    true
}

/// Serializes a math expression of `<length-percentage>` kind.
fn calc_to_css(n: &CalcNode) -> String {
    if n.has_anchor() {
        return crate::anchor::calc_to_css(n);
    }
    let mut terms = Vec::new();
    if calc_terms(n, 1.0, &mut terms) {
        // Numbers, then percentages, then dimensions by unit name.
        let order = |u: &str| match u {
            "" => (0, String::new()),
            "%" => (1, String::new()),
            u => (2, u.to_owned()),
        };
        terms.sort_by_key(|t| order(t.0));
        let mut out = String::from("calc(");
        for (i, (unit, v)) in terms.iter().enumerate() {
            let v = *v as f32;
            if i == 0 {
                out.push_str(&css_number(v));
            } else if v < 0.0 {
                out.push_str(" - ");
                out.push_str(&css_number(-v));
            } else {
                out.push_str(" + ");
                out.push_str(&css_number(v));
            }
            out.push_str(unit);
        }
        out.push(')');
        return out;
    }
    fn tree(n: &CalcNode) -> String {
        match n {
            CalcNode::Number(v) => css_number(*v),
            CalcNode::Percentage(v) => format!("{}%", css_number(*v)),
            CalcNode::Length(l) => format!("{}{}", css_number(l.value), l.unit.name()),
            CalcNode::Angle(v) => format!("{}deg", css_number(*v)),
            CalcNode::Sum(items) => format!(
                "({})",
                items.iter().map(tree).collect::<Vec<_>>().join(" + ")
            ),
            CalcNode::Product(items) => items.iter().map(tree).collect::<Vec<_>>().join(" * "),
            CalcNode::Invert(i) => format!("1 / {}", tree(i)),
            CalcNode::Min(items) => format!(
                "min({})",
                items.iter().map(tree).collect::<Vec<_>>().join(", ")
            ),
            CalcNode::Max(items) => format!(
                "max({})",
                items.iter().map(tree).collect::<Vec<_>>().join(", ")
            ),
            CalcNode::Clamp(items) => format!(
                "clamp({})",
                items.iter().map(tree).collect::<Vec<_>>().join(", ")
            ),
            CalcNode::Anchor(a) => a.to_css(),
        }
    }
    match n {
        CalcNode::Min(_) | CalcNode::Max(_) | CalcNode::Clamp(_) => tree(n),
        _ => format!("calc({})", tree(n)),
    }
}

/// Whether a `0`/unitless number may stand for a length (quirks aside, only zero).
fn zero_length(n: f32) -> Option<Length> {
    (n == 0.0).then_some(Length {
        value: 0.0,
        unit: LengthUnit::Px,
    })
}

/// Parses `<length>` (no percentages).
pub fn parse_length(input: &mut Input<'_>) -> Option<SpecifiedLP> {
    input.try_parse(|i| match i.next()? {
        ComponentValue::Token(Token::Dimension(n, unit), _) => Some(SpecifiedLP::Length(Length {
            value: n.f32(),
            unit: LengthUnit::from_name(unit)?,
        })),
        ComponentValue::Token(Token::Number(n), _) => zero_length(n.f32()).map(SpecifiedLP::Length),
        ComponentValue::Function(f) if is_math_function(&f.name) => {
            let c = parse_math_function(f)?;
            (c.kind()? == CalcKind::Length).then(|| SpecifiedLP::Calc(Box::new(c)))
        }
        _ => None,
    })
}

/// Parses `<length-percentage>`.
pub fn parse_length_percentage(input: &mut Input<'_>) -> Option<SpecifiedLP> {
    parse_length_percentage_in(input, AnchorMode::NONE)
}

/// Parses `<length-percentage>`, with the anchor functions `mode` allows.
pub fn parse_length_percentage_in(input: &mut Input<'_>, mode: AnchorMode) -> Option<SpecifiedLP> {
    input.try_parse(|i| match i.next()? {
        ComponentValue::Token(Token::Dimension(n, unit), _) => Some(SpecifiedLP::Length(Length {
            value: n.f32(),
            unit: LengthUnit::from_name(unit)?,
        })),
        ComponentValue::Token(Token::Percentage(n), _) => Some(SpecifiedLP::Percentage(n.f32())),
        ComponentValue::Token(Token::Number(n), _) => zero_length(n.f32()).map(SpecifiedLP::Length),
        ComponentValue::Function(f) if is_math_function(&f.name) || mode.allows(&f.name) => {
            let c = parse_math_function_in(f, mode)?;
            matches!(
                c.kind()?,
                CalcKind::Length | CalcKind::Percentage | CalcKind::LengthPercentage
            )
            .then(|| SpecifiedLP::Calc(Box::new(c)))
        }
        _ => None,
    })
}

/// Parses a non-negative `<length-percentage>`.
pub fn parse_non_negative_lp(input: &mut Input<'_>) -> Option<SpecifiedLP> {
    input.try_parse(|i| parse_length_percentage(i).filter(|v| !v.is_negative()))
}

/// [`parse_non_negative_lp`] with the anchor functions `mode` allows.
pub fn parse_non_negative_lp_in(input: &mut Input<'_>, mode: AnchorMode) -> Option<SpecifiedLP> {
    input.try_parse(|i| parse_length_percentage_in(i, mode).filter(|v| !v.is_negative()))
}

/// Parses `<number>` (including math functions that resolve to a number).
pub fn parse_number(input: &mut Input<'_>) -> Option<f32> {
    input.try_parse(|i| match i.next()? {
        ComponentValue::Token(Token::Number(n), _) => Some(n.f32()),
        ComponentValue::Function(f) if is_math_function(&f.name) => {
            let c = parse_math_function(f)?;
            (c.kind()? == CalcKind::Number && c.is_context_free())
                .then(|| c.eval(&Context::default(), 0.0).number as f32)
        }
        _ => None,
    })
}

/// Parses `<integer>`.
pub fn parse_integer(input: &mut Input<'_>) -> Option<i32> {
    input.try_parse(|i| match i.next()? {
        ComponentValue::Token(Token::Number(n), _) => n.int(),
        ComponentValue::Function(f) if is_math_function(&f.name) => {
            let c = parse_math_function(f)?;
            (c.kind()? == CalcKind::Number && c.is_context_free()).then(|| {
                let v = c.eval(&Context::default(), 0.0).number.round();
                v.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
            })
        }
        _ => None,
    })
}

/// A specified `<integer>`: a value, or a math function that resolves
/// only at computed-value time (lengths inside `sign()` and the like),
/// kept as written (CSS Values 4 §10.9: rounded to the nearest integer,
/// then clamped to the property's range, when computed).
#[derive(Debug, Clone, PartialEq)]
pub enum SpecifiedInteger {
    /// An integer (or a math function that resolved at parse time).
    Value(i32),
    /// A math function of type number with lengths.
    Calc(Box<crate::color::calc::Node>),
}

impl SpecifiedInteger {
    /// The computed integer.
    pub fn compute(&self, ctx: &Context) -> i32 {
        match self {
            SpecifiedInteger::Value(v) => *v,
            SpecifiedInteger::Calc(c) => {
                let v = c.eval_in(&[], ctx);
                if v.is_nan() {
                    return 0;
                }
                v.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
            }
        }
    }
}

/// Parses `<integer>`, keeping math functions with lengths
/// (`pow(2, sign(1em - 18px))`) for computed-value time. Range checks
/// are for [`SpecifiedInteger::Value`] only.
pub fn parse_specified_integer(input: &mut Input<'_>) -> Option<SpecifiedInteger> {
    if let Some(v) = parse_integer(input) {
        return Some(SpecifiedInteger::Value(v));
    }
    input.try_parse(|i| match i.next()? {
        ComponentValue::Function(f) if crate::color::calc::is_math_function(&f.name) => {
            let (node, ty) = crate::color::calc::parse(f, &[])?;
            (ty == crate::color::calc::CalcType::Number && node.has_lengths())
                .then(|| SpecifiedInteger::Calc(Box::new(node)))
        }
        _ => None,
    })
}

/// Parses `<percentage>` and returns the percentage (`50%` → 50.0).
pub fn parse_percentage(input: &mut Input<'_>) -> Option<f32> {
    input.try_parse(|i| match i.next()? {
        ComponentValue::Token(Token::Percentage(n), _) => Some(n.f32()),
        ComponentValue::Function(f) if is_math_function(&f.name) => {
            let c = parse_math_function(f)?;
            (c.kind()? == CalcKind::Percentage && c.is_context_free())
                .then(|| (c.eval(&Context::default(), 0.0).fraction * 100.0) as f32)
        }
        _ => None,
    })
}

/// Parses `<time>` in seconds.
pub fn parse_time(input: &mut Input<'_>) -> Option<f64> {
    let seconds = |n: f64, unit: &str| {
        if unit.eq_ignore_ascii_case("s") {
            Some(n)
        } else {
            unit.eq_ignore_ascii_case("ms").then_some(n / 1000.0)
        }
    };
    // Math on times is that on angles, a second for a degree (what has
    // other units is no time).
    fn as_angles(values: &[ComponentValue], depth: u32) -> Option<Vec<ComponentValue>> {
        if depth > MAX_CALC_DEPTH {
            return None;
        }
        let mut out = values.to_vec();
        for v in &mut out {
            match v {
                ComponentValue::Token(Token::Dimension(n, unit), _) => {
                    if unit.eq_ignore_ascii_case("ms") {
                        n.value /= 1000.0;
                    } else if !unit.eq_ignore_ascii_case("s") {
                        return None;
                    }
                    *unit = "deg".into();
                }
                ComponentValue::Function(f) => f.arguments = as_angles(&f.arguments, depth + 1)?,
                ComponentValue::Block(b) => b.contents = as_angles(&b.contents, depth + 1)?,
                ComponentValue::Token(..) => {}
            }
        }
        Some(out)
    }
    input.try_parse(|i| match i.next()? {
        ComponentValue::Token(Token::Dimension(n, unit), _) => seconds(n.value, unit),
        ComponentValue::Function(f) if is_math_function(&f.name) => {
            let mut f = f.clone();
            f.arguments = as_angles(&f.arguments, 0)?;
            let c = parse_math_function(&f)?;
            (c.kind()? == CalcKind::Angle).then(|| c.eval(&Context::default(), 0.0).number)
        }
        _ => None,
    })
}

/// Parses `<angle>` in degrees (a unitless zero is accepted when `allow_zero`).
pub fn parse_angle(input: &mut Input<'_>, allow_zero: bool) -> Option<f32> {
    input.try_parse(|i| match i.next()? {
        ComponentValue::Token(Token::Dimension(n, unit), _) => angle_to_deg(n.f32(), unit),
        ComponentValue::Token(Token::Number(n), _) if allow_zero && n.value == 0.0 => Some(0.0),
        ComponentValue::Function(f) if is_math_function(&f.name) => {
            let c = parse_math_function(f)?;
            (c.kind()? == CalcKind::Angle && c.is_context_free())
                .then(|| c.eval(&Context::default(), 0.0).number as f32)
        }
        _ => None,
    })
}
