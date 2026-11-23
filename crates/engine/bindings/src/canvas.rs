//! Canvas 2D (HTML §4.12.5): `<canvas>` contexts, `OffscreenCanvas`,
//! `Path2D`, gradients, patterns, `ImageData` and `ImageBitmap`.
//!
//! The script-facing API is written in JavaScript ([`CANVAS_PRELUDE`]: the
//! interfaces, WebIDL argument conversion, exceptions and the attribute
//! values scripts read back). Drawing happens in [`rustomium_canvas`]: each
//! canvas bitmap is a [`Context2d`] held by a native handle (a host object
//! whose payload owns it), created by the prelude through the natives here.
//!
//! The bitmaps of `<canvas>` elements are registered in the binding state
//! ([`CanvasRegistry`], weakly), from which the embedder takes
//! [`canvas_image`] snapshots to paint the element like an image and learns
//! when to repaint ([`take_canvas_changes`]).
//!
//! The prelude is loaded lazily (see `workers::lazy`): on first use of one
//! of its globals or of `HTMLCanvasElement.prototype.getContext` & co.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use oxide_js::vm::object::{ArrayBufferData, HostClass, HostData, HostPayload, ObjectKind};
use oxide_js::vm::{CallCtx, JsResult, Value, Vm};
use rustomium_canvas::path::{PathBuilder, PathError};
use rustomium_canvas::{
    CanvasGradient, CanvasImage, CanvasPaint, CanvasPattern, CompositeOp, Context2d, FillRule,
    GradientGeometry, IDENTITY, LineCap, LineJoin, Matrix, Smoothing,
};
use rustomium_dom::NodeId;
use rustomium_text::FontContext;

/// The script-facing implementation, in JavaScript.
pub const CANVAS_PRELUDE: &str = include_str!("canvas.js");

/// Canvas bitmaps of `<canvas>` elements (weak: a bitmap lives while its
/// context or handle is reachable from script).
#[derive(Debug, Default)]
pub struct CanvasRegistry {
    canvases: HashMap<NodeId, Weak<RefCell<Context2d>>>,
    /// Last painted version per element.
    painted: HashMap<NodeId, u64>,
}

static CTX_CLASS: HostClass = HostClass {
    name: "CanvasBitmap",
    parent: None,
    exotic: None,
};
static PATH_CLASS: HostClass = HostClass {
    name: "CanvasPathData",
    parent: None,
    exotic: None,
};
static GRADIENT_CLASS: HostClass = HostClass {
    name: "CanvasGradientData",
    parent: None,
    exotic: None,
};
static PATTERN_CLASS: HostClass = HostClass {
    name: "CanvasPatternData",
    parent: None,
    exotic: None,
};
static BITMAP_CLASS: HostClass = HostClass {
    name: "ImageBitmapData",
    parent: None,
    exotic: None,
};

#[derive(Debug)]
struct CtxPayload(Rc<RefCell<Context2d>>);
impl HostPayload for CtxPayload {}

#[derive(Debug)]
struct PathPayload(Rc<RefCell<PathBuilder>>);
impl HostPayload for PathPayload {}

#[derive(Debug)]
struct GradientPayload(Rc<RefCell<CanvasGradient>>);
impl HostPayload for GradientPayload {}

#[derive(Debug)]
struct PatternPayload(Rc<RefCell<CanvasPattern>>);
impl HostPayload for PatternPayload {}

#[derive(Debug)]
struct BitmapPayload(RefCell<Option<CanvasImage>>);
impl HostPayload for BitmapPayload {}

fn new_handle(vm: &mut Vm, class: &'static HostClass, payload: Box<dyn HostPayload>) -> Value {
    let mut hd = HostData::new(class);
    hd.payload = Some(payload);
    let proto = vm.current_realm().intrinsics.object_prototype;
    Value::Object(vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd))))
}

fn ctx_of(vm: &Vm, v: &Value) -> Option<Rc<RefCell<Context2d>>> {
    let Value::Object(o) = v else { return None };
    vm.host_data(*o)?
        .payload::<CtxPayload>()
        .map(|p| p.0.clone())
}

fn path_of(vm: &Vm, v: &Value) -> Option<Rc<RefCell<PathBuilder>>> {
    let Value::Object(o) = v else { return None };
    vm.host_data(*o)?
        .payload::<PathPayload>()
        .map(|p| p.0.clone())
}

fn gradient_of(vm: &Vm, v: &Value) -> Option<Rc<RefCell<CanvasGradient>>> {
    let Value::Object(o) = v else { return None };
    vm.host_data(*o)?
        .payload::<GradientPayload>()
        .map(|p| p.0.clone())
}

fn pattern_of(vm: &Vm, v: &Value) -> Option<Rc<RefCell<CanvasPattern>>> {
    let Value::Object(o) = v else { return None };
    vm.host_data(*o)?
        .payload::<PatternPayload>()
        .map(|p| p.0.clone())
}

fn bitmap_of(vm: &Vm, v: &Value) -> Option<Option<CanvasImage>> {
    let Value::Object(o) = v else { return None };
    vm.host_data(*o)?
        .payload::<BitmapPayload>()
        .map(|p| p.0.borrow().clone())
}

fn num(vm: &mut Vm, c: &CallCtx<'_>, i: usize) -> JsResult<f64> {
    vm.to_number(&c.arg(i))
}

fn nums<const N: usize>(vm: &mut Vm, c: &CallCtx<'_>, from: usize) -> JsResult<[f64; N]> {
    let mut out = [0.0; N];
    for (k, v) in out.iter_mut().enumerate() {
        *v = num(vm, c, from + k)?;
    }
    Ok(out)
}

fn string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

fn dim(v: f64) -> u32 {
    if v.is_finite() && v >= 0.0 {
        v.min(f64::from(u32::MAX)) as u32
    } else {
        0
    }
}

thread_local! {
    /// Fonts for contexts without an embedder (workers, tests).
    static FALLBACK_FONTS: RefCell<Option<FontContext>> = const { RefCell::new(None) };
}

fn with_fonts<R>(vm: &Vm, f: impl FnOnce(&mut FontContext) -> R) -> R {
    if let Some(host) = crate::view::host_of(vm)
        && let Some(fonts) = host.font_context()
    {
        return f(&mut fonts.borrow_mut());
    }
    FALLBACK_FONTS.with(|cell| {
        let mut cell = cell.borrow_mut();
        let fonts = cell.get_or_insert_with(FontContext::bundled_only);
        f(fonts)
    })
}

fn array_buffer(vm: &mut Vm, bytes: Vec<u8>) -> Value {
    let proto = vm.current_realm().intrinsics.array_buffer_prototype;
    Value::Object(vm.new_object_with(
        Some(proto),
        ObjectKind::ArrayBuffer(Box::new(ArrayBufferData {
            bytes: Some(bytes),
            max_len: None,
            shared: false,
            detach_key: Value::Undefined,
        })),
    ))
}

/// The bytes of an ArrayBuffer argument, from `offset`, `len` bytes.
fn buffer_bytes(vm: &Vm, v: &Value, offset: usize, len: usize) -> Option<Vec<u8>> {
    let Value::Object(o) = v else { return None };
    match &vm.obj(*o).kind {
        ObjectKind::ArrayBuffer(b) => {
            let bytes = b.bytes.as_ref()?;
            bytes
                .get(offset..offset.checked_add(len)?)
                .map(<[u8]>::to_vec)
        }
        _ => None,
    }
}

fn mark_changed(vm: &Vm) {
    crate::state::env(vm).canvas_dirty.set(true);
}

// ------------------------------------------------------------ handles

/// `N.newBitmap(w, h)`: a new canvas bitmap (and its 2D state).
fn n_new_bitmap(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let w = dim(num(vm, c, 0)?);
    let h = dim(num(vm, c, 1)?);
    let ctx = Rc::new(RefCell::new(Context2d::new(w, h)));
    Ok(new_handle(vm, &CTX_CLASS, Box::new(CtxPayload(ctx))))
}

/// `N.bind(handle, element)`: the bitmap is the one `element` displays.
fn n_bind(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let (Some(ctx), Some(node)) = (
        ctx_of(vm, &c.arg(0)),
        crate::rt::wrap::node_of_value(vm, &c.arg(1)),
    ) else {
        return Ok(Value::Undefined);
    };
    let env = crate::state::env(vm);
    env.canvases
        .borrow_mut()
        .canvases
        .insert(node, Rc::downgrade(&ctx));
    env.canvas_dirty.set(true);
    Ok(Value::Undefined)
}

/// `N.resize(handle, w, h)`: new dimensions (clears and resets).
fn n_resize(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(ctx) = ctx_of(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let w = dim(num(vm, c, 1)?);
    let h = dim(num(vm, c, 2)?);
    ctx.borrow_mut().set_size(w, h);
    mark_changed(vm);
    Ok(Value::Bool(ctx.borrow().has_bitmap()))
}

/// `N.reset(handle)`.
fn n_reset(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(ctx) = ctx_of(vm, &c.arg(0)) {
        ctx.borrow_mut().reset();
        mark_changed(vm);
    }
    Ok(Value::Undefined)
}

/// `N.save(handle)` / `N.restore(handle)`.
fn n_save(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(ctx) = ctx_of(vm, &c.arg(0)) {
        ctx.borrow_mut().save();
    }
    Ok(Value::Undefined)
}

fn n_restore(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Bool(
        ctx_of(vm, &c.arg(0)).is_some_and(|ctx| ctx.borrow_mut().restore()),
    ))
}

/// `N.xform(handle, kind, a, b, c, d, e, f)`: 0 transform, 1 setTransform,
/// 2 scale(a, b), 3 rotate(a), 4 translate(a, b).
fn n_xform(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(ctx) = ctx_of(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let kind = num(vm, c, 1)? as u32;
    let m: [f64; 6] = nums(vm, c, 2)?;
    let mut ctx = ctx.borrow_mut();
    match kind {
        0 => ctx.transform(m),
        1 => ctx.set_transform(m),
        2 => ctx.scale(m[0], m[1]),
        3 => ctx.rotate(m[0]),
        _ => ctx.translate(m[0], m[1]),
    }
    Ok(Value::Undefined)
}

/// `N.getTransform(handle)` → `[a, b, c, d, e, f]`.
fn n_get_transform(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let m = ctx_of(vm, &c.arg(0)).map_or(IDENTITY, |ctx| ctx.borrow().state.transform);
    let vals = m.iter().map(|&v| Value::Number(v)).collect();
    Ok(Value::Object(vm.new_array(vals)))
}

/// `N.set(handle, key, value)`: sets a drawing-state member from an
/// already validated value. Returns the canonical value (colours and
/// fonts serialized) or `null` if the value is invalid.
fn n_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(ctx) = ctx_of(vm, &c.arg(0)) else {
        return Ok(Value::Null);
    };
    let key = string(vm, &c.arg(1))?;
    let v = c.arg(2);
    let mut cx = ctx.borrow_mut();
    let s = &mut cx.state;
    match key.as_str() {
        "alpha" => s.alpha = vm.to_number(&v)?,
        "op" => {
            let k = string(vm, &v)?;
            match CompositeOp::parse(&k) {
                Some(op) => s.op = op,
                None => return Ok(Value::Null),
            }
        }
        "lineWidth" => s.line.width = vm.to_number(&v)?,
        "miterLimit" => s.line.miter_limit = vm.to_number(&v)?,
        "dashOffset" => s.line.dash_offset = vm.to_number(&v)?,
        "lineCap" => {
            s.line.cap = match string(vm, &v)?.as_str() {
                "round" => LineCap::Round,
                "square" => LineCap::Square,
                _ => LineCap::Butt,
            }
        }
        "lineJoin" => {
            s.line.join = match string(vm, &v)?.as_str() {
                "round" => LineJoin::Round,
                "bevel" => LineJoin::Bevel,
                _ => LineJoin::Miter,
            }
        }
        "shadowX" => s.shadow_x = vm.to_number(&v)?,
        "shadowY" => s.shadow_y = vm.to_number(&v)?,
        "shadowBlur" => s.shadow_blur = vm.to_number(&v)?,
        "smoothing" => {
            s.smoothing = match string(vm, &v)?.as_str() {
                "off" => Smoothing::Off,
                "high" => Smoothing::Bicubic,
                _ => Smoothing::Bilinear,
            }
        }
        "align" => {
            if let Some(a) = rustomium_canvas::text::TextAlign::parse(&string(vm, &v)?) {
                s.align = a;
            }
        }
        "baseline" => {
            if let Some(b) = rustomium_canvas::text::TextBaseline::parse(&string(vm, &v)?) {
                s.baseline = b;
            }
        }
        "rtl" => s.rtl = v.to_boolean(),
        "letterSpacing" => s.letter_spacing = vm.to_number(&v)?,
        "font" => {
            let text = string(vm, &v)?;
            let base = vm.to_number(&c.arg(3))?;
            let base = if base.is_finite() && base > 0.0 {
                base
            } else {
                10.0
            };
            return Ok(match rustomium_canvas::font::parse_font(&text, base) {
                Some(f) => {
                    let out = f.serialize();
                    s.font = f;
                    Value::str(&out)
                }
                None => Value::Null,
            });
        }
        "fillColor" | "strokeColor" | "shadowColor" => {
            let text = string(vm, &v)?;
            let current = current_color(vm, &c.arg(3))?;
            let Some(col) = rustomium_canvas::color::parse_color(&text, current) else {
                return Ok(Value::Null);
            };
            let paint = CanvasPaint::Solid(rustomium_canvas::color::to_f32(col));
            match key.as_str() {
                "fillColor" => s.fill = paint,
                "strokeColor" => s.stroke = paint,
                _ => s.shadow_color = col,
            }
            return Ok(Value::str(&rustomium_canvas::color::serialize_color(col)));
        }
        "fillPaint" | "strokePaint" => {
            let paint = if let Some(g) = gradient_of(vm, &v) {
                CanvasPaint::Gradient(std::sync::Arc::new(g.borrow().clone()))
            } else if let Some(p) = pattern_of(vm, &v) {
                CanvasPaint::Pattern(std::sync::Arc::new(p.borrow().clone()))
            } else {
                return Ok(Value::Null);
            };
            if key == "fillPaint" {
                s.fill = paint;
            } else {
                s.stroke = paint;
            }
        }
        _ => return Ok(Value::Null),
    }
    Ok(Value::Bool(true))
}

/// `currentcolor` for colour parsing: an `[r, g, b, a]` array (0–255) or
/// opaque black.
fn current_color(vm: &mut Vm, v: &Value) -> JsResult<[u8; 4]> {
    let Value::Object(o) = v else {
        return Ok([0, 0, 0, 255]);
    };
    let mut out = [0u8; 4];
    for (i, slot) in out.iter_mut().enumerate() {
        let x = vm.get(*o, &oxide_js::vm::PropertyKey::from(i as u32), v)?;
        *slot = vm.to_number(&x)?.clamp(0.0, 255.0) as u8;
    }
    Ok(out)
}

/// `N.parseColor(text)` → serialized colour or `null`.
fn n_parse_color(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let text = string(vm, &c.arg(0))?;
    Ok(
        match rustomium_canvas::color::parse_color(&text, [0, 0, 0, 255]) {
            Some(col) => Value::str(&rustomium_canvas::color::serialize_color(col)),
            None => Value::Null,
        },
    )
}

/// `N.setDash(handle, list)`: an already validated dash list.
fn n_set_dash(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(ctx) = ctx_of(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let list = c.arg(1);
    let mut dashes = Vec::new();
    if let Value::Object(o) = &list {
        let len = vm.get(*o, &oxide_js::vm::PropertyKey::from_static("length"), &list)?;
        let len = vm.to_number(&len)?.clamp(0.0, 1e6) as u32;
        for i in 0..len {
            let x = vm.get(*o, &oxide_js::vm::PropertyKey::from(i), &list)?;
            dashes.push(vm.to_number(&x)?);
        }
    }
    let mut ctx = ctx.borrow_mut();
    ctx.state.dash_list.clone_from(&dashes);
    if dashes.len() % 2 == 1 {
        let copy = dashes.clone();
        dashes.extend(copy);
    }
    ctx.state.line.dashes = dashes;
    Ok(Value::Undefined)
}

// ------------------------------------------------------------ paths

enum PathTarget {
    Ctx(Rc<RefCell<Context2d>>),
    Path(Rc<RefCell<PathBuilder>>),
}

fn path_target(vm: &Vm, v: &Value) -> Option<PathTarget> {
    if let Some(c) = ctx_of(vm, v) {
        return Some(PathTarget::Ctx(c));
    }
    path_of(vm, v).map(PathTarget::Path)
}

fn with_path<R>(t: &PathTarget, f: impl FnOnce(&mut PathBuilder, &Matrix) -> R) -> R {
    match t {
        PathTarget::Ctx(c) => {
            let mut c = c.borrow_mut();
            let m = c.state.transform;
            f(&mut c.path, &m)
        }
        PathTarget::Path(p) => f(&mut p.borrow_mut(), &IDENTITY),
    }
}

/// `N.path(target, op, ...args)`: a path-building method on a context's
/// current path or a `Path2D`. Returns `false` for a negative radius
/// (`IndexSizeError`).
fn n_path(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(t) = path_target(vm, &c.arg(0)) else {
        return Ok(Value::Bool(true));
    };
    let op = num(vm, c, 1)? as u32;
    let a: [f64; 8] = nums(vm, c, 2)?;
    let ok = with_path(&t, |p, m| -> Result<(), PathError> {
        match op {
            0 => p.move_to(m, a[0], a[1]),
            1 => p.line_to(m, a[0], a[1]),
            2 => p.close_path(),
            3 => p.quadratic_curve_to(m, a[0], a[1], a[2], a[3]),
            4 => p.bezier_curve_to(m, a[0], a[1], a[2], a[3], a[4], a[5]),
            5 => p.arc_to(m, a[0], a[1], a[2], a[3], a[4])?,
            6 => p.arc(m, a[0], a[1], a[2], a[3], a[4], a[5] != 0.0)?,
            7 => p.ellipse(m, a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7] != 0.0)?,
            8 => p.rect(m, a[0], a[1], a[2], a[3]),
            9 => p.clear(),
            _ => {}
        }
        Ok(())
    });
    Ok(Value::Bool(ok.is_ok()))
}

/// `N.roundRect(target, x, y, w, h, [ulx, uly, urx, ury, lrx, lry, llx, lly])`.
fn n_round_rect(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(t) = path_target(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let r: [f64; 4] = nums(vm, c, 1)?;
    let radii = c.arg(5);
    let mut v = [0.0f64; 8];
    if let Value::Object(o) = &radii {
        for (i, slot) in v.iter_mut().enumerate() {
            let x = vm.get(*o, &oxide_js::vm::PropertyKey::from(i as u32), &radii)?;
            *slot = vm.to_number(&x)?;
        }
    }
    let corners = [(v[0], v[1]), (v[2], v[3]), (v[4], v[5]), (v[6], v[7])];
    with_path(&t, |p, m| p.round_rect(m, r[0], r[1], r[2], r[3], corners));
    Ok(Value::Undefined)
}

/// `N.newPath(source)`: a `Path2D` path, copied from another path handle,
/// parsed from SVG path data (a string) or empty.
fn n_new_path(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let src = c.arg(0);
    let builder = if let Some(p) = path_of(vm, &src) {
        p.borrow().clone()
    } else if let Value::String(s) = &src {
        let path = rustomium_canvas::parse_svg_path(&s.to_rust_string());
        let mut b = PathBuilder::new();
        b.add_path(&IDENTITY, &path, &IDENTITY);
        b
    } else {
        PathBuilder::new()
    };
    Ok(new_handle(
        vm,
        &PATH_CLASS,
        Box::new(PathPayload(Rc::new(RefCell::new(builder)))),
    ))
}

/// `N.addPath(path, other, a, b, c, d, e, f)`.
fn n_add_path(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let (Some(p), Some(o)) = (path_of(vm, &c.arg(0)), path_of(vm, &c.arg(1))) else {
        return Ok(Value::Undefined);
    };
    let m: [f64; 6] = nums(vm, c, 2)?;
    if !m.iter().all(|v| v.is_finite()) {
        return Ok(Value::Undefined);
    }
    let other = o.borrow().path.clone();
    p.borrow_mut().add_path(&IDENTITY, &other, &m);
    Ok(Value::Undefined)
}

fn user_path(vm: &Vm, v: &Value) -> Option<rustomium_canvas::CanvasPath> {
    path_of(vm, v).map(|p| p.borrow().path.clone())
}

fn rule(v: &Value) -> FillRule {
    if v.to_boolean() {
        FillRule::EvenOdd
    } else {
        FillRule::NonZero
    }
}

// ------------------------------------------------------------ drawing

/// `N.rect(handle, op, x, y, w, h)`: 0 fillRect, 1 strokeRect, 2 clearRect.
fn n_rect(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(ctx) = ctx_of(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let op = num(vm, c, 1)? as u32;
    let r: [f64; 4] = nums(vm, c, 2)?;
    {
        let mut ctx = ctx.borrow_mut();
        match op {
            0 => ctx.fill_rect(r[0], r[1], r[2], r[3]),
            1 => ctx.stroke_rect(r[0], r[1], r[2], r[3]),
            _ => ctx.clear_rect(r[0], r[1], r[2], r[3]),
        }
    }
    mark_changed(vm);
    Ok(Value::Undefined)
}

/// `N.draw(handle, op, path, evenodd)`: 0 fill, 1 stroke, 2 clip
/// (`path` is a `Path2D` handle or null for the current path).
fn n_draw(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(ctx) = ctx_of(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let op = num(vm, c, 1)? as u32;
    let path = user_path(vm, &c.arg(2));
    let r = rule(&c.arg(3));
    {
        let mut ctx = ctx.borrow_mut();
        match op {
            0 => ctx.fill(path.as_ref(), r),
            1 => ctx.stroke(path.as_ref()),
            _ => ctx.clip(path.as_ref(), r),
        }
    }
    if op != 2 {
        mark_changed(vm);
    }
    Ok(Value::Undefined)
}

/// `N.hit(handle, stroke, path, x, y, evenodd)`: isPointInPath /
/// isPointInStroke.
fn n_hit(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(ctx) = ctx_of(vm, &c.arg(0)) else {
        return Ok(Value::Bool(false));
    };
    let stroke = c.arg(1).to_boolean();
    let path = user_path(vm, &c.arg(2));
    let x = num(vm, c, 3)?;
    let y = num(vm, c, 4)?;
    let r = rule(&c.arg(5));
    let ctx = ctx.borrow();
    Ok(Value::Bool(if stroke {
        ctx.is_point_in_stroke(path.as_ref(), x, y)
    } else {
        ctx.is_point_in_path(path.as_ref(), x, y, r)
    }))
}

/// `N.text(handle, text, x, y, maxWidth, stroke)` (`maxWidth` undefined
/// when absent).
fn n_text(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(ctx) = ctx_of(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let text = string(vm, &c.arg(1))?;
    let x = num(vm, c, 2)?;
    let y = num(vm, c, 3)?;
    let max = match c.arg(4) {
        Value::Undefined => None,
        v => Some(vm.to_number(&v)?),
    };
    let stroke = c.arg(5).to_boolean();
    with_fonts(vm, |fonts| {
        ctx.borrow_mut().draw_text(fonts, &text, x, y, max, stroke);
    });
    mark_changed(vm);
    Ok(Value::Undefined)
}

/// `N.measure(handle, text)` → the `TextMetrics` values in IDL order.
fn n_measure(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(ctx) = ctx_of(vm, &c.arg(0)) else {
        return Ok(Value::Null);
    };
    let text = string(vm, &c.arg(1))?;
    let m = with_fonts(vm, |fonts| ctx.borrow().measure_text(fonts, &text));
    let vals = [
        m.width,
        m.actual_left,
        m.actual_right,
        m.font_ascent,
        m.font_descent,
        m.actual_ascent,
        m.actual_descent,
        m.em_ascent,
        m.em_descent,
        m.hanging,
        m.alphabetic,
        m.ideographic,
    ]
    .iter()
    .map(|&v| Value::Number(v))
    .collect();
    Ok(Value::Object(vm.new_array(vals)))
}

// ------------------------------------------------------------ images

/// A drawable source: a canvas bitmap handle, an `ImageBitmap` handle or
/// an `<img>` element.
fn source_image(vm: &Vm, v: &Value) -> Option<CanvasImage> {
    if let Some(ctx) = ctx_of(vm, v) {
        return ctx.borrow_mut().as_canvas_image();
    }
    if let Some(b) = bitmap_of(vm, v) {
        return b;
    }
    let node = crate::rt::wrap::node_of_value(vm, v)?;
    let host = crate::view::host_of(vm)?;
    let image = host.image_data(node)?;
    CanvasImage::from_image(&image)
}

/// `N.sourceInfo(source)` → `[state, width, height]`: state 0 not ready
/// (nothing is drawn), 1 usable, 2 broken (`InvalidStateError`), for
/// `<img>` elements, bitmaps and canvas handles.
fn n_source_info(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let v = c.arg(0);
    let (state, w, h) = if let Some(ctx) = ctx_of(vm, &v) {
        let ctx = ctx.borrow();
        (1.0, f64::from(ctx.width()), f64::from(ctx.height()))
    } else if let Some(b) = bitmap_of(vm, &v) {
        match b {
            Some(i) => (1.0, f64::from(i.width()), f64::from(i.height())),
            None => (2.0, 0.0, 0.0),
        }
    } else if let Some(node) = crate::rt::wrap::node_of_value(vm, &v) {
        match crate::view::host_of(vm).and_then(|h| {
            let status = h.image_status(node);
            let image = h.image_data(node);
            status.map(|s| (s, image))
        }) {
            None => (0.0, 0.0, 0.0),
            Some(((false, _, _), _)) => (2.0, 0.0, 0.0),
            Some(((true, _, _), Some(i))) => (1.0, f64::from(i.width()), f64::from(i.height())),
            // Loaded but without pixels (e.g. an SVG image).
            Some(((true, w, h), None)) => (0.0, w, h),
        }
    } else {
        (0.0, 0.0, 0.0)
    };
    let arr = vm.new_array(vec![
        Value::Number(state),
        Value::Number(w),
        Value::Number(h),
    ]);
    Ok(Value::Object(arr))
}

/// `N.drawImage(handle, source, sx, sy, sw, sh, dx, dy, dw, dh)`.
fn n_draw_image(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(ctx) = ctx_of(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let r: [f64; 8] = nums(vm, c, 2)?;
    let Some(image) = source_image(vm, &c.arg(1)) else {
        return Ok(Value::Undefined);
    };
    ctx.borrow_mut()
        .draw_image(&image, [r[0], r[1], r[2], r[3]], [r[4], r[5], r[6], r[7]]);
    mark_changed(vm);
    Ok(Value::Undefined)
}

/// `N.getImageData(handle, x, y, w, h)` → ArrayBuffer.
fn n_get_image_data(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let r: [f64; 4] = nums(vm, c, 1)?;
    let (w, h) = (dim(r[2]), dim(r[3]));
    let bytes = match ctx_of(vm, &c.arg(0)) {
        Some(ctx) => ctx
            .borrow_mut()
            .get_image_data(r[0] as i64, r[1] as i64, w, h),
        None => vec![0; w as usize * h as usize * 4],
    };
    Ok(array_buffer(vm, bytes))
}

/// `N.putImageData(handle, buffer, offset, w, h, dx, dy, x, y, dw, dh)`.
fn n_put_image_data(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(ctx) = ctx_of(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let offset = dim(num(vm, c, 2)?) as usize;
    let w = dim(num(vm, c, 3)?);
    let h = dim(num(vm, c, 4)?);
    let r: [f64; 6] = nums(vm, c, 5)?;
    let len = w as usize * h as usize * 4;
    let Some(data) = buffer_bytes(vm, &c.arg(1), offset, len) else {
        return Ok(Value::Undefined);
    };
    let i = |v: f64| v as i64;
    ctx.borrow_mut().put_image_data(
        &data,
        w,
        h,
        i(r[0]),
        i(r[1]),
        (i(r[2]), i(r[3]), i(r[4]), i(r[5])),
    );
    mark_changed(vm);
    Ok(Value::Undefined)
}

/// `N.png(handle, w, h)` → ArrayBuffer of PNG bytes (a blank canvas of
/// `w` × `h` without a handle).
fn n_png(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let bytes = match ctx_of(vm, &c.arg(0)) {
        Some(ctx) => ctx.borrow_mut().to_png(),
        None => {
            let w = dim(num(vm, c, 1)?);
            let h = dim(num(vm, c, 2)?);
            if rustomium_canvas::size_ok(w, h) && w > 0 && h > 0 {
                rustomium_canvas::encode_png(w, h, vec![0; w as usize * h as usize * 4])
            } else {
                None
            }
        }
    };
    Ok(match bytes {
        Some(b) => array_buffer(vm, b),
        None => Value::Null,
    })
}

/// `N.dataUrl(handle, w, h)` → `data:image/png;base64,…` (or `data:,`).
fn n_data_url(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let png = n_png(vm, c)?;
    let bytes = match &png {
        Value::Object(o) => match &vm.obj(*o).kind {
            ObjectKind::ArrayBuffer(b) => b.bytes.clone().unwrap_or_default(),
            _ => Vec::new(),
        },
        _ => return Ok(Value::str("data:,")),
    };
    let mut s = String::from("data:image/png;base64,");
    base64(&bytes, &mut s);
    Ok(Value::str(&s))
}

fn base64(bytes: &[u8], out: &mut String) {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
}

// ------------------------------------------------------------ gradients, patterns, bitmaps

/// `N.newGradient(kind, a, b, c, d, e, f)`: 0 linear, 1 radial, 2 conic.
fn n_new_gradient(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let kind = num(vm, c, 0)? as u32;
    let a: [f64; 6] = nums(vm, c, 1)?;
    let geometry = match kind {
        0 => GradientGeometry::Linear {
            x0: a[0],
            y0: a[1],
            x1: a[2],
            y1: a[3],
        },
        1 => GradientGeometry::Radial {
            x0: a[0],
            y0: a[1],
            r0: a[2],
            x1: a[3],
            y1: a[4],
            r1: a[5],
        },
        _ => GradientGeometry::Conic {
            angle: a[0],
            x: a[1],
            y: a[2],
        },
    };
    let g = CanvasGradient {
        geometry,
        stops: Vec::new(),
    };
    Ok(new_handle(
        vm,
        &GRADIENT_CLASS,
        Box::new(GradientPayload(Rc::new(RefCell::new(g)))),
    ))
}

/// `N.addStop(gradient, offset, color)` → false for an invalid colour.
fn n_add_stop(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(g) = gradient_of(vm, &c.arg(0)) else {
        return Ok(Value::Bool(false));
    };
    let offset = num(vm, c, 1)?;
    let text = string(vm, &c.arg(2))?;
    let current = current_color(vm, &c.arg(3))?;
    let Some(col) = rustomium_canvas::color::parse_color(&text, current) else {
        return Ok(Value::Bool(false));
    };
    let mut g = g.borrow_mut();
    let o = offset as f32;
    // Stable insertion by offset.
    let at = g
        .stops
        .iter()
        .position(|s| s.0 > o)
        .unwrap_or(g.stops.len());
    g.stops
        .insert(at, (o, rustomium_canvas::color::to_f32(col)));
    Ok(Value::Bool(true))
}

/// `N.newPattern(source, repeatX, repeatY)` → handle or `null`.
fn n_new_pattern(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(image) = source_image(vm, &c.arg(0)) else {
        return Ok(Value::Null);
    };
    let p = CanvasPattern {
        image,
        repeat_x: c.arg(1).to_boolean(),
        repeat_y: c.arg(2).to_boolean(),
        transform: IDENTITY,
    };
    Ok(new_handle(
        vm,
        &PATTERN_CLASS,
        Box::new(PatternPayload(Rc::new(RefCell::new(p)))),
    ))
}

/// `N.patternTransform(pattern, a, b, c, d, e, f)`.
fn n_pattern_transform(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(p) = pattern_of(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let m: [f64; 6] = nums(vm, c, 1)?;
    if m.iter().all(|v| v.is_finite()) {
        p.borrow_mut().transform = m;
    }
    Ok(Value::Undefined)
}

/// `N.newImageBitmap(source, sx, sy, sw, sh)` → handle or `null`: a copy
/// of a rectangle of a source (canvas handle, bitmap or `<img>`).
fn n_new_image_bitmap(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let r: [f64; 4] = nums(vm, c, 1)?;
    let Some(image) = source_image(vm, &c.arg(0)) else {
        return Ok(Value::Null);
    };
    let (w, h) = (dim(r[2].abs()), dim(r[3].abs()));
    let full = r[0] == 0.0 && r[1] == 0.0 && w == image.width() && h == image.height();
    let bitmap = if full {
        Some(image)
    } else {
        // Draw the rectangle into a fresh bitmap.
        if !rustomium_canvas::size_ok(w, h) || w == 0 || h == 0 {
            return Ok(Value::Null);
        }
        let mut tmp = Context2d::new(w, h);
        tmp.state.op = CompositeOp::Copy;
        tmp.state.smoothing = Smoothing::Off;
        tmp.draw_image(
            &image,
            [r[0], r[1], f64::from(w), f64::from(h)],
            [0.0, 0.0, f64::from(w), f64::from(h)],
        );
        tmp.as_canvas_image()
    };
    Ok(new_handle(
        vm,
        &BITMAP_CLASS,
        Box::new(BitmapPayload(RefCell::new(bitmap))),
    ))
}

/// `N.bitmapFromData(buffer, offset, w, h)` → handle (from `ImageData`).
fn n_bitmap_from_data(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let offset = dim(num(vm, c, 1)?) as usize;
    let w = dim(num(vm, c, 2)?);
    let h = dim(num(vm, c, 3)?);
    let Some(data) = buffer_bytes(vm, &c.arg(0), offset, w as usize * h as usize * 4) else {
        return Ok(Value::Null);
    };
    let pre: Vec<u8> = data
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&p| rustomium_canvas::premultiply(p))
        .collect();
    let image = CanvasImage::from_premultiplied(w, h, pre);
    Ok(new_handle(
        vm,
        &BITMAP_CLASS,
        Box::new(BitmapPayload(RefCell::new(image))),
    ))
}

/// `N.closeBitmap(bitmap)`.
fn n_close_bitmap(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Value::Object(o) = c.arg(0)
        && let Some(p) = vm.host_data(o).and_then(|h| h.payload::<BitmapPayload>())
    {
        *p.0.borrow_mut() = None;
    }
    Ok(Value::Undefined)
}

/// `N.transferToBitmap(handle)` → bitmap handle; the canvas is cleared.
fn n_transfer_to_bitmap(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(ctx) = ctx_of(vm, &c.arg(0)) else {
        return Ok(Value::Null);
    };
    let image = {
        let mut ctx = ctx.borrow_mut();
        let i = ctx.as_canvas_image();
        ctx.reset();
        i
    };
    mark_changed(vm);
    Ok(new_handle(
        vm,
        &BITMAP_CLASS,
        Box::new(BitmapPayload(RefCell::new(image))),
    ))
}

/// `N.showBitmap(handle, bitmap)`: replaces the canvas pixels with an
/// `ImageBitmap` (`transferFromImageBitmap`); the bitmap is closed.
fn n_show_bitmap(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(ctx) = ctx_of(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let image = bitmap_of(vm, &c.arg(1)).flatten();
    if let Value::Object(o) = c.arg(1)
        && let Some(p) = vm.host_data(o).and_then(|h| h.payload::<BitmapPayload>())
    {
        *p.0.borrow_mut() = None;
    }
    let mut ctx = ctx.borrow_mut();
    match image {
        Some(i) => {
            ctx.set_size(i.width(), i.height());
            if let Some(px) = i.premultiplied_pixels() {
                ctx.set_premultiplied(px);
            }
        }
        None => ctx.reset(),
    }
    drop(ctx);
    mark_changed(vm);
    Ok(Value::Undefined)
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("newBitmap", 2, n_new_bitmap),
    ("bind", 2, n_bind),
    ("resize", 3, n_resize),
    ("reset", 1, n_reset),
    ("save", 1, n_save),
    ("restore", 1, n_restore),
    ("xform", 8, n_xform),
    ("getTransform", 1, n_get_transform),
    ("set", 4, n_set),
    ("parseColor", 1, n_parse_color),
    ("setDash", 2, n_set_dash),
    ("path", 10, n_path),
    ("roundRect", 6, n_round_rect),
    ("newPath", 1, n_new_path),
    ("addPath", 8, n_add_path),
    ("rect", 6, n_rect),
    ("draw", 4, n_draw),
    ("hit", 6, n_hit),
    ("text", 6, n_text),
    ("measure", 2, n_measure),
    ("sourceInfo", 1, n_source_info),
    ("drawImage", 10, n_draw_image),
    ("getImageData", 5, n_get_image_data),
    ("putImageData", 11, n_put_image_data),
    ("png", 3, n_png),
    ("dataUrl", 3, n_data_url),
    ("newGradient", 7, n_new_gradient),
    ("addStop", 4, n_add_stop),
    ("newPattern", 3, n_new_pattern),
    ("patternTransform", 7, n_pattern_transform),
    ("newImageBitmap", 5, n_new_image_bitmap),
    ("bitmapFromData", 4, n_bitmap_from_data),
    ("closeBitmap", 1, n_close_bitmap),
    ("transferToBitmap", 1, n_transfer_to_bitmap),
    ("showBitmap", 2, n_show_bitmap),
];

/// Runs [`CANVAS_PRELUDE`] in the current realm.
pub(crate) fn install_canvas_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:canvas", CANVAS_PRELUDE, NATIVES);
}

/// The current picture of the `<canvas>` element `node`, if it has a
/// bitmap (for painting it like an image).
pub fn canvas_image(env: &crate::Env, node: NodeId) -> Option<rustomium_canvas::Image> {
    let ctx = env.canvases.borrow().canvases.get(&node)?.upgrade()?;
    let mut ctx = ctx.borrow_mut();
    let v = ctx.version();
    let image = ctx.snapshot();
    env.canvases.borrow_mut().painted.insert(node, v);
    image
}

/// The `<canvas>` elements with a bitmap.
pub fn canvas_nodes(env: &crate::Env) -> Vec<NodeId> {
    let mut reg = env.canvases.borrow_mut();
    reg.canvases.retain(|_, w| w.strong_count() > 0);
    let live: Vec<NodeId> = reg.canvases.keys().copied().collect();
    reg.painted.retain(|n, _| live.contains(n));
    live
}

/// Whether any canvas changed since the last call (the page needs a new
/// frame).
pub fn take_canvas_changes(env: &crate::Env) -> bool {
    env.canvas_dirty.replace(false)
}
