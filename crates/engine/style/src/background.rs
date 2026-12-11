//! Backgrounds, gradients, masks, box shadows, `cursor`, `image-rendering`
//! and `list-style-image`: specified values, parsing, URL resolution,
//! computation and serialization of computed values.
//!
//! - CSS Backgrounds 3: <https://www.w3.org/TR/css-backgrounds-3/>
//! - CSS Images 3/4 (gradients, `image-set()`): <https://www.w3.org/TR/css-images-4/>
//! - CSS Masking 1 (`mask-*`): <https://www.w3.org/TR/css-masking-1/>
//! - CSS UI 4 (`cursor`): <https://www.w3.org/TR/css-ui-4/#cursor>

use std::sync::Arc;

use rustomium_css_parser::{ComponentValue, Function, Token};
use rustomium_url::Url;

use crate::color::{AbsoluteColor, ResolveContext, SpecifiedColor, parse_color};
use crate::computed::{
    BackgroundAttachment, BackgroundRepeat, BackgroundSize, BoxArea, ColorInterpolation,
    ColorScheme, ComputedValues, CssImage, Cursor, Gradient, GradientItem, GradientKind,
    HueInterpolation, ImageLayers, ImageRendering, InterpolationSpace, LengthPercentage,
    LineDirection, MaskComposite, MaskMode, RadialShape, RadialSize, Rgba, Shadow,
};
use crate::input::{Input, split_commas};
use crate::properties::{
    DeclarationBlock, DeclaredValue, LonghandId, PropertyDeclaration, SpecifiedValue,
};
use crate::values::{
    Context, SpecifiedLP, parse_angle, parse_length, parse_length_percentage,
    parse_non_negative_lp, parse_number,
};

use LonghandId as L;

// ------------------------------------------------------------------ types

/// A specified `<image>`.
#[derive(Debug, Clone, PartialEq)]
pub enum SpecifiedImage {
    /// `url(…)` (or the chosen `image-set()` candidate), as written until
    /// resolved against the stylesheet's base URL.
    Url(Arc<str>),
    /// A gradient.
    Gradient(Box<SpecifiedGradient>),
}

/// A specified gradient.
#[derive(Debug, Clone, PartialEq)]
pub struct SpecifiedGradient {
    /// Geometry.
    pub kind: SpecifiedGradientKind,
    /// `repeating-*`.
    pub repeating: bool,
    /// Stops and hints.
    pub items: Vec<SpecifiedStop>,
    /// Explicit `in <space>`, if any.
    pub interpolation: Option<ColorInterpolation>,
}

/// Specified gradient geometry.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum SpecifiedGradientKind {
    Linear(LineDirection),
    Radial {
        shape: RadialShape,
        size: SpecifiedRadialSize,
        position: SpecifiedPosition,
    },
    Conic {
        from: f32,
        position: SpecifiedPosition,
    },
}

/// Specified radial gradient size.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum SpecifiedRadialSize {
    Extent(RadialSize),
    Circle(SpecifiedLP),
    Ellipse(SpecifiedLP, SpecifiedLP),
}

/// A stop position: a length-percentage, or an angle (conic gradients).
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum StopPosition {
    LP(SpecifiedLP),
    /// Degrees.
    Angle(f32),
}

/// A specified colour stop or hint.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum SpecifiedStop {
    Stop(SpecifiedColor, Option<StopPosition>),
    Hint(StopPosition),
}

/// One axis of a `<position>`: an offset from the start (`from_end` =
/// false) or end edge.
#[derive(Debug, Clone, PartialEq)]
pub struct PositionComponent {
    /// The offset.
    pub offset: SpecifiedLP,
    /// Measured from the right/bottom edge.
    pub from_end: bool,
}

impl PositionComponent {
    fn percent(p: f32) -> Self {
        PositionComponent {
            offset: SpecifiedLP::Percentage(p),
            from_end: false,
        }
    }

    pub(crate) fn compute(&self, ctx: &Context) -> LengthPercentage {
        let lp = self.offset.compute(ctx);
        if self.from_end {
            LengthPercentage {
                px: -lp.px,
                fraction: 1.0 - lp.fraction,
            }
        } else {
            lp
        }
    }
}

/// A specified `<position>` (horizontal, vertical).
pub type SpecifiedPosition = (PositionComponent, PositionComponent);

/// Specified `background-size` of one layer.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum SpecifiedSize {
    Cover,
    Contain,
    Explicit(Option<SpecifiedLP>, Option<SpecifiedLP>),
}

/// A specified `box-shadow`.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct SpecifiedShadow {
    pub offset_x: SpecifiedLP,
    pub offset_y: SpecifiedLP,
    pub blur: Option<SpecifiedLP>,
    pub spread: Option<SpecifiedLP>,
    pub color: Option<SpecifiedColor>,
    pub inset: bool,
}

/// A specified value of one of the properties of this module.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum BgValue {
    /// `background-image`, `mask-image`, `list-style-image` (one entry).
    Images(Vec<Option<SpecifiedImage>>),
    /// `background-position-x` / `-y`.
    Positions(Vec<PositionComponent>),
    /// `mask-position`.
    PositionPairs(Vec<SpecifiedPosition>),
    Sizes(Vec<SpecifiedSize>),
    Repeats(Vec<(BackgroundRepeat, BackgroundRepeat)>),
    Attachments(Vec<BackgroundAttachment>),
    Boxes(Vec<BoxArea>),
    MaskModes(Vec<MaskMode>),
    Composites(Vec<MaskComposite>),
    /// `box-shadow` (empty = `none`).
    Shadows(Vec<SpecifiedShadow>),
    Cursor(Cursor),
    ImageRendering(ImageRendering),
    /// `box-decoration-break`: `true` for `clone`.
    DecorationBreak(bool),
}

impl BgValue {
    fn images_mut(&mut self) -> Option<&mut Vec<Option<SpecifiedImage>>> {
        match self {
            BgValue::Images(v) => Some(v),
            _ => None,
        }
    }
}

// ------------------------------------------------------------------ parsing

fn kw<T: Copy>(input: &mut Input<'_>, table: &[(&str, T)]) -> Option<T> {
    input.try_parse(|i| {
        let id = i.ident()?;
        table
            .iter()
            .find(|(n, _)| id.eq_ignore_ascii_case(n))
            .map(|(_, v)| *v)
    })
}

/// Parses a comma-separated list of `item`s covering the whole input.
fn list<T>(
    value: &[ComponentValue],
    mut item: impl FnMut(&mut Input<'_>) -> Option<T>,
) -> Option<Vec<T>> {
    let mut out = Vec::new();
    for part in split_commas(value) {
        let mut i = Input::new(part);
        let v = item(&mut i)?;
        if !i.is_exhausted() {
            return None;
        }
        out.push(v);
    }
    Some(out)
}

/// Whether a function name is one of the gradient functions we support.
fn is_gradient_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    let n = n.strip_prefix("-webkit-").unwrap_or(&n);
    matches!(
        n,
        "linear-gradient"
            | "repeating-linear-gradient"
            | "radial-gradient"
            | "repeating-radial-gradient"
            | "conic-gradient"
            | "repeating-conic-gradient"
    )
}

/// Parses `url(…)` (either form) and returns the URL as written.
fn parse_url(input: &mut Input<'_>) -> Option<Arc<str>> {
    input.try_parse(|i| match i.next()? {
        ComponentValue::Token(Token::Url(u), _) => Some(Arc::from(&**u)),
        ComponentValue::Function(f) if f.name.eq_ignore_ascii_case("url") => {
            let mut a = Input::new(&f.arguments);
            let s = a.string()?;
            a.is_exhausted().then(|| Arc::from(s))
        }
        _ => None,
    })
}

/// Parses `<image>`: `url()`, gradients, `image-set()`.
pub fn parse_image(input: &mut Input<'_>) -> Option<SpecifiedImage> {
    if let Some(u) = parse_url(input) {
        return Some(SpecifiedImage::Url(u));
    }
    input.try_parse(|i| {
        let f = i.next()?.function()?;
        let name = f.name.to_ascii_lowercase();
        if name == "image-set" || name == "-webkit-image-set" {
            return parse_image_set(f);
        }
        if is_gradient_name(&name) {
            return parse_gradient(f).map(|g| SpecifiedImage::Gradient(Box::new(g)));
        }
        None
    })
}

/// `image-set()`: picks the candidate whose resolution is closest to 1x
/// (preferring ≥ 1x), ignoring unsupported `type()`s.
fn parse_image_set(f: &Function) -> Option<SpecifiedImage> {
    let mut best: Option<(f32, SpecifiedImage)> = None;
    for part in split_commas(&f.arguments) {
        let mut i = Input::new(part);
        let image = if let Some(s) = i.string() {
            SpecifiedImage::Url(Arc::from(s))
        } else {
            parse_image(&mut i)?
        };
        let mut res = 1.0f32;
        let mut supported = true;
        while !i.is_exhausted() {
            match i.next()? {
                ComponentValue::Token(Token::Dimension(n, unit), _) => {
                    res = match unit.to_ascii_lowercase().as_str() {
                        "x" | "dppx" => n.f32(),
                        "dpi" => n.f32() / 96.0,
                        "dpcm" => n.f32() * 2.54 / 96.0,
                        _ => return None,
                    };
                }
                ComponentValue::Function(t) if t.name.eq_ignore_ascii_case("type") => {
                    let ty = Input::new(&t.arguments).string()?.to_ascii_lowercase();
                    supported = matches!(
                        ty.as_str(),
                        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                    );
                }
                _ => return None,
            }
        }
        if !supported || res <= 0.0 {
            continue;
        }
        let score = |r: f32| if r >= 1.0 { r - 1.0 } else { 10.0 + (1.0 - r) };
        if best.as_ref().is_none_or(|(b, _)| score(res) < score(*b)) {
            best = Some((res, image));
        }
    }
    best.map(|(_, i)| i)
}

/// `none | <image>`.
fn parse_image_or_none(input: &mut Input<'_>) -> Option<Option<SpecifiedImage>> {
    if input.expect_ident("none") {
        return Some(None);
    }
    parse_image(input).map(Some)
}

// ----- <position>

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PosKw {
    Left,
    Right,
    Top,
    Bottom,
    Center,
}

#[derive(Debug, Clone)]
enum PosTok {
    Kw(PosKw),
    Lp(SpecifiedLP),
}

fn pos_tok(input: &mut Input<'_>) -> Option<PosTok> {
    if let Some(k) = kw(
        input,
        &[
            ("left", PosKw::Left),
            ("right", PosKw::Right),
            ("top", PosKw::Top),
            ("bottom", PosKw::Bottom),
            ("center", PosKw::Center),
        ],
    ) {
        return Some(PosTok::Kw(k));
    }
    parse_length_percentage(input).map(PosTok::Lp)
}

fn component(k: PosKw, offset: Option<SpecifiedLP>) -> PositionComponent {
    match k {
        PosKw::Center => PositionComponent::percent(50.0),
        PosKw::Left | PosKw::Top => PositionComponent {
            offset: offset.unwrap_or(SpecifiedLP::Percentage(0.0)),
            from_end: false,
        },
        PosKw::Right | PosKw::Bottom => match offset {
            Some(o) => PositionComponent {
                offset: o,
                from_end: true,
            },
            None => PositionComponent::percent(100.0),
        },
    }
}

fn is_h(k: PosKw) -> bool {
    matches!(k, PosKw::Left | PosKw::Right | PosKw::Center)
}

fn is_v(k: PosKw) -> bool {
    matches!(k, PosKw::Top | PosKw::Bottom | PosKw::Center)
}

fn interpret_position(toks: &[PosTok]) -> Option<SpecifiedPosition> {
    let lp = |l: &SpecifiedLP| PositionComponent {
        offset: l.clone(),
        from_end: false,
    };
    match toks {
        [PosTok::Lp(l)] => Some((lp(l), PositionComponent::percent(50.0))),
        [PosTok::Kw(k)] => Some(match k {
            PosKw::Top | PosKw::Bottom => (PositionComponent::percent(50.0), component(*k, None)),
            _ => (component(*k, None), PositionComponent::percent(50.0)),
        }),
        [a, b] => {
            let x = match a {
                PosTok::Lp(l) => Some(lp(l)),
                PosTok::Kw(k) if is_h(*k) => Some(component(*k, None)),
                _ => None,
            };
            let y = match b {
                PosTok::Lp(l) => Some(lp(l)),
                PosTok::Kw(k) if is_v(*k) => Some(component(*k, None)),
                _ => None,
            };
            if let (Some(x), Some(y)) = (x, y) {
                return Some((x, y));
            }
            // Two keywords in vertical-horizontal order.
            match (a, b) {
                (PosTok::Kw(v), PosTok::Kw(h)) if is_v(*v) && is_h(*h) => {
                    Some((component(*h, None), component(*v, None)))
                }
                _ => None,
            }
        }
        _ => {
            // Three or four values: keyword [offset] keyword [offset].
            let mut groups: Vec<(PosKw, Option<SpecifiedLP>)> = Vec::new();
            let mut it = toks.iter().peekable();
            while let Some(t) = it.next() {
                let PosTok::Kw(k) = t else { return None };
                let mut off = None;
                if let Some(PosTok::Lp(l)) = it.peek() {
                    if *k == PosKw::Center {
                        return None;
                    }
                    off = Some(l.clone());
                    it.next();
                }
                groups.push((*k, off));
            }
            let [(k1, o1), (k2, o2)] = <[_; 2]>::try_from(groups).ok()?;
            let (h, v) = match k1 {
                PosKw::Left | PosKw::Right if is_v(k2) => ((k1, o1), (k2, o2)),
                PosKw::Top | PosKw::Bottom if is_h(k2) => ((k2, o2), (k1, o1)),
                PosKw::Center if matches!(k2, PosKw::Left | PosKw::Right) => ((k2, o2), (k1, o1)),
                PosKw::Center if matches!(k2, PosKw::Top | PosKw::Bottom) => ((k1, o1), (k2, o2)),
                _ => return None,
            };
            Some((component(h.0, h.1), component(v.0, v.1)))
        }
    }
}

/// Parses `<bg-position>` (1–4 values; 3-value forms when `three`).
pub fn parse_position(input: &mut Input<'_>, three: bool) -> Option<SpecifiedPosition> {
    input.try_parse(|i| {
        let start = i.position();
        let mut toks = Vec::new();
        let mut positions = vec![start];
        while toks.len() < 4 {
            match i.try_parse(pos_tok) {
                Some(t) => {
                    toks.push(t);
                    positions.push(i.position());
                }
                None => break,
            }
        }
        // Longest interpretation first.
        for n in (1..=toks.len()).rev() {
            if n == 3 && !three {
                continue;
            }
            if let Some(p) = interpret_position(&toks[..n]) {
                i.reset(positions[n]);
                return Some(p);
            }
        }
        None
    })
}

/// `background-position-x`: `center | [left|right]? <lp>? `.
fn parse_position_axis(input: &mut Input<'_>, horizontal: bool) -> Option<PositionComponent> {
    let (start, end) = if horizontal {
        ("left", "right")
    } else {
        ("top", "bottom")
    };
    if input.expect_ident("center") {
        return Some(PositionComponent::percent(50.0));
    }
    let side = kw(
        input,
        &[
            (start, false),
            (end, true),
            (if horizontal { "x-start" } else { "y-start" }, false),
            (if horizontal { "x-end" } else { "y-end" }, true),
        ],
    );
    let off = input.try_parse(parse_length_percentage);
    match (side, off) {
        (None, None) => None,
        (None, Some(o)) => Some(PositionComponent {
            offset: o,
            from_end: false,
        }),
        (Some(e), o) => Some(component(if e { PosKw::Right } else { PosKw::Left }, o)),
    }
}

// ----- size / repeat / boxes

fn parse_size(input: &mut Input<'_>) -> Option<SpecifiedSize> {
    if input.expect_ident("cover") {
        return Some(SpecifiedSize::Cover);
    }
    if input.expect_ident("contain") {
        return Some(SpecifiedSize::Contain);
    }
    let one = |i: &mut Input<'_>| -> Option<Option<SpecifiedLP>> {
        if i.expect_ident("auto") {
            Some(None)
        } else {
            parse_non_negative_lp(i).map(Some)
        }
    };
    let w = input.try_parse(one)?;
    let h = input.try_parse(one).unwrap_or(None);
    Some(SpecifiedSize::Explicit(w, h))
}

fn parse_repeat(input: &mut Input<'_>) -> Option<(BackgroundRepeat, BackgroundRepeat)> {
    use BackgroundRepeat as R;
    if input.expect_ident("repeat-x") {
        return Some((R::Repeat, R::NoRepeat));
    }
    if input.expect_ident("repeat-y") {
        return Some((R::NoRepeat, R::Repeat));
    }
    let table = [
        ("repeat", R::Repeat),
        ("space", R::Space),
        ("round", R::Round),
        ("no-repeat", R::NoRepeat),
    ];
    let a = kw(input, &table)?;
    let b = kw(input, &table).unwrap_or(a);
    Some((a, b))
}

fn parse_attachment(input: &mut Input<'_>) -> Option<BackgroundAttachment> {
    kw(
        input,
        &[
            ("scroll", BackgroundAttachment::Scroll),
            ("fixed", BackgroundAttachment::Fixed),
            ("local", BackgroundAttachment::Local),
        ],
    )
}

/// `<visual-box>` (plus `text` for `background-clip`).
fn parse_box(input: &mut Input<'_>, text: bool) -> Option<BoxArea> {
    let b = kw(
        input,
        &[
            ("border-box", BoxArea::BorderBox),
            ("padding-box", BoxArea::PaddingBox),
            ("content-box", BoxArea::ContentBox),
            ("text", BoxArea::Text),
            ("border-area", BoxArea::BorderArea),
        ],
    )?;
    (text || !matches!(b, BoxArea::Text | BoxArea::BorderArea)).then_some(b)
}

/// `<geometry-box>` (`mask-origin`/`mask-clip`; SVG boxes map to border-box).
fn parse_geometry_box(input: &mut Input<'_>, no_clip: bool) -> Option<BoxArea> {
    let b = kw(
        input,
        &[
            ("border-box", BoxArea::BorderBox),
            ("padding-box", BoxArea::PaddingBox),
            ("content-box", BoxArea::ContentBox),
            ("margin-box", BoxArea::BorderBox),
            ("fill-box", BoxArea::BorderBox),
            ("stroke-box", BoxArea::BorderBox),
            ("view-box", BoxArea::BorderBox),
            ("no-clip", BoxArea::NoClip),
        ],
    )?;
    (no_clip || b != BoxArea::NoClip).then_some(b)
}

fn parse_mask_mode(input: &mut Input<'_>) -> Option<MaskMode> {
    kw(
        input,
        &[
            ("match-source", MaskMode::MatchSource),
            ("alpha", MaskMode::Alpha),
            ("luminance", MaskMode::Luminance),
        ],
    )
}

fn parse_composite(input: &mut Input<'_>) -> Option<MaskComposite> {
    kw(
        input,
        &[
            ("add", MaskComposite::Add),
            ("subtract", MaskComposite::Subtract),
            ("intersect", MaskComposite::Intersect),
            ("exclude", MaskComposite::Exclude),
        ],
    )
}

/// `-webkit-mask-composite` keywords (Porter-Duff names).
fn parse_webkit_composite(input: &mut Input<'_>) -> Option<MaskComposite> {
    parse_composite(input).or_else(|| {
        kw(
            input,
            &[
                ("source-over", MaskComposite::Add),
                ("source-in", MaskComposite::Intersect),
                ("source-out", MaskComposite::Subtract),
                ("destination-in", MaskComposite::Intersect),
                ("destination-out", MaskComposite::Subtract),
                ("xor", MaskComposite::Exclude),
            ],
        )
    })
}

// ----- shadows

fn parse_shadow(input: &mut Input<'_>) -> Option<SpecifiedShadow> {
    let mut color = None;
    let mut inset = false;
    let mut lengths: Option<Vec<SpecifiedLP>> = None;
    for _ in 0..3 {
        if !inset && input.expect_ident("inset") {
            inset = true;
            continue;
        }
        if color.is_none()
            && let Some(c) = input.try_parse(parse_color)
        {
            color = Some(c);
            continue;
        }
        if lengths.is_none() {
            let mut ls = Vec::new();
            while ls.len() < 4 {
                match input.try_parse(parse_length) {
                    Some(l) => ls.push(l),
                    None => break,
                }
            }
            if ls.len() >= 2 {
                if ls.get(2).is_some_and(SpecifiedLP::is_negative) {
                    return None;
                }
                lengths = Some(ls);
                continue;
            }
            if !ls.is_empty() {
                return None;
            }
        }
        break;
    }
    let mut ls = lengths?.into_iter();
    Some(SpecifiedShadow {
        offset_x: ls.next()?,
        offset_y: ls.next()?,
        blur: ls.next(),
        spread: ls.next(),
        color,
        inset,
    })
}

// ----- cursor / image-rendering

fn parse_cursor(value: &[ComponentValue]) -> Option<Cursor> {
    let parts = split_commas(value);
    let (last, images) = parts.split_last()?;
    for part in images {
        let mut i = Input::new(part);
        parse_image(&mut i)?;
        // Optional hotspot.
        if i.try_parse(parse_number).is_some() {
            parse_number(&mut i)?;
        }
        if !i.is_exhausted() {
            return None;
        }
    }
    let mut i = Input::new(last);
    let name = i.ident()?.to_ascii_lowercase();
    if !i.is_exhausted() {
        return None;
    }
    use Cursor as C;
    Some(match name.as_str() {
        "auto" => C::Auto,
        "default" => C::Default,
        "none" => C::None,
        "context-menu" => C::ContextMenu,
        "help" => C::Help,
        "pointer" | "hand" => C::Pointer,
        "progress" => C::Progress,
        "wait" => C::Wait,
        "cell" => C::Cell,
        "crosshair" => C::Crosshair,
        "text" => C::Text,
        "vertical-text" => C::VerticalText,
        "alias" => C::Alias,
        "copy" => C::Copy,
        "move" => C::Move,
        "no-drop" => C::NoDrop,
        "not-allowed" => C::NotAllowed,
        "grab" | "-webkit-grab" | "-moz-grab" => C::Grab,
        "grabbing" | "-webkit-grabbing" | "-moz-grabbing" => C::Grabbing,
        "e-resize" => C::EResize,
        "n-resize" => C::NResize,
        "ne-resize" => C::NeResize,
        "nw-resize" => C::NwResize,
        "s-resize" => C::SResize,
        "se-resize" => C::SeResize,
        "sw-resize" => C::SwResize,
        "w-resize" => C::WResize,
        "ew-resize" => C::EwResize,
        "ns-resize" => C::NsResize,
        "nesw-resize" => C::NeswResize,
        "nwse-resize" => C::NwseResize,
        "col-resize" => C::ColResize,
        "row-resize" => C::RowResize,
        "all-scroll" => C::AllScroll,
        "zoom-in" | "-webkit-zoom-in" => C::ZoomIn,
        "zoom-out" | "-webkit-zoom-out" => C::ZoomOut,
        _ => return None,
    })
}

fn parse_image_rendering(input: &mut Input<'_>) -> Option<ImageRendering> {
    kw(
        input,
        &[
            ("auto", ImageRendering::Auto),
            ("smooth", ImageRendering::Smooth),
            ("high-quality", ImageRendering::Smooth),
            ("optimizequality", ImageRendering::Smooth),
            ("crisp-edges", ImageRendering::CrispEdges),
            ("-moz-crisp-edges", ImageRendering::CrispEdges),
            ("-webkit-optimize-contrast", ImageRendering::CrispEdges),
            ("optimizespeed", ImageRendering::CrispEdges),
            ("pixelated", ImageRendering::Pixelated),
        ],
    )
}

// ----- gradients

fn parse_interpolation(input: &mut Input<'_>) -> Option<ColorInterpolation> {
    input.try_parse(|i| {
        if !i.expect_ident("in") {
            return None;
        }
        use InterpolationSpace as S;
        let space = kw(
            i,
            &[
                ("srgb", S::Srgb),
                ("srgb-linear", S::SrgbLinear),
                ("display-p3", S::OtherRgb),
                ("a98-rgb", S::OtherRgb),
                ("prophoto-rgb", S::OtherRgb),
                ("rec2020", S::OtherRgb),
                ("lab", S::Lab),
                ("oklab", S::Oklab),
                ("xyz", S::Xyz),
                ("xyz-d50", S::XyzD50),
                ("xyz-d65", S::Xyz),
                ("hsl", S::Hsl),
                ("hwb", S::Hwb),
                ("lch", S::Lch),
                ("oklch", S::Oklch),
            ],
        )?;
        let polar = matches!(space, S::Hsl | S::Hwb | S::Lch | S::Oklch);
        let mut hue = HueInterpolation::Shorter;
        if polar
            && let Some(h) = i.try_parse(|i| {
                let h = kw(
                    i,
                    &[
                        ("shorter", HueInterpolation::Shorter),
                        ("longer", HueInterpolation::Longer),
                        ("increasing", HueInterpolation::Increasing),
                        ("decreasing", HueInterpolation::Decreasing),
                    ],
                )?;
                i.expect_ident("hue").then_some(h)
            })
        {
            hue = h;
        }
        Some(ColorInterpolation { space, hue })
    })
}

fn parse_side_or_corner(input: &mut Input<'_>) -> Option<LineDirection> {
    let side = |i: &mut Input<'_>| {
        kw(
            i,
            &[
                ("left", PosKw::Left),
                ("right", PosKw::Right),
                ("top", PosKw::Top),
                ("bottom", PosKw::Bottom),
            ],
        )
    };
    let a = side(input)?;
    let b = input.try_parse(|i| {
        let b = side(i)?;
        (is_h(a) != is_h(b)).then_some(b)
    });
    Some(match (a, b) {
        (PosKw::Top, None) => LineDirection::Angle(0.0),
        (PosKw::Right, None) => LineDirection::Angle(90.0),
        (PosKw::Bottom, None) => LineDirection::Angle(180.0),
        (PosKw::Left, None) => LineDirection::Angle(270.0),
        (a, Some(b)) => {
            let (h, v) = if is_h(a) { (a, b) } else { (b, a) };
            LineDirection::Corner {
                right: h == PosKw::Right,
                bottom: v == PosKw::Bottom,
            }
        }
        _ => return None,
    })
}

fn parse_stop_position(input: &mut Input<'_>, angular: bool) -> Option<StopPosition> {
    if angular {
        if let Some(a) = parse_angle(input, true) {
            return Some(StopPosition::Angle(a));
        }
        return input.try_parse(|i| match parse_length_percentage(i)? {
            p @ SpecifiedLP::Percentage(_) => Some(StopPosition::LP(p)),
            SpecifiedLP::Length(l) if l.value == 0.0 => Some(StopPosition::Angle(0.0)),
            _ => None,
        });
    }
    parse_length_percentage(input).map(StopPosition::LP)
}

/// `<color-stop-list>` / `<angular-color-stop-list>` (comma-separated parts).
fn parse_stops(parts: &[&[ComponentValue]], angular: bool) -> Option<Vec<SpecifiedStop>> {
    let mut items = Vec::new();
    for part in parts {
        let mut i = Input::new(part);
        let pos1 = i.try_parse(|i| parse_stop_position(i, angular));
        let color = i.try_parse(parse_color);
        let Some(color) = color else {
            // A transition hint: a lone position.
            let p = pos1?;
            if !i.is_exhausted() || !matches!(items.last(), Some(SpecifiedStop::Stop(..))) {
                return None;
            }
            items.push(SpecifiedStop::Hint(p));
            continue;
        };
        let mut positions: Vec<StopPosition> = pos1.into_iter().collect();
        while positions.len() < 2 {
            match i.try_parse(|i| parse_stop_position(i, angular)) {
                Some(p) => positions.push(p),
                None => break,
            }
        }
        if !i.is_exhausted() {
            return None;
        }
        let mut ps = positions.into_iter();
        let first = ps.next();
        items.push(SpecifiedStop::Stop(color.clone(), first));
        if let Some(second) = ps.next() {
            items.push(SpecifiedStop::Stop(color, Some(second)));
        }
    }
    let stops = items
        .iter()
        .filter(|s| matches!(s, SpecifiedStop::Stop(..)))
        .count();
    if stops == 0 || matches!(items.last(), Some(SpecifiedStop::Hint(_))) {
        return None;
    }
    Some(items)
}

/// Parses a gradient function.
pub fn parse_gradient(f: &Function) -> Option<SpecifiedGradient> {
    let lower = f.name.to_ascii_lowercase();
    let (webkit, name) = match lower.strip_prefix("-webkit-") {
        Some(rest) => (true, rest),
        None => (false, lower.as_str()),
    };
    let (repeating, base) = match name.strip_prefix("repeating-") {
        Some(rest) => (true, rest),
        None => (false, name),
    };
    let parts = split_commas(&f.arguments);
    let (first, rest) = parts.split_first()?;
    let mut prelude = Input::new(first);
    let mut interpolation = None;
    let kind = match base {
        "linear-gradient" => {
            let mut dir = None;
            for _ in 0..2 {
                if interpolation.is_none()
                    && let Some(m) = parse_interpolation(&mut prelude)
                {
                    interpolation = Some(m);
                    continue;
                }
                if dir.is_none() {
                    if webkit {
                        // Legacy syntax: the side the gradient starts from;
                        // angles are counter-clockwise from east.
                        if let Some(a) = parse_angle(&mut prelude, true) {
                            dir = Some(LineDirection::Angle(90.0 - a));
                            continue;
                        }
                        if let Some(d) = prelude.try_parse(parse_side_or_corner) {
                            dir = Some(match d {
                                LineDirection::Angle(a) => LineDirection::Angle(a + 180.0),
                                LineDirection::Corner { right, bottom } => LineDirection::Corner {
                                    right: !right,
                                    bottom: !bottom,
                                },
                            });
                            continue;
                        }
                    } else {
                        if let Some(a) = parse_angle(&mut prelude, true) {
                            dir = Some(LineDirection::Angle(a));
                            continue;
                        }
                        if prelude.try_parse(|i| {
                            if !i.expect_ident("to") {
                                return None;
                            }
                            dir = Some(parse_side_or_corner(i)?);
                            Some(())
                        }) == Some(())
                        {
                            continue;
                        }
                    }
                }
                break;
            }
            SpecifiedGradientKind::Linear(dir.unwrap_or(LineDirection::Angle(180.0)))
        }
        "radial-gradient" => {
            let mut shape = None;
            let mut size: Option<SpecifiedRadialSize> = None;
            let mut position = None;
            for _ in 0..4 {
                if interpolation.is_none()
                    && let Some(m) = parse_interpolation(&mut prelude)
                {
                    interpolation = Some(m);
                    continue;
                }
                if position.is_none()
                    && prelude
                        .try_parse(|i| {
                            if !i.expect_ident("at") {
                                return None;
                            }
                            position = Some(parse_position(i, false)?);
                            Some(())
                        })
                        .is_some()
                {
                    continue;
                }
                if position.is_some() {
                    // Shape and size come before `at`.
                    if interpolation.is_none() {
                        continue;
                    }
                    break;
                }
                if shape.is_none()
                    && let Some(s) = kw(
                        &mut prelude,
                        &[
                            ("circle", RadialShape::Circle),
                            ("ellipse", RadialShape::Ellipse),
                        ],
                    )
                {
                    shape = Some(s);
                    continue;
                }
                if size.is_none() {
                    if let Some(e) = kw(
                        &mut prelude,
                        &[
                            ("closest-side", RadialSize::ClosestSide),
                            ("farthest-side", RadialSize::FarthestSide),
                            ("closest-corner", RadialSize::ClosestCorner),
                            ("farthest-corner", RadialSize::FarthestCorner),
                            ("contain", RadialSize::ClosestSide),
                            ("cover", RadialSize::FarthestCorner),
                        ],
                    ) {
                        size = Some(SpecifiedRadialSize::Extent(e));
                        continue;
                    }
                    if let Some(a) = prelude.try_parse(parse_non_negative_lp) {
                        size = Some(match prelude.try_parse(parse_non_negative_lp) {
                            Some(b) => SpecifiedRadialSize::Ellipse(a, b),
                            None => SpecifiedRadialSize::Circle(a),
                        });
                        continue;
                    }
                }
                break;
            }
            let shape = match (shape, &size) {
                (Some(RadialShape::Circle), Some(SpecifiedRadialSize::Ellipse(..))) => {
                    return None;
                }
                (
                    Some(RadialShape::Circle),
                    Some(SpecifiedRadialSize::Circle(SpecifiedLP::Percentage(_))),
                ) => {
                    return None;
                }
                (Some(RadialShape::Ellipse), Some(SpecifiedRadialSize::Circle(_))) => {
                    return None;
                }
                (None, Some(SpecifiedRadialSize::Circle(l))) => {
                    if matches!(l, SpecifiedLP::Percentage(_)) {
                        return None;
                    }
                    RadialShape::Circle
                }
                (Some(s), _) => s,
                (None, _) => RadialShape::Ellipse,
            };
            SpecifiedGradientKind::Radial {
                shape,
                size: size.unwrap_or(SpecifiedRadialSize::Extent(RadialSize::FarthestCorner)),
                position: position.unwrap_or((
                    PositionComponent::percent(50.0),
                    PositionComponent::percent(50.0),
                )),
            }
        }
        "conic-gradient" if !webkit => {
            let mut from = None;
            let mut position = None;
            for _ in 0..3 {
                if interpolation.is_none()
                    && let Some(m) = parse_interpolation(&mut prelude)
                {
                    interpolation = Some(m);
                    continue;
                }
                if from.is_none()
                    && position.is_none()
                    && let Some(a) = prelude.try_parse(|i| {
                        if !i.expect_ident("from") {
                            return None;
                        }
                        parse_angle(i, true)
                    })
                {
                    from = Some(a);
                    continue;
                }
                if position.is_none()
                    && let Some(p) = prelude.try_parse(|i| {
                        if !i.expect_ident("at") {
                            return None;
                        }
                        parse_position(i, false)
                    })
                {
                    position = Some(p);
                    continue;
                }
                break;
            }
            SpecifiedGradientKind::Conic {
                from: from.unwrap_or(0.0),
                position: position.unwrap_or((
                    PositionComponent::percent(50.0),
                    PositionComponent::percent(50.0),
                )),
            }
        }
        _ => return None,
    };
    let used_prelude = prelude.position() > 0;
    let stop_parts: Vec<&[ComponentValue]> = if used_prelude {
        if !prelude.is_exhausted() {
            return None;
        }
        rest.to_vec()
    } else {
        parts.clone()
    };
    let angular = matches!(kind, SpecifiedGradientKind::Conic { .. });
    let items = parse_stops(&stop_parts, angular)?;
    Some(SpecifiedGradient {
        kind,
        repeating,
        items,
        interpolation,
    })
}

// ----- longhands and shorthands

/// Parses a longhand of this module (the whole value).
pub(crate) fn parse_longhand(id: LonghandId, value: &[ComponentValue]) -> Option<BgValue> {
    let mut whole = Input::new(value);
    let v = match id {
        L::BackgroundImage | L::MaskImage => BgValue::Images(list(value, parse_image_or_none)?),
        L::ListStyleImage => {
            let v = parse_image_or_none(&mut whole)?;
            if !whole.is_exhausted() {
                return None;
            }
            BgValue::Images(vec![v])
        }
        L::BackgroundPositionX => {
            BgValue::Positions(list(value, |i| parse_position_axis(i, true))?)
        }
        L::BackgroundPositionY => {
            BgValue::Positions(list(value, |i| parse_position_axis(i, false))?)
        }
        L::MaskPosition => BgValue::PositionPairs(list(value, |i| parse_position(i, true))?),
        L::BackgroundSize | L::MaskSize => BgValue::Sizes(list(value, parse_size)?),
        L::BackgroundRepeat | L::MaskRepeat => BgValue::Repeats(list(value, parse_repeat)?),
        L::BackgroundAttachment => BgValue::Attachments(list(value, parse_attachment)?),
        L::BackgroundOrigin => BgValue::Boxes(list(value, |i| parse_box(i, false))?),
        L::BackgroundClip => BgValue::Boxes(list(value, |i| parse_box(i, true))?),
        L::MaskOrigin => BgValue::Boxes(list(value, |i| parse_geometry_box(i, false))?),
        L::MaskClip => BgValue::Boxes(list(value, |i| parse_geometry_box(i, true))?),
        L::MaskMode => BgValue::MaskModes(list(value, parse_mask_mode)?),
        L::MaskComposite => BgValue::Composites(list(value, parse_webkit_composite)?),
        L::BoxShadow | L::TextShadow => {
            if whole.expect_ident("none") {
                if !whole.is_exhausted() {
                    return None;
                }
                BgValue::Shadows(Vec::new())
            } else {
                let shadows = list(value, parse_shadow)?;
                // `text-shadow` takes no spread and no `inset`.
                if id == L::TextShadow && shadows.iter().any(|s| s.inset || s.spread.is_some()) {
                    return None;
                }
                BgValue::Shadows(shadows)
            }
        }
        L::Cursor => BgValue::Cursor(parse_cursor(value)?),
        L::BoxDecorationBreak => {
            let v = kw(&mut whole, &[("slice", false), ("clone", true)])?;
            if !whole.is_exhausted() {
                return None;
            }
            BgValue::DecorationBreak(v)
        }
        L::ImageRendering => {
            let v = parse_image_rendering(&mut whole)?;
            if !whole.is_exhausted() {
                return None;
            }
            BgValue::ImageRendering(v)
        }
        _ => return None,
    };
    Some(v)
}

type Parsed = Vec<(LonghandId, SpecifiedValue)>;

fn bg(v: BgValue) -> SpecifiedValue {
    SpecifiedValue::Background(Box::new(v))
}

/// The longhands of the `background` shorthand.
pub(crate) const BACKGROUND_LONGHANDS: [LonghandId; 9] = [
    L::BackgroundImage,
    L::BackgroundPositionX,
    L::BackgroundPositionY,
    L::BackgroundSize,
    L::BackgroundRepeat,
    L::BackgroundAttachment,
    L::BackgroundOrigin,
    L::BackgroundClip,
    L::BackgroundColor,
];

/// The longhands of the `mask` shorthand.
pub(crate) const MASK_LONGHANDS: [LonghandId; 8] = [
    L::MaskImage,
    L::MaskPosition,
    L::MaskSize,
    L::MaskRepeat,
    L::MaskOrigin,
    L::MaskClip,
    L::MaskComposite,
    L::MaskMode,
];

/// `background-position` → `-x` / `-y`.
pub(crate) fn parse_background_position(value: &[ComponentValue]) -> Option<Parsed> {
    let pairs = list(value, |i| parse_position(i, true))?;
    let (xs, ys): (Vec<_>, Vec<_>) = pairs.into_iter().unzip();
    Some(vec![
        (L::BackgroundPositionX, bg(BgValue::Positions(xs))),
        (L::BackgroundPositionY, bg(BgValue::Positions(ys))),
    ])
}

/// The `background` shorthand (CSS Backgrounds 3 §3.10).
pub(crate) fn parse_background(value: &[ComponentValue]) -> Option<Parsed> {
    let layers = split_commas(value);
    let n = layers.len();
    let mut images = Vec::new();
    let mut xs = Vec::new();
    let mut ys = Vec::new();
    let mut sizes = Vec::new();
    let mut repeats = Vec::new();
    let mut attachments = Vec::new();
    let mut origins = Vec::new();
    let mut clips = Vec::new();
    let mut color = None;
    for (index, layer) in layers.iter().enumerate() {
        let last = index + 1 == n;
        let mut i = Input::new(layer);
        let mut image = None;
        let mut position = None;
        let mut size = None;
        let mut repeat = None;
        let mut attachment = None;
        let mut boxes: Vec<BoxArea> = Vec::new();
        let mut layer_color = None;
        let mut any = false;
        while !i.is_exhausted() {
            any = true;
            if image.is_none()
                && let Some(img) = i.try_parse(parse_image_or_none)
            {
                image = Some(img);
                continue;
            }
            if position.is_none()
                && let Some(p) = i.try_parse(|i| parse_position(i, true))
            {
                position = Some(p);
                if i.delim('/') {
                    size = Some(parse_size(&mut i)?);
                }
                continue;
            }
            if repeat.is_none()
                && let Some(r) = i.try_parse(parse_repeat)
            {
                repeat = Some(r);
                continue;
            }
            if attachment.is_none()
                && let Some(a) = i.try_parse(parse_attachment)
            {
                attachment = Some(a);
                continue;
            }
            if boxes.len() < 2
                && let Some(b) = i.try_parse(|i| parse_box(i, true))
            {
                boxes.push(b);
                continue;
            }
            if last
                && layer_color.is_none()
                && let Some(c) = i.try_parse(parse_color)
            {
                layer_color = Some(c);
                continue;
            }
            return None;
        }
        if !any {
            return None;
        }
        let (origin, clip) = match boxes.as_slice() {
            [] => (BoxArea::PaddingBox, BoxArea::BorderBox),
            [c @ (BoxArea::Text | BoxArea::BorderArea)] => (BoxArea::PaddingBox, *c),
            [b] => (*b, *b),
            [BoxArea::Text | BoxArea::BorderArea, _] => return None,
            [o, c] => (*o, *c),
            _ => return None,
        };
        images.push(image.unwrap_or(None));
        let (x, y) = position.unwrap_or((
            PositionComponent::percent(0.0),
            PositionComponent::percent(0.0),
        ));
        xs.push(x);
        ys.push(y);
        sizes.push(size.unwrap_or(SpecifiedSize::Explicit(None, None)));
        repeats.push(repeat.unwrap_or((BackgroundRepeat::Repeat, BackgroundRepeat::Repeat)));
        attachments.push(attachment.unwrap_or(BackgroundAttachment::Scroll));
        origins.push(origin);
        clips.push(clip);
        if last {
            color = layer_color;
        }
    }
    Some(vec![
        (L::BackgroundImage, bg(BgValue::Images(images))),
        (L::BackgroundPositionX, bg(BgValue::Positions(xs))),
        (L::BackgroundPositionY, bg(BgValue::Positions(ys))),
        (L::BackgroundSize, bg(BgValue::Sizes(sizes))),
        (L::BackgroundRepeat, bg(BgValue::Repeats(repeats))),
        (
            L::BackgroundAttachment,
            bg(BgValue::Attachments(attachments)),
        ),
        (L::BackgroundOrigin, bg(BgValue::Boxes(origins))),
        (L::BackgroundClip, bg(BgValue::Boxes(clips))),
        (
            L::BackgroundColor,
            SpecifiedValue::Color(color.unwrap_or(SpecifiedColor::TRANSPARENT)),
        ),
    ])
}

/// The `mask` shorthand (CSS Masking 1 §7.1); `webkit` accepts the
/// `-webkit-mask-composite` keywords.
pub(crate) fn parse_mask(value: &[ComponentValue], webkit: bool) -> Option<Parsed> {
    let mut images = Vec::new();
    let mut positions = Vec::new();
    let mut sizes = Vec::new();
    let mut repeats = Vec::new();
    let mut origins = Vec::new();
    let mut clips = Vec::new();
    let mut composites = Vec::new();
    let mut modes = Vec::new();
    for layer in split_commas(value) {
        let mut i = Input::new(layer);
        let mut image = None;
        let mut position = None;
        let mut size = None;
        let mut repeat = None;
        let mut boxes: Vec<BoxArea> = Vec::new();
        let mut composite = None;
        let mut mode = None;
        let mut any = false;
        while !i.is_exhausted() {
            any = true;
            if image.is_none()
                && let Some(img) = i.try_parse(parse_image_or_none)
            {
                image = Some(img);
                continue;
            }
            if position.is_none()
                && let Some(p) = i.try_parse(|i| parse_position(i, true))
            {
                position = Some(p);
                if i.delim('/') {
                    size = Some(parse_size(&mut i)?);
                }
                continue;
            }
            if repeat.is_none()
                && let Some(r) = i.try_parse(parse_repeat)
            {
                repeat = Some(r);
                continue;
            }
            if boxes.len() < 2
                && let Some(b) = i.try_parse(|i| parse_geometry_box(i, true))
            {
                boxes.push(b);
                continue;
            }
            if composite.is_none()
                && let Some(c) = i.try_parse(|i| {
                    if webkit {
                        parse_webkit_composite(i)
                    } else {
                        parse_composite(i)
                    }
                })
            {
                composite = Some(c);
                continue;
            }
            if mode.is_none()
                && let Some(m) = i.try_parse(parse_mask_mode)
            {
                mode = Some(m);
                continue;
            }
            return None;
        }
        if !any {
            return None;
        }
        let (origin, clip) = match boxes.as_slice() {
            [] => (BoxArea::BorderBox, BoxArea::BorderBox),
            [BoxArea::NoClip] => (BoxArea::BorderBox, BoxArea::NoClip),
            [b] => (*b, *b),
            [BoxArea::NoClip, _] => return None,
            [o, c] => (*o, *c),
            _ => return None,
        };
        images.push(image.unwrap_or(None));
        positions.push(position.unwrap_or((
            PositionComponent::percent(0.0),
            PositionComponent::percent(0.0),
        )));
        sizes.push(size.unwrap_or(SpecifiedSize::Explicit(None, None)));
        repeats.push(repeat.unwrap_or((BackgroundRepeat::Repeat, BackgroundRepeat::Repeat)));
        origins.push(origin);
        clips.push(clip);
        composites.push(composite.unwrap_or(MaskComposite::Add));
        modes.push(mode.unwrap_or(MaskMode::MatchSource));
    }
    Some(vec![
        (L::MaskImage, bg(BgValue::Images(images))),
        (L::MaskPosition, bg(BgValue::PositionPairs(positions))),
        (L::MaskSize, bg(BgValue::Sizes(sizes))),
        (L::MaskRepeat, bg(BgValue::Repeats(repeats))),
        (L::MaskOrigin, bg(BgValue::Boxes(origins))),
        (L::MaskClip, bg(BgValue::Boxes(clips))),
        (L::MaskComposite, bg(BgValue::Composites(composites))),
        (L::MaskMode, bg(BgValue::MaskModes(modes))),
    ])
}

// ------------------------------------------------------------------ URLs

fn resolve_image(img: &mut SpecifiedImage, base: &Url) {
    if let SpecifiedImage::Url(u) = img
        && !u.is_empty()
        && let Ok(abs) = base.join(u.trim())
    {
        *u = Arc::from(abs.href().as_str());
    }
}

/// Resolves the `url()`s of a declaration block against `base`
/// (CSS Values 4 §4.5: relative URLs resolve against the stylesheet's URL).
/// Returns whether anything changed.
pub fn resolve_urls(block: &mut DeclarationBlock, base: &Url) -> bool {
    let mut changed = false;
    for d in block.declarations_mut() {
        if let PropertyDeclaration::Longhand(_, DeclaredValue::Value(SpecifiedValue::Background(b))) =
            &mut d.decl
            && let Some(images) = b.images_mut()
        {
            for img in images.iter_mut().flatten() {
                resolve_image(img, base);
                changed = true;
            }
        }
    }
    changed
}

/// Whether a declaration block contains a URL that [`resolve_urls`] would touch.
pub fn has_urls(block: &DeclarationBlock) -> bool {
    block.iter().any(|d| {
        matches!(
            &d.decl,
            PropertyDeclaration::Longhand(_, DeclaredValue::Value(SpecifiedValue::Background(b)))
                if matches!(&**b, BgValue::Images(v) if v.iter().flatten().any(|i| matches!(i, SpecifiedImage::Url(_))))
        )
    })
}

// ------------------------------------------------------------------ computation

/// The context for computing values of this module.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ComputeContext<'a> {
    pub ctx: &'a Context,
    pub scheme: ColorScheme,
    pub current_color: Rgba,
    /// `currentcolor` with its colour space.
    pub current_exact: AbsoluteColor,
}

fn compute_lp(lp: &SpecifiedLP, cx: &ComputeContext<'_>) -> LengthPercentage {
    lp.compute(cx.ctx)
}

fn compute_stop_position(p: &StopPosition, cx: &ComputeContext<'_>) -> LengthPercentage {
    match p {
        StopPosition::LP(lp) => compute_lp(lp, cx),
        StopPosition::Angle(deg) => LengthPercentage {
            px: 0.0,
            fraction: deg / 360.0,
        },
    }
}

fn is_legacy(c: &SpecifiedColor) -> bool {
    c.is_legacy()
}

/// A stop's computed colour, and the colour with its space when that is
/// not legacy sRGB (CSS Color 4 §4.6: computed colours keep their space).
fn stop_color(c: &SpecifiedColor, cx: &ComputeContext<'_>) -> (Rgba, Option<AbsoluteColor>) {
    if let SpecifiedColor::Absolute(a) | SpecifiedColor::Named { color: a, .. } = c
        && a.space.is_legacy()
    {
        return (a.to_rgba(), None);
    }
    let exact = c.resolve(&ResolveContext {
        current: cx.current_exact,
        scheme: cx.scheme,
        lengths: *cx.ctx,
    });
    (exact.to_rgba(), (!exact.space.is_legacy()).then_some(exact))
}

/// Computes a specified image.
pub(crate) fn compute_image(img: &SpecifiedImage, cx: &ComputeContext<'_>) -> CssImage {
    match img {
        SpecifiedImage::Url(u) => CssImage::Url(u.clone()),
        SpecifiedImage::Gradient(g) => {
            let pos = |p: &SpecifiedPosition| (p.0.compute(cx.ctx), p.1.compute(cx.ctx));
            let kind = match &g.kind {
                SpecifiedGradientKind::Linear(d) => GradientKind::Linear(*d),
                SpecifiedGradientKind::Radial {
                    shape,
                    size,
                    position,
                } => GradientKind::Radial {
                    shape: *shape,
                    size: match size {
                        SpecifiedRadialSize::Extent(e) => *e,
                        SpecifiedRadialSize::Circle(l) => {
                            RadialSize::Circle(compute_lp(l, cx).px.max(0.0))
                        }
                        SpecifiedRadialSize::Ellipse(a, b) => {
                            RadialSize::Ellipse(compute_lp(a, cx), compute_lp(b, cx))
                        }
                    },
                    position: pos(position),
                },
                SpecifiedGradientKind::Conic { from, position } => GradientKind::Conic {
                    from: *from,
                    position: pos(position),
                },
            };
            let mut all_legacy = true;
            let items = g
                .items
                .iter()
                .map(|s| match s {
                    SpecifiedStop::Stop(c, p) => {
                        all_legacy &= is_legacy(c);
                        let (color, exact) = stop_color(c, cx);
                        GradientItem::Stop {
                            color,
                            exact,
                            position: p.as_ref().map(|p| compute_stop_position(p, cx)),
                        }
                    }
                    SpecifiedStop::Hint(p) => GradientItem::Hint(compute_stop_position(p, cx)),
                })
                .collect();
            let interpolation = g.interpolation.unwrap_or(if all_legacy {
                ColorInterpolation::SRGB
            } else {
                ColorInterpolation {
                    space: InterpolationSpace::Oklab,
                    hue: HueInterpolation::Shorter,
                }
            });
            CssImage::Gradient(Arc::new(Gradient {
                kind,
                repeating: g.repeating,
                items,
                interpolation,
            }))
        }
    }
}

fn compute_size(s: &SpecifiedSize, cx: &ComputeContext<'_>) -> BackgroundSize {
    match s {
        SpecifiedSize::Cover => BackgroundSize::Cover,
        SpecifiedSize::Contain => BackgroundSize::Contain,
        SpecifiedSize::Explicit(w, h) => BackgroundSize::Explicit(
            w.as_ref().map(|l| compute_lp(l, cx)),
            h.as_ref().map(|l| compute_lp(l, cx)),
        ),
    }
}

fn layers_mut(id: LonghandId, cv: &mut ComputedValues) -> Option<&mut ImageLayers> {
    let is_mask = matches!(
        id,
        L::MaskImage | L::MaskPosition | L::MaskSize | L::MaskRepeat | L::MaskOrigin | L::MaskClip
    );
    let b = Arc::make_mut(&mut cv.backgrounds);
    Some(if is_mask {
        &mut b.mask.layers
    } else {
        &mut b.background
    })
}

/// Applies a specified value of this module's longhand `id`.
pub(crate) fn apply(id: LonghandId, v: &BgValue, cx: &ComputeContext<'_>, cv: &mut ComputedValues) {
    match (id, v) {
        (L::ListStyleImage, BgValue::Images(images)) => {
            cv.list_style_image = images
                .first()
                .cloned()
                .flatten()
                .map(|i| compute_image(&i, cx));
        }
        (L::Cursor, BgValue::Cursor(c)) => cv.cursor = *c,
        (L::BoxDecorationBreak, BgValue::DecorationBreak(c)) => {
            if cv.backgrounds.decoration_break_clone != *c {
                Arc::make_mut(&mut cv.backgrounds).decoration_break_clone = *c;
            }
        }
        (L::ImageRendering, BgValue::ImageRendering(r)) => cv.image_rendering = *r,
        (L::BoxShadow | L::TextShadow, BgValue::Shadows(shadows)) => {
            let out: Vec<Shadow> = shadows
                .iter()
                .map(|s| Shadow {
                    offset_x: compute_lp(&s.offset_x, cx).px,
                    offset_y: compute_lp(&s.offset_y, cx).px,
                    blur: s
                        .blur
                        .as_ref()
                        .map_or(0.0, |b| compute_lp(b, cx).px.max(0.0)),
                    spread: s.spread.as_ref().map_or(0.0, |b| compute_lp(b, cx).px),
                    color: s
                        .color
                        .as_ref()
                        .map_or(cx.current_color, |c| c.to_rgba(cx.current_color, cx.scheme)),
                    inset: s.inset,
                    current_color: matches!(s.color, None | Some(SpecifiedColor::CurrentColor)),
                })
                .collect();
            if id == L::TextShadow {
                cv.text_shadow = out.into();
            } else if cv.backgrounds.box_shadow != out {
                Arc::make_mut(&mut cv.backgrounds).box_shadow = out;
            }
        }
        (L::MaskMode, BgValue::MaskModes(m)) => {
            Arc::make_mut(&mut cv.backgrounds).mask.mode = m.clone();
        }
        (L::MaskComposite, BgValue::Composites(c)) => {
            Arc::make_mut(&mut cv.backgrounds).mask.composite = c.clone();
        }
        (L::BackgroundImage | L::MaskImage, BgValue::Images(images)) => {
            let computed: Vec<Option<CssImage>> = images
                .iter()
                .map(|i| i.as_ref().map(|i| compute_image(i, cx)))
                .collect();
            let current = if id == L::MaskImage {
                &cv.backgrounds.mask.layers.images
            } else {
                &cv.backgrounds.background.images
            };
            if *current != computed
                && let Some(l) = layers_mut(id, cv)
            {
                l.images = computed;
            }
        }
        (L::BackgroundPositionX, BgValue::Positions(p)) => {
            let v: Vec<_> = p.iter().map(|c| c.compute(cx.ctx)).collect();
            if cv.backgrounds.background.position_x != v {
                Arc::make_mut(&mut cv.backgrounds).background.position_x = v;
            }
        }
        (L::BackgroundPositionY, BgValue::Positions(p)) => {
            let v: Vec<_> = p.iter().map(|c| c.compute(cx.ctx)).collect();
            if cv.backgrounds.background.position_y != v {
                Arc::make_mut(&mut cv.backgrounds).background.position_y = v;
            }
        }
        (L::MaskPosition, BgValue::PositionPairs(p)) => {
            let xs: Vec<_> = p.iter().map(|c| c.0.compute(cx.ctx)).collect();
            let ys: Vec<_> = p.iter().map(|c| c.1.compute(cx.ctx)).collect();
            let m = &mut Arc::make_mut(&mut cv.backgrounds).mask.layers;
            m.position_x = xs;
            m.position_y = ys;
        }
        (L::BackgroundSize | L::MaskSize, BgValue::Sizes(s)) => {
            let v: Vec<_> = s.iter().map(|s| compute_size(s, cx)).collect();
            if let Some(l) = layers_mut(id, cv) {
                l.size = v;
            }
        }
        (L::BackgroundRepeat | L::MaskRepeat, BgValue::Repeats(r)) => {
            if let Some(l) = layers_mut(id, cv) {
                l.repeat = r.clone();
            }
        }
        (L::BackgroundAttachment, BgValue::Attachments(a)) => {
            if cv.backgrounds.background.attachment != *a {
                Arc::make_mut(&mut cv.backgrounds).background.attachment = a.clone();
            }
        }
        (L::BackgroundOrigin | L::MaskOrigin, BgValue::Boxes(b)) => {
            if let Some(l) = layers_mut(id, cv) {
                l.origin = b.clone();
            }
        }
        (L::BackgroundClip | L::MaskClip, BgValue::Boxes(b)) => {
            if let Some(l) = layers_mut(id, cv) {
                l.clip = b.clone();
            }
        }
        _ => {}
    }
}

/// Re-resolves inherited `currentcolor` text shadows against the element's
/// own `color` (called once `color` is computed).
pub(crate) fn fix_current_color_shadows(cv: &mut ComputedValues) {
    if cv
        .text_shadow
        .iter()
        .any(|s| s.current_color && s.color != cv.color)
    {
        let color = cv.color;
        cv.text_shadow = cv
            .text_shadow
            .iter()
            .map(|s| Shadow {
                color: if s.current_color { color } else { s.color },
                ..*s
            })
            .collect();
    }
}

/// Copies this module's longhand `id` from `src` to `dst` (`inherit` /
/// `initial`). Returns whether `id` belongs to this module.
pub(crate) fn copy_field(id: LonghandId, src: &ComputedValues, dst: &mut ComputedValues) -> bool {
    match id {
        L::ListStyleImage => dst.list_style_image = src.list_style_image.clone(),
        L::Cursor => dst.cursor = src.cursor,
        L::ImageRendering => dst.image_rendering = src.image_rendering,
        L::TextShadow => {
            dst.text_shadow = src.text_shadow.clone();
            fix_current_color_shadows(dst);
        }
        L::BoxShadow
        | L::BoxDecorationBreak
        | L::BackgroundImage
        | L::BackgroundPositionX
        | L::BackgroundPositionY
        | L::BackgroundSize
        | L::BackgroundRepeat
        | L::BackgroundAttachment
        | L::BackgroundOrigin
        | L::BackgroundClip
        | L::MaskImage
        | L::MaskPosition
        | L::MaskSize
        | L::MaskRepeat
        | L::MaskOrigin
        | L::MaskClip
        | L::MaskMode
        | L::MaskComposite => {
            if Arc::ptr_eq(&src.backgrounds, &dst.backgrounds) {
                return true;
            }
            let current = dst.color;
            let s = &src.backgrounds;
            let d = Arc::make_mut(&mut dst.backgrounds);
            match id {
                L::BoxShadow => {
                    d.box_shadow = s.box_shadow.clone();
                    for sh in d.box_shadow.iter_mut().filter(|sh| sh.current_color) {
                        sh.color = current;
                    }
                }
                L::BoxDecorationBreak => d.decoration_break_clone = s.decoration_break_clone,
                L::BackgroundImage => d.background.images = s.background.images.clone(),
                L::BackgroundPositionX => d.background.position_x = s.background.position_x.clone(),
                L::BackgroundPositionY => d.background.position_y = s.background.position_y.clone(),
                L::BackgroundSize => d.background.size = s.background.size.clone(),
                L::BackgroundRepeat => d.background.repeat = s.background.repeat.clone(),
                L::BackgroundAttachment => {
                    d.background.attachment = s.background.attachment.clone()
                }
                L::BackgroundOrigin => d.background.origin = s.background.origin.clone(),
                L::BackgroundClip => d.background.clip = s.background.clip.clone(),
                L::MaskImage => d.mask.layers.images = s.mask.layers.images.clone(),
                L::MaskPosition => {
                    d.mask.layers.position_x = s.mask.layers.position_x.clone();
                    d.mask.layers.position_y = s.mask.layers.position_y.clone();
                }
                L::MaskSize => d.mask.layers.size = s.mask.layers.size.clone(),
                L::MaskRepeat => d.mask.layers.repeat = s.mask.layers.repeat.clone(),
                L::MaskOrigin => d.mask.layers.origin = s.mask.layers.origin.clone(),
                L::MaskClip => d.mask.layers.clip = s.mask.layers.clip.clone(),
                L::MaskMode => d.mask.mode = s.mask.mode.clone(),
                _ => d.mask.composite = s.mask.composite.clone(),
            }
        }
        _ => return false,
    }
    true
}

// ------------------------------------------------------------------ serialization

fn num(v: f32) -> String {
    let r = (f64::from(v) * 1000.0).round() / 1000.0;
    if r == r.trunc() {
        format!("{}", r as i64)
    } else {
        format!("{r}")
    }
}

/// Serializes a computed length-percentage (`10px`, `50%`, `calc(50% + 10px)`).
pub fn serialize_lp(lp: LengthPercentage) -> String {
    match (lp.px != 0.0, lp.fraction != 0.0) {
        (_, false) => format!("{}px", num(crate::values::unzoom(lp.px))),
        (false, true) => format!("{}%", num(lp.fraction * 100.0)),
        (true, true) => {
            let sign = if lp.px < 0.0 { '-' } else { '+' };
            format!(
                "calc({}% {sign} {}px)",
                num(lp.fraction * 100.0),
                num(crate::values::unzoom(lp.px.abs()))
            )
        }
    }
}

fn serialize_rgba(c: Rgba) -> String {
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    if c.a >= 1.0 {
        format!("rgb({}, {}, {})", ch(c.r), ch(c.g), ch(c.b))
    } else {
        format!("rgba({}, {}, {}, {})", ch(c.r), ch(c.g), ch(c.b), num(c.a))
    }
}

fn serialize_position(p: (LengthPercentage, LengthPercentage)) -> String {
    let one = |v: LengthPercentage| {
        if v == LengthPercentage::ZERO {
            "0%".to_owned()
        } else {
            serialize_lp(v)
        }
    };
    format!("{} {}", one(p.0), one(p.1))
}

/// Serializes a computed `<image>`.
pub fn serialize_image(img: &CssImage) -> String {
    match img {
        CssImage::Url(u) => {
            let mut s = String::from("url(");
            rustomium_css_parser::serialize_string(u, &mut s);
            s.push(')');
            s
        }
        CssImage::Gradient(g) => serialize_gradient(g),
    }
}

fn serialize_gradient(g: &Gradient) -> String {
    let rep = if g.repeating { "repeating-" } else { "" };
    let mut prelude = Vec::new();
    let conic = matches!(g.kind, GradientKind::Conic { .. });
    let name = match g.kind {
        GradientKind::Linear(d) => {
            match d {
                LineDirection::Angle(180.0) => {}
                LineDirection::Angle(a) => prelude.push(format!("{}deg", num(a))),
                LineDirection::Corner { right, bottom } => prelude.push(format!(
                    "to {} {}",
                    if right { "right" } else { "left" },
                    if bottom { "bottom" } else { "top" }
                )),
            }
            "linear-gradient"
        }
        GradientKind::Radial {
            shape,
            size,
            position,
        } => {
            let mut p = Vec::new();
            match (shape, size) {
                (RadialShape::Circle, RadialSize::Circle(r)) => p.push(format!("{}px", num(r))),
                (RadialShape::Ellipse, RadialSize::Ellipse(a, b)) => {
                    p.push(format!("{} {}", serialize_lp(a), serialize_lp(b)));
                }
                (shape, ext) => {
                    if shape == RadialShape::Circle {
                        p.push("circle".into());
                    }
                    let e = match ext {
                        RadialSize::ClosestSide => Some("closest-side"),
                        RadialSize::FarthestSide => Some("farthest-side"),
                        RadialSize::ClosestCorner => Some("closest-corner"),
                        _ => None,
                    };
                    p.extend(e.map(String::from));
                }
            }
            let center = (
                LengthPercentage::percent(50.0),
                LengthPercentage::percent(50.0),
            );
            if position != center {
                p.push(format!("at {}", serialize_position(position)));
            }
            if !p.is_empty() {
                prelude.push(p.join(" "));
            }
            "radial-gradient"
        }
        GradientKind::Conic { from, position } => {
            let mut p = Vec::new();
            if from != 0.0 {
                p.push(format!("from {}deg", num(from)));
            }
            let center = (
                LengthPercentage::percent(50.0),
                LengthPercentage::percent(50.0),
            );
            if position != center {
                p.push(format!("at {}", serialize_position(position)));
            }
            if !p.is_empty() {
                prelude.push(p.join(" "));
            }
            "conic-gradient"
        }
    };
    // The default method (sRGB when every stop is a legacy colour, else
    // Oklab) is omitted (CSS Images 4 §3.1).
    let legacy = g
        .items
        .iter()
        .all(|i| !matches!(i, GradientItem::Stop { exact: Some(_), .. }));
    let default = if legacy {
        ColorInterpolation::SRGB
    } else {
        ColorInterpolation {
            space: InterpolationSpace::Oklab,
            hue: HueInterpolation::Shorter,
        }
    };
    if g.interpolation != default {
        let space = match g.interpolation.space {
            InterpolationSpace::Srgb => "srgb",
            InterpolationSpace::SrgbLinear => "srgb-linear",
            InterpolationSpace::OtherRgb => "display-p3",
            InterpolationSpace::Lab => "lab",
            InterpolationSpace::Oklab => "oklab",
            InterpolationSpace::Xyz => "xyz-d65",
            InterpolationSpace::XyzD50 => "xyz-d50",
            InterpolationSpace::Hsl => "hsl",
            InterpolationSpace::Hwb => "hwb",
            InterpolationSpace::Lch => "lch",
            InterpolationSpace::Oklch => "oklch",
        };
        let hue = match g.interpolation.hue {
            HueInterpolation::Shorter => "",
            HueInterpolation::Longer => " longer hue",
            HueInterpolation::Increasing => " increasing hue",
            HueInterpolation::Decreasing => " decreasing hue",
        };
        let m = format!("in {space}{hue}");
        match prelude.first_mut() {
            Some(p) => {
                p.push(' ');
                p.push_str(&m);
            }
            None => prelude.push(m),
        }
    }
    let pos = |p: LengthPercentage| {
        if conic {
            format!("{}deg", num(p.fraction * 360.0))
        } else {
            serialize_lp(p)
        }
    };
    for item in &g.items {
        prelude.push(match item {
            GradientItem::Stop {
                color,
                exact,
                position,
            } => {
                let c = match exact {
                    Some(e) => crate::color::serialize_computed(e),
                    None => serialize_rgba(*color),
                };
                match position {
                    Some(p) => format!("{c} {}", pos(*p)),
                    None => c,
                }
            }
            GradientItem::Hint(p) => pos(*p),
        });
    }
    format!("{rep}{name}({})", prelude.join(", "))
}

/// Serializes `background-image`-like lists.
pub fn serialize_images(images: &[Option<CssImage>]) -> String {
    images
        .iter()
        .map(|i| {
            i.as_ref()
                .map_or_else(|| "none".to_owned(), serialize_image)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Serializes `background-position` (pairs from the `-x`/`-y` lists).
pub fn serialize_positions(l: &ImageLayers) -> String {
    (0..l.position_x.len().max(l.position_y.len()))
        .map(|i| {
            let layer = l.layer(i);
            serialize_position((layer.position_x, layer.position_y))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Serializes `background-size`.
pub fn serialize_sizes(sizes: &[BackgroundSize]) -> String {
    sizes
        .iter()
        .map(|s| match s {
            BackgroundSize::Cover => "cover".to_owned(),
            BackgroundSize::Contain => "contain".to_owned(),
            BackgroundSize::Explicit(w, h) => {
                let one = |v: &Option<LengthPercentage>| v.map_or("auto".to_owned(), serialize_lp);
                if h.is_none() {
                    one(w)
                } else {
                    format!("{} {}", one(w), one(h))
                }
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Serializes `background-repeat`.
pub fn serialize_repeats(repeats: &[(BackgroundRepeat, BackgroundRepeat)]) -> String {
    let name = |r: BackgroundRepeat| match r {
        BackgroundRepeat::Repeat => "repeat",
        BackgroundRepeat::Space => "space",
        BackgroundRepeat::Round => "round",
        BackgroundRepeat::NoRepeat => "no-repeat",
    };
    repeats
        .iter()
        .map(|&(x, y)| match (x, y) {
            (BackgroundRepeat::Repeat, BackgroundRepeat::NoRepeat) => "repeat-x".to_owned(),
            (BackgroundRepeat::NoRepeat, BackgroundRepeat::Repeat) => "repeat-y".to_owned(),
            (x, y) if x == y => name(x).to_owned(),
            (x, y) => format!("{} {}", name(x), name(y)),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Serializes `background-origin` / `-clip`.
pub fn serialize_boxes(boxes: &[BoxArea]) -> String {
    boxes
        .iter()
        .map(|b| match b {
            BoxArea::BorderBox => "border-box",
            BoxArea::PaddingBox => "padding-box",
            BoxArea::ContentBox => "content-box",
            BoxArea::Text => "text",
            BoxArea::BorderArea => "border-area",
            BoxArea::NoClip => "no-clip",
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Serializes `background-attachment`.
pub fn serialize_attachments(a: &[BackgroundAttachment]) -> String {
    a.iter()
        .map(|a| match a {
            BackgroundAttachment::Scroll => "scroll",
            BackgroundAttachment::Fixed => "fixed",
            BackgroundAttachment::Local => "local",
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Serializes `box-shadow`.
pub fn serialize_shadows(shadows: &[Shadow]) -> String {
    if shadows.is_empty() {
        return "none".into();
    }
    shadows
        .iter()
        .map(|s| {
            let mut out = format!(
                "{} {}px {}px {}px {}px",
                serialize_rgba(s.color),
                num(crate::values::unzoom(s.offset_x)),
                num(crate::values::unzoom(s.offset_y)),
                num(crate::values::unzoom(s.blur)),
                num(crate::values::unzoom(s.spread))
            );
            if s.inset {
                out.push_str(" inset");
            }
            out
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Serializes `cursor`.
pub fn serialize_cursor(c: Cursor) -> &'static str {
    use Cursor as C;
    match c {
        C::Auto => "auto",
        C::Default => "default",
        C::None => "none",
        C::ContextMenu => "context-menu",
        C::Help => "help",
        C::Pointer => "pointer",
        C::Progress => "progress",
        C::Wait => "wait",
        C::Cell => "cell",
        C::Crosshair => "crosshair",
        C::Text => "text",
        C::VerticalText => "vertical-text",
        C::Alias => "alias",
        C::Copy => "copy",
        C::Move => "move",
        C::NoDrop => "no-drop",
        C::NotAllowed => "not-allowed",
        C::Grab => "grab",
        C::Grabbing => "grabbing",
        C::EResize => "e-resize",
        C::NResize => "n-resize",
        C::NeResize => "ne-resize",
        C::NwResize => "nw-resize",
        C::SResize => "s-resize",
        C::SeResize => "se-resize",
        C::SwResize => "sw-resize",
        C::WResize => "w-resize",
        C::EwResize => "ew-resize",
        C::NsResize => "ns-resize",
        C::NeswResize => "nesw-resize",
        C::NwseResize => "nwse-resize",
        C::ColResize => "col-resize",
        C::RowResize => "row-resize",
        C::AllScroll => "all-scroll",
        C::ZoomIn => "zoom-in",
        C::ZoomOut => "zoom-out",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rustomium_dom::{Dom, ParseOptions, parse_document};

    use super::*;
    use crate::Stylist;
    use crate::computed::{ColorScheme, Device, MaskMode, StyleLookup};
    use crate::properties::is_supported_declaration;

    const DEVICE: Device = Device {
        viewport_width: 800.0,
        viewport_height: 600.0,
        device_pixel_ratio: 1.0,
        color_scheme: ColorScheme::Light,
    };

    fn styled(html: &str, sheet: Option<(&str, &str)>) -> Arc<ComputedValues> {
        let mut dom = Dom::new();
        let d = parse_document(&mut dom, html, ParseOptions::default());
        let mut stylist = Stylist::new();
        let el = dom
            .descendants(d)
            .find(|&n| dom.element(n).and_then(|e| e.attribute("id")) == Some("t"))
            .expect("#t");
        if let Some((text, base)) = sheet {
            let link = dom
                .descendants(d)
                .find(|&n| dom.element(n).is_some_and(|e| &*e.local_name == "link"))
                .expect("<link>");
            stylist.set_external_stylesheet(link, text, Some(base));
        }
        let styles = stylist.resolve(&dom, d, &DEVICE);
        styles.element_styles(el).expect("styled").primary.clone()
    }

    fn style(decls: &str) -> Arc<ComputedValues> {
        styled(&format!("<div id=t style=\"{decls}\"></div>"), None)
    }

    fn valid(name: &str, value: &str) -> bool {
        let values = rustomium_css_parser::parse_component_values(value).output;
        is_supported_declaration(name, &values)
    }

    fn images(s: &ComputedValues) -> String {
        serialize_images(&s.backgrounds.background.images)
    }

    #[test]
    fn gradient_stops_keep_colour_space_and_default_method_is_omitted() {
        let s = style("background-image: linear-gradient(30deg, color(srgb 1 0 0), blue)");
        assert_eq!(
            images(&s),
            "linear-gradient(30deg, color(srgb 1 0 0), rgb(0, 0, 255))"
        );
        // Oklab is the default once a stop is not legacy; sRGB is not.
        let s = style("background-image: linear-gradient(in oklab, color(srgb 1 0 0), blue)");
        assert_eq!(
            images(&s),
            "linear-gradient(color(srgb 1 0 0), rgb(0, 0, 255))"
        );
        let s = style("background-image: linear-gradient(in srgb, color(srgb 1 0 0), blue)");
        assert_eq!(
            images(&s),
            "linear-gradient(in srgb, color(srgb 1 0 0), rgb(0, 0, 255))"
        );
        let s = style("background-image: linear-gradient(in oklab, red, blue)");
        assert_eq!(
            images(&s),
            "linear-gradient(in oklab, rgb(255, 0, 0), rgb(0, 0, 255))"
        );
        let s = style(
            "background-image: linear-gradient(in xyz, red, blue), linear-gradient(in xyz-d50, red, blue)",
        );
        assert_eq!(
            images(&s),
            "linear-gradient(in xyz-d65, rgb(255, 0, 0), rgb(0, 0, 255)), linear-gradient(in xyz-d50, rgb(255, 0, 0), rgb(0, 0, 255))"
        );
        // Corners serialize horizontal keyword first.
        let s = style("background-image: linear-gradient(to bottom right in lab, red, blue)");
        assert_eq!(
            images(&s),
            "linear-gradient(to right bottom in lab, rgb(255, 0, 0), rgb(0, 0, 255))"
        );
    }

    #[test]
    fn background_image_lists_and_gradients_serialize() {
        let s = style(
            "background-image: url(a.png), linear-gradient(to right, red, blue 40%, 60%, lime), none",
        );
        assert_eq!(
            images(&s),
            "url(\"a.png\"), linear-gradient(90deg, rgb(255, 0, 0), rgb(0, 0, 255) 40%, 60%, rgb(0, 255, 0)), none"
        );
        let s = style(
            "background-image: repeating-radial-gradient(circle 20px at 10px 30%, red, blue 10px)",
        );
        assert_eq!(
            images(&s),
            "repeating-radial-gradient(20px at 10px 30%, rgb(255, 0, 0), rgb(0, 0, 255) 10px)"
        );
        let s = style("background-image: radial-gradient(farthest-side, red, blue)");
        assert_eq!(
            images(&s),
            "radial-gradient(farthest-side, rgb(255, 0, 0), rgb(0, 0, 255))"
        );
        let s = style(
            "background-image: conic-gradient(from 90deg at 25% 75%, red 0.25turn, blue 50%)",
        );
        assert_eq!(
            images(&s),
            "conic-gradient(from 90deg at 25% 75%, rgb(255, 0, 0) 90deg, rgb(0, 0, 255) 180deg)"
        );
        let s = style("background-image: linear-gradient(to top left, red, blue)");
        assert_eq!(
            images(&s),
            "linear-gradient(to left top, rgb(255, 0, 0), rgb(0, 0, 255))"
        );
        // Two-position stops expand; interpolation methods are kept.
        let s = style("background-image: linear-gradient(in oklch longer hue, red 10% 20%, blue)");
        assert_eq!(
            images(&s),
            "linear-gradient(in oklch longer hue, rgb(255, 0, 0) 10%, rgb(255, 0, 0) 20%, rgb(0, 0, 255))"
        );
        // Legacy -webkit- gradients start at the named side.
        let s = style("background-image: -webkit-linear-gradient(top, red, blue)");
        assert_eq!(
            images(&s),
            "linear-gradient(rgb(255, 0, 0), rgb(0, 0, 255))"
        );
    }

    #[test]
    fn invalid_images_are_rejected() {
        assert!(!valid("background-image", "linear-gradient()"));
        assert!(!valid("background-image", "linear-gradient(red, 10%)"));
        assert!(!valid("background-image", "linear-gradient(10%, red)"));
        assert!(!valid(
            "background-image",
            "radial-gradient(circle 10% 20%, red, blue)"
        ));
        assert!(!valid(
            "background-image",
            "radial-gradient(ellipse 10px, red, blue)"
        ));
        assert!(!valid("background-image", "conic-gradient(red 10px, blue)"));
        assert!(!valid("background-image", "url(a), "));
        assert!(!valid("background-image", "foo(a)"));
        assert!(valid("background-image", "linear-gradient(red)"));
        assert!(valid(
            "background-image",
            "image-set(\"a.png\" 1x, \"b.png\" 2x)"
        ));
        assert!(valid("mask-image", "url(m.svg)"));
        assert!(valid(
            "-webkit-mask",
            "url(m.png) no-repeat center / contain"
        ));
    }

    #[test]
    fn positions_sizes_repeats_boxes() {
        let s = style(
            "background-position: right 10px top, center, left 20% bottom 5px, 30px; \
             background-size: cover, 10px, auto 50%, contain; \
             background-repeat: repeat-x, space round, no-repeat, repeat-y; \
             background-origin: content-box; background-clip: text, padding-box; \
             background-attachment: fixed, local",
        );
        let b = &s.backgrounds.background;
        assert_eq!(
            serialize_positions(b),
            "calc(100% - 10px) 0%, 50% 50%, 20% calc(100% - 5px), 30px 50%"
        );
        assert_eq!(serialize_sizes(&b.size), "cover, 10px, auto 50%, contain");
        assert_eq!(
            serialize_repeats(&b.repeat),
            "repeat-x, space round, no-repeat, repeat-y"
        );
        assert_eq!(serialize_boxes(&b.origin), "content-box");
        assert_eq!(serialize_boxes(&b.clip), "text, padding-box");
        assert_eq!(serialize_attachments(&b.attachment), "fixed, local");
        // Layer access cycles shorter lists.
        assert_eq!(b.layer(2).origin, BoxArea::ContentBox);
        assert_eq!(b.layer(3).clip, BoxArea::PaddingBox);
        assert!(!valid("background-position", "left left"));
        assert!(!valid("background-position", "center 10px top"));
        assert!(valid("background-position", "bottom 10px right"));
        assert!(!valid("background-size", "-10px"));
        let s = style("background-position-x: right 5px, center; background-position-y: 7px");
        assert_eq!(
            serialize_positions(&s.backgrounds.background),
            "calc(100% - 5px) 7px, 50% 7px"
        );
    }

    #[test]
    fn background_shorthand_sets_all_layers() {
        let s = style(
            "background: url(x.png) no-repeat 10px 20px / 30px auto content-box padding-box fixed, \
             linear-gradient(red, blue) green",
        );
        let b = &s.backgrounds.background;
        assert_eq!(b.len(), 2);
        assert_eq!(b.images[0], Some(CssImage::Url("x.png".into())));
        assert!(matches!(b.images[1], Some(CssImage::Gradient(_))));
        assert_eq!(serialize_positions(b), "10px 20px, 0% 0%");
        assert_eq!(serialize_sizes(&b.size), "30px, auto");
        assert_eq!(serialize_repeats(&b.repeat), "no-repeat, repeat");
        assert_eq!(serialize_boxes(&b.origin), "content-box, padding-box");
        assert_eq!(serialize_boxes(&b.clip), "padding-box, border-box");
        assert_eq!(serialize_attachments(&b.attachment), "fixed, scroll");
        assert_eq!(s.background_color, Rgba::rgb8(0, 128, 0));
        // A colour is only allowed in the final layer.
        assert!(!valid("background", "red, url(a)"));
        assert!(valid("background", "url(a), red"));
        assert!(!valid("background", "url(a) url(b)"));
        // `background: none` resets everything.
        let s = style("background-image: url(a); background: none");
        assert!(s.backgrounds.background.is_none());
        assert!(s.background_color.is_transparent());
    }

    #[test]
    fn urls_resolve_against_the_stylesheet() {
        let s = styled(
            "<link rel=stylesheet href=x><div id=t></div>",
            Some((
                "#t { background: url(img/a.png), url('/b.png'); mask-image: url(m.png); \
                 list-style: url(dot.gif) }",
                "https://example.com/css/site.css",
            )),
        );
        assert_eq!(
            images(&s),
            "url(\"https://example.com/css/img/a.png\"), url(\"https://example.com/b.png\")"
        );
        assert_eq!(
            s.backgrounds.mask.layers.images[0],
            Some(CssImage::Url("https://example.com/css/m.png".into()))
        );
        assert_eq!(
            s.list_style_image,
            Some(CssImage::Url("https://example.com/css/dot.gif".into()))
        );
    }

    #[test]
    fn masks_shadows_cursor_rendering() {
        let s = style(
            "-webkit-mask: url(a.png) center / 10px no-repeat content-box, url(b.png) luminance subtract; \
             -webkit-mask-composite: xor",
        );
        let m = &s.backgrounds.mask;
        assert_eq!(m.layers.len(), 2);
        assert_eq!(serialize_positions(&m.layers), "50% 50%, 0% 0%");
        assert_eq!(serialize_sizes(&m.layers.size), "10px, auto");
        assert_eq!(m.layers.layer(0).origin, BoxArea::ContentBox);
        assert_eq!(m.mode(1), MaskMode::Luminance);
        assert_eq!(m.composite(0), MaskComposite::Exclude);
        let s = style("box-shadow: 1px 2px red, inset 0 0 4px 2px rgba(0,0,0,0.5), 3px 3px");
        assert_eq!(
            serialize_shadows(&s.backgrounds.box_shadow),
            "rgb(255, 0, 0) 1px 2px 0px 0px, rgba(0, 0, 0, 0.5) 0px 0px 4px 2px inset, \
             rgb(0, 0, 0) 3px 3px 0px 0px"
        );
        assert!(!valid("box-shadow", "1px"));
        assert!(!valid("box-shadow", "1px 1px -2px red"));
        assert!(!valid("box-shadow", "none, 1px 1px"));
        let s = style("cursor: url(a.cur) 4 4, url(b.png), pointer; image-rendering: pixelated");
        assert_eq!(s.cursor, Cursor::Pointer);
        assert_eq!(s.image_rendering, ImageRendering::Pixelated);
        assert!(!valid("cursor", "url(a.cur)"));
        // Inherited.
        let s = styled(
            "<p style='cursor: text; image-rendering: crisp-edges'><span id=t></span></p>",
            None,
        );
        assert_eq!(s.cursor, Cursor::Text);
        assert_eq!(s.image_rendering, ImageRendering::CrispEdges);
        assert!(s.backgrounds.box_shadow.is_empty());
    }

    #[test]
    fn currentcolor_and_inherit_in_backgrounds() {
        let s = style("color: red; box-shadow: 1px 1px currentcolor");
        assert_eq!(s.backgrounds.box_shadow[0].color, Rgba::rgb8(255, 0, 0));
        let s = styled(
            "<div style='background-image: url(p.png)'>\
             <div id=t style='background-image: inherit'></div></div>",
            None,
        );
        assert_eq!(
            s.backgrounds.background.images[0],
            Some(CssImage::Url("p.png".into()))
        );
    }

    #[test]
    fn gradient_interpolation_helper() {
        use crate::color::interpolate_rgba;
        let red = Rgba::rgb8(255, 0, 0);
        let blue = Rgba::rgb8(0, 0, 255);
        let mid = interpolate_rgba(red, blue, 0.5, ColorInterpolation::SRGB);
        assert!((mid.r - 0.5).abs() < 0.01 && (mid.b - 0.5).abs() < 0.01);
        // Premultiplied: transparent does not darken.
        let t = interpolate_rgba(red, Rgba::TRANSPARENT, 0.5, ColorInterpolation::SRGB);
        assert!((t.r - 1.0).abs() < 0.01 && (t.a - 0.5).abs() < 0.01);
        let ok = interpolate_rgba(
            red,
            blue,
            0.5,
            ColorInterpolation {
                space: InterpolationSpace::Oklab,
                hue: HueInterpolation::Shorter,
            },
        );
        assert!(ok.r > 0.4 && ok.b > 0.4);
    }
    #[test]
    fn text_shadow_and_border_area() {
        let s = style("color: red; text-shadow: 1px 2px 3px, blue 0 0");
        assert_eq!(
            serialize_shadows(&s.text_shadow),
            "rgb(255, 0, 0) 1px 2px 3px 0px, rgb(0, 0, 255) 0px 0px 0px 0px"
        );
        assert!(!valid("text-shadow", "1px 1px 1px 1px"));
        assert!(!valid("text-shadow", "inset 1px 1px"));
        // Inherited `currentcolor` follows the child's colour.
        let s = styled(
            "<p style='text-shadow: 1px 1px currentcolor; color: red'><span id=t style='color: lime'></span></p>",
            None,
        );
        assert_eq!(s.text_shadow[0].color, Rgba::rgb8(0, 255, 0));
        let s = styled(
            "<div style='color: red; box-shadow: 1px 1px'><p id=t style='color: lime; box-shadow: inherit'></p></div>",
            None,
        );
        assert_eq!(s.backgrounds.box_shadow[0].color, Rgba::rgb8(0, 255, 0));
        let s = style("background: url(a) border-area");
        assert_eq!(s.backgrounds.background.layer(0).clip, BoxArea::BorderArea);
        assert!(!valid("background-origin", "border-area"));
    }
}
