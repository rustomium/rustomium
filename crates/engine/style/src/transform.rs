//! CSS Transforms 1/2 properties, `aspect-ratio`, `object-fit` and
//! `object-position`: specified values, parsing and computation.
//!
//! - `transform`, `transform-origin`, `transform-box`:
//!   <https://www.w3.org/TR/css-transforms-1/#transform-property>
//! - `translate` / `rotate` / `scale` and the 3D functions:
//!   <https://www.w3.org/TR/css-transforms-2/>
//! - `aspect-ratio`: <https://www.w3.org/TR/css-sizing-4/#aspect-ratio>
//! - `object-fit` / `object-position`: <https://www.w3.org/TR/css-images-3/#the-object-fit>

use std::sync::Arc;

use rustomium_css_parser::{ComponentValue, Function};

use crate::background::{SpecifiedPosition, parse_position};
use crate::computed::{
    AspectRatio, ComputedValues, LengthPercentage, ObjectFit, Rotate, TransformBox,
    TransformFunction,
};
use crate::input::{Input, split_commas};
use crate::properties::{LonghandId, SpecifiedValue};
use crate::values::{
    Context, SpecifiedLP, parse_angle, parse_length, parse_length_percentage, parse_number,
    parse_percentage,
};

use LonghandId as L;

/// At most this many transform functions are kept per value.
const MAX_FUNCTIONS: usize = 64;

/// A specified value of a longhand of this module.
#[derive(Debug, Clone, PartialEq)]
pub enum TransformValue {
    /// `transform` (empty = `none`).
    List(Vec<TransformFunction<SpecifiedLP>>),
    /// `translate` (`None` = `none`).
    Translate(Option<(SpecifiedLP, SpecifiedLP, SpecifiedLP)>),
    /// `rotate`.
    Rotate(Option<Rotate>),
    /// `scale`.
    Scale(Option<(f32, f32, f32)>),
    /// `transform-origin`: position and z length.
    Origin(SpecifiedPosition, SpecifiedLP),
    /// `transform-box`.
    Box(TransformBox),
    /// `aspect-ratio`.
    AspectRatio(AspectRatio),
    /// `object-fit`.
    ObjectFit(ObjectFit),
    /// `object-position`.
    ObjectPosition(SpecifiedPosition),
    /// `clip` (`None` = `auto`; inner `None` = `auto` edge): top, right,
    /// bottom, left.
    Clip(Option<[Option<SpecifiedLP>; 4]>),
}

/// Longhands parsed by this module.
pub(crate) fn is_transform_longhand(id: LonghandId) -> bool {
    matches!(
        id,
        L::Transform
            | L::Translate
            | L::Rotate
            | L::Scale
            | L::TransformOrigin
            | L::TransformBox
            | L::AspectRatio
            | L::ObjectFit
            | L::ObjectPosition
            | L::Clip
    )
}

/// Wraps a value of this module.
pub(crate) fn value(v: TransformValue) -> SpecifiedValue {
    SpecifiedValue::Transform(Box::new(v))
}

// ------------------------------------------------------------------ parsing

fn args(f: &Function) -> Vec<&[ComponentValue]> {
    if f.arguments.iter().all(ComponentValue::is_whitespace) {
        return Vec::new();
    }
    split_commas(&f.arguments)
}

fn one<T>(part: &[ComponentValue], p: impl FnOnce(&mut Input<'_>) -> Option<T>) -> Option<T> {
    let mut i = Input::new(part);
    let v = p(&mut i)?;
    i.is_exhausted().then_some(v)
}

/// `<number> | <percentage>` as a factor.
fn number_or_percent(input: &mut Input<'_>) -> Option<f32> {
    if let Some(n) = parse_number(input) {
        return Some(n);
    }
    parse_percentage(input).map(|p| p / 100.0)
}

fn angle(input: &mut Input<'_>) -> Option<f32> {
    parse_angle(input, true)
}

fn zero() -> SpecifiedLP {
    SpecifiedLP::ZERO
}

/// One `<transform-function>`.
fn transform_function(f: &Function) -> Option<TransformFunction<SpecifiedLP>> {
    use TransformFunction as T;
    let a = args(f);
    let name = f.name.to_ascii_lowercase();
    let n = a.len();
    let num = |k: usize| one(a[k], parse_number);
    Some(match (name.as_str(), n) {
        ("matrix", 6) => {
            let mut m = [0.0; 6];
            for (k, v) in m.iter_mut().enumerate() {
                *v = num(k)?;
            }
            T::Matrix(m)
        }
        ("matrix3d", 16) => {
            let mut m = [0.0; 16];
            for (k, v) in m.iter_mut().enumerate() {
                *v = num(k)?;
            }
            T::Matrix3d(m)
        }
        ("translate", 1) => T::Translate(one(a[0], parse_length_percentage)?, zero(), zero()),
        ("translate", 2) => T::Translate(
            one(a[0], parse_length_percentage)?,
            one(a[1], parse_length_percentage)?,
            zero(),
        ),
        ("translatex", 1) => T::Translate(one(a[0], parse_length_percentage)?, zero(), zero()),
        ("translatey", 1) => T::Translate(zero(), one(a[0], parse_length_percentage)?, zero()),
        ("translatez", 1) => T::Translate(zero(), zero(), one(a[0], parse_length)?),
        ("translate3d", 3) => T::Translate(
            one(a[0], parse_length_percentage)?,
            one(a[1], parse_length_percentage)?,
            one(a[2], parse_length)?,
        ),
        ("scale", 1) => {
            let s = one(a[0], number_or_percent)?;
            T::Scale(s, s, 1.0)
        }
        ("scale", 2) => T::Scale(
            one(a[0], number_or_percent)?,
            one(a[1], number_or_percent)?,
            1.0,
        ),
        ("scalex", 1) => T::Scale(one(a[0], number_or_percent)?, 1.0, 1.0),
        ("scaley", 1) => T::Scale(1.0, one(a[0], number_or_percent)?, 1.0),
        ("scalez", 1) => T::Scale(1.0, 1.0, one(a[0], number_or_percent)?),
        ("scale3d", 3) => T::Scale(
            one(a[0], number_or_percent)?,
            one(a[1], number_or_percent)?,
            one(a[2], number_or_percent)?,
        ),
        ("rotate" | "rotatez", 1) => T::Rotate(one(a[0], angle)?),
        ("rotatex", 1) => T::Rotate3d(1.0, 0.0, 0.0, one(a[0], angle)?),
        ("rotatey", 1) => T::Rotate3d(0.0, 1.0, 0.0, one(a[0], angle)?),
        ("rotate3d", 4) => T::Rotate3d(num(0)?, num(1)?, num(2)?, one(a[3], angle)?),
        ("skew", 1) => T::Skew(one(a[0], angle)?, 0.0),
        ("skew", 2) => T::Skew(one(a[0], angle)?, one(a[1], angle)?),
        ("skewx", 1) => T::Skew(one(a[0], angle)?, 0.0),
        ("skewy", 1) => T::Skew(0.0, one(a[0], angle)?),
        ("perspective", 1) => {
            let mut i = Input::new(a[0]);
            if i.expect_ident("none") && i.is_exhausted() {
                T::Perspective(None)
            } else {
                let l = one(a[0], parse_length)?;
                if l.is_negative() {
                    return None;
                }
                T::Perspective(Some(l))
            }
        }
        _ => return None,
    })
}

/// `none | <transform-list>`.
fn parse_transform_list(input: &mut Input<'_>) -> Option<Vec<TransformFunction<SpecifiedLP>>> {
    if input.expect_ident("none") {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    while let Some(f) = input.try_parse(|i| i.function()) {
        let t = transform_function(f)?;
        if out.len() < MAX_FUNCTIONS {
            out.push(t);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// `none | <length-percentage> [ <length-percentage> <length>? ]?`.
fn parse_translate(
    input: &mut Input<'_>,
) -> Option<Option<(SpecifiedLP, SpecifiedLP, SpecifiedLP)>> {
    if input.expect_ident("none") {
        return Some(None);
    }
    let x = parse_length_percentage(input)?;
    let y = input.try_parse(parse_length_percentage);
    let z = if y.is_some() {
        input.try_parse(parse_length)
    } else {
        None
    };
    Some(Some((x, y.unwrap_or_else(zero), z.unwrap_or_else(zero))))
}

/// `none | <angle> | [ x | y | z | <number>{3} ] && <angle>`.
fn parse_rotate(input: &mut Input<'_>) -> Option<Option<Rotate>> {
    if input.expect_ident("none") {
        return Some(None);
    }
    let axis = |i: &mut Input<'_>| -> Option<(f32, f32, f32)> {
        if let Some(k) = i.try_parse(|i| {
            Some(match i.ident()?.to_ascii_lowercase().as_str() {
                "x" => (1.0, 0.0, 0.0),
                "y" => (0.0, 1.0, 0.0),
                "z" => (0.0, 0.0, 1.0),
                _ => return None,
            })
        }) {
            return Some(k);
        }
        i.try_parse(|i| Some((parse_number(i)?, parse_number(i)?, parse_number(i)?)))
    };
    let (ax, ang) = if let Some(a) = input.try_parse(angle) {
        (input.try_parse(axis), a)
    } else {
        let ax = axis(input)?;
        (Some(ax), angle(input)?)
    };
    let (x, y, z) = ax.unwrap_or((0.0, 0.0, 1.0));
    Some(Some(Rotate {
        x,
        y,
        z,
        angle: ang,
    }))
}

/// `none | [ <number> | <percentage> ]{1,3}`.
fn parse_scale(input: &mut Input<'_>) -> Option<Option<(f32, f32, f32)>> {
    if input.expect_ident("none") {
        return Some(None);
    }
    let x = number_or_percent(input)?;
    let y = input.try_parse(number_or_percent);
    let z = if y.is_some() {
        input.try_parse(number_or_percent)
    } else {
        None
    };
    Some(Some((x, y.unwrap_or(x), z.unwrap_or(1.0))))
}

/// `<position> <length>?` (`transform-origin`).
fn parse_origin(input: &mut Input<'_>) -> Option<(SpecifiedPosition, SpecifiedLP)> {
    let p = parse_position(input, false)?;
    let z = input.try_parse(parse_length).unwrap_or_else(zero);
    Some((p, z))
}

/// `auto || <ratio>`.
fn parse_aspect_ratio(input: &mut Input<'_>) -> Option<AspectRatio> {
    let mut auto = false;
    let mut ratio: Option<Option<f32>> = None;
    for _ in 0..2 {
        if !auto && input.expect_ident("auto") {
            auto = true;
            continue;
        }
        if ratio.is_none()
            && let Some(r) = input.try_parse(|i| {
                let w = parse_number(i).filter(|n| *n >= 0.0)?;
                let h = if i.delim('/') {
                    parse_number(i).filter(|n| *n >= 0.0)?
                } else {
                    1.0
                };
                Some((w, h))
            })
        {
            let (w, h) = r;
            ratio = Some((w > 0.0 && h > 0.0 && (w / h).is_finite()).then_some(w / h));
            continue;
        }
        break;
    }
    if !auto && ratio.is_none() {
        return None;
    }
    Some(AspectRatio {
        auto,
        ratio: ratio.flatten(),
    })
}

fn kw<T: Copy>(input: &mut Input<'_>, table: &[(&str, T)]) -> Option<T> {
    input.try_parse(|i| {
        let id = i.ident()?;
        table
            .iter()
            .find(|(n, _)| id.eq_ignore_ascii_case(n))
            .map(|(_, v)| *v)
    })
}

/// `auto | rect( <top>, <right>, <bottom>, <left> )` (commas optional,
/// each `<length> | auto`). CSS 2 §11.1.2.
fn parse_clip(input: &mut Input<'_>) -> Option<Option<[Option<SpecifiedLP>; 4]>> {
    if input.expect_ident("auto") {
        return Some(None);
    }
    let f = input.try_parse(|i| i.function().filter(|f| f.name.eq_ignore_ascii_case("rect")))?;
    let mut a = Input::new(&f.arguments);
    let mut out: [Option<SpecifiedLP>; 4] = [None, None, None, None];
    for (k, slot) in out.iter_mut().enumerate() {
        if k > 0 {
            a.comma();
        }
        if a.expect_ident("auto") {
            continue;
        }
        *slot = Some(parse_length(&mut a)?);
    }
    a.is_exhausted().then_some(Some(out))
}

/// Parses a complete longhand value of this module.
pub(crate) fn parse_longhand(id: LonghandId, input: &mut Input<'_>) -> Option<TransformValue> {
    let v = match id {
        L::Transform => TransformValue::List(parse_transform_list(input)?),
        L::Translate => TransformValue::Translate(parse_translate(input)?),
        L::Rotate => TransformValue::Rotate(parse_rotate(input)?),
        L::Scale => TransformValue::Scale(parse_scale(input)?),
        L::TransformOrigin => {
            let (p, z) = parse_origin(input)?;
            TransformValue::Origin(p, z)
        }
        L::TransformBox => TransformValue::Box(kw(
            input,
            &[
                ("content-box", TransformBox::ContentBox),
                ("border-box", TransformBox::BorderBox),
                ("fill-box", TransformBox::FillBox),
                ("stroke-box", TransformBox::StrokeBox),
                ("view-box", TransformBox::ViewBox),
            ],
        )?),
        L::AspectRatio => TransformValue::AspectRatio(parse_aspect_ratio(input)?),
        L::ObjectFit => TransformValue::ObjectFit(kw(
            input,
            &[
                ("fill", ObjectFit::Fill),
                ("contain", ObjectFit::Contain),
                ("cover", ObjectFit::Cover),
                ("none", ObjectFit::None),
                ("scale-down", ObjectFit::ScaleDown),
            ],
        )?),
        L::ObjectPosition => TransformValue::ObjectPosition(parse_position(input, true)?),
        L::Clip => TransformValue::Clip(parse_clip(input)?),
        _ => return None,
    };
    input.is_exhausted().then_some(v)
}

// ------------------------------------------------------------------ computation

fn finite(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-1.0e7, 1.0e7)
    } else {
        0.0
    }
}

fn lp(l: &SpecifiedLP, ctx: &Context) -> LengthPercentage {
    let v = l.compute(ctx);
    LengthPercentage {
        px: finite(v.px),
        fraction: finite(v.fraction),
    }
}

fn compute_function(f: &TransformFunction<SpecifiedLP>, ctx: &Context) -> TransformFunction {
    use TransformFunction as T;
    match f {
        T::Matrix(m) => T::Matrix(m.map(finite)),
        T::Matrix3d(m) => T::Matrix3d(m.map(finite)),
        T::Translate(x, y, z) => T::Translate(lp(x, ctx), lp(y, ctx), lp(z, ctx)),
        T::Scale(x, y, z) => T::Scale(finite(*x), finite(*y), finite(*z)),
        T::Rotate(a) => T::Rotate(finite(*a)),
        T::Rotate3d(x, y, z, a) => T::Rotate3d(finite(*x), finite(*y), finite(*z), finite(*a)),
        T::Skew(a, b) => T::Skew(finite(*a), finite(*b)),
        T::Perspective(p) => T::Perspective(p.as_ref().map(|l| lp(l, ctx))),
    }
}

/// Applies a specified value of longhand `id`.
pub(crate) fn apply(id: LonghandId, v: &TransformValue, ctx: &Context, cv: &mut ComputedValues) {
    match (id, v) {
        (L::AspectRatio, TransformValue::AspectRatio(a)) => cv.aspect_ratio = *a,
        (L::ObjectFit, TransformValue::ObjectFit(f)) => cv.object_fit = *f,
        (L::Clip, TransformValue::Clip(c)) => {
            let e = |v: &Option<SpecifiedLP>| v.as_ref().map(|l| lp(l, ctx).px);
            cv.clip = c.as_ref().map(|c| crate::computed::ClipRect {
                top: e(&c[0]),
                right: e(&c[1]),
                bottom: e(&c[2]),
                left: e(&c[3]),
            });
        }
        (L::ObjectPosition, TransformValue::ObjectPosition(p)) => {
            cv.object_position = (p.0.compute(ctx), p.1.compute(ctx));
        }
        (L::Transform, TransformValue::List(list)) => {
            let out: Vec<TransformFunction> =
                list.iter().map(|f| compute_function(f, ctx)).collect();
            if cv.transforms.transform != out {
                Arc::make_mut(&mut cv.transforms).transform = out;
            }
        }
        (L::Translate, TransformValue::Translate(t)) => {
            let out = t
                .as_ref()
                .map(|(x, y, z)| (lp(x, ctx), lp(y, ctx), lp(z, ctx).px));
            if cv.transforms.translate != out {
                Arc::make_mut(&mut cv.transforms).translate = out;
            }
        }
        (L::Rotate, TransformValue::Rotate(r)) if cv.transforms.rotate != *r => {
            Arc::make_mut(&mut cv.transforms).rotate = *r;
        }
        (L::Scale, TransformValue::Scale(s)) if cv.transforms.scale != *s => {
            Arc::make_mut(&mut cv.transforms).scale = *s;
        }
        (L::TransformOrigin, TransformValue::Origin(p, z)) => {
            let out = (p.0.compute(ctx), p.1.compute(ctx), lp(z, ctx).px);
            if cv.transforms.origin != out {
                Arc::make_mut(&mut cv.transforms).origin = out;
            }
        }
        (L::TransformBox, TransformValue::Box(b)) if cv.transforms.transform_box != *b => {
            Arc::make_mut(&mut cv.transforms).transform_box = *b;
        }
        _ => {}
    }
}

/// Copies longhand `id` from `src` to `dst` (`inherit` / `initial`).
/// Returns whether `id` belongs to this module.
pub(crate) fn copy_field(id: LonghandId, src: &ComputedValues, dst: &mut ComputedValues) -> bool {
    match id {
        L::AspectRatio => dst.aspect_ratio = src.aspect_ratio,
        L::ObjectFit => dst.object_fit = src.object_fit,
        L::ObjectPosition => dst.object_position = src.object_position,
        L::Clip => dst.clip = src.clip,
        L::Transform
        | L::Translate
        | L::Rotate
        | L::Scale
        | L::TransformOrigin
        | L::TransformBox => {
            if Arc::ptr_eq(&src.transforms, &dst.transforms) {
                return true;
            }
            let s = &src.transforms;
            let d = Arc::make_mut(&mut dst.transforms);
            match id {
                L::Transform => d.transform = s.transform.clone(),
                L::Translate => d.translate = s.translate,
                L::Rotate => d.rotate = s.rotate,
                L::Scale => d.scale = s.scale,
                L::TransformOrigin => d.origin = s.origin,
                _ => d.transform_box = s.transform_box,
            }
        }
        _ => return false,
    }
    true
}

/// Parses the text of a `transform` value (`none` or a transform list) and
/// computes it with the initial values of what relative lengths refer to.
pub fn parse_transform_text(text: &str) -> Option<Vec<TransformFunction>> {
    let values = rustomium_css_parser::parse_component_values(text).output;
    let mut input = Input::new(&values);
    let list = parse_transform_list(&mut input)?;
    let ctx = Context::default();
    input
        .is_exhausted()
        .then(|| list.iter().map(|f| compute_function(f, &ctx)).collect())
}

// ------------------------------------------------------------------ serialization

fn num(v: f32) -> String {
    let r = (v * 10000.0).round() / 10000.0;
    let s = format!("{r}");
    if s == "-0" { "0".to_owned() } else { s }
}

/// Serializes a computed `transform` as written (`none` when empty); the
/// resolved `matrix()` form of `getComputedStyle` needs the box size.
pub fn serialize_transform(list: &[TransformFunction]) -> String {
    if list.is_empty() {
        return "none".into();
    }
    let lp = |l: LengthPercentage| match (l.px != 0.0, l.fraction != 0.0) {
        (_, false) => format!("{}px", num(crate::values::unzoom(l.px))),
        (false, true) => format!("{}%", num(l.fraction * 100.0)),
        (true, true) => format!(
            "calc({}% + {}px)",
            num(l.fraction * 100.0),
            num(crate::values::unzoom(l.px))
        ),
    };
    let parts: Vec<String> = list
        .iter()
        .map(|f| match f {
            TransformFunction::Matrix(m) => {
                let v: Vec<String> = m.iter().map(|x| num(*x)).collect();
                format!("matrix({})", v.join(", "))
            }
            TransformFunction::Matrix3d(m) => {
                let v: Vec<String> = m.iter().map(|x| num(*x)).collect();
                format!("matrix3d({})", v.join(", "))
            }
            TransformFunction::Translate(x, y, z) => {
                if z.px == 0.0 && z.fraction == 0.0 {
                    format!("translate({}, {})", lp(*x), lp(*y))
                } else {
                    format!("translate3d({}, {}, {})", lp(*x), lp(*y), lp(*z))
                }
            }
            TransformFunction::Scale(x, y, z) => {
                if *z == 1.0 {
                    format!("scale({}, {})", num(*x), num(*y))
                } else {
                    format!("scale3d({}, {}, {})", num(*x), num(*y), num(*z))
                }
            }
            TransformFunction::Rotate(a) => format!("rotate({}deg)", num(*a)),
            TransformFunction::Rotate3d(x, y, z, a) => {
                format!(
                    "rotate3d({}, {}, {}, {}deg)",
                    num(*x),
                    num(*y),
                    num(*z),
                    num(*a)
                )
            }
            TransformFunction::Skew(a, b) => format!("skew({}deg, {}deg)", num(*a), num(*b)),
            TransformFunction::Perspective(p) => match p {
                Some(l) => format!("perspective({})", lp(*l)),
                None => "perspective(none)".into(),
            },
        })
        .collect();
    parts.join(" ")
}

/// Serializes `aspect-ratio`.
pub fn serialize_aspect_ratio(a: AspectRatio) -> String {
    match (a.auto, a.ratio) {
        (true, None) => "auto".into(),
        (false, None) => "auto".into(),
        (auto, Some(r)) => {
            let s = format!("{} / 1", num(r));
            if auto { format!("auto {s}") } else { s }
        }
    }
}
