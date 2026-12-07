//! WebGL (`docs/design-webgl.md`): natives behind [`WEBGL_PRELUDE`].
//!
//! The prelude (`webgl.js`) defines `WebGLRenderingContext`,
//! `WebGL2RenderingContext`, the `WebGL*` object interfaces and the
//! extension objects, and does the WebIDL conversions. Each context is a
//! native handle whose payload owns a [`rustomium_webgl::context::Context`]
//! (the GL state machine, run here in the renderer); commands reach the
//! GL service through the embedder's transport
//! ([`crate::view::ViewHost::webgl_transport`]).
//!
//! The renderer presents every context that drew after each script task
//! ([`present_all`]) and paints a canvas with a context as a WebGL item
//! naming its surface ([`webgl_surface`]).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU32, Ordering};

use oxide_js::vm::object::{ArrayBufferData, HostClass, HostData, HostPayload, ObjectKind};
use oxide_js::vm::{CallCtx, JsResult, Value, Vm};
use rustomium_dom::NodeId;
use rustomium_webgl::context::{Context, Location, Param, Pixels};
use rustomium_webgl::glsl::{Scalar, Ty};
use rustomium_webgl::protocol::{ContextAttrs, MAX_CONTEXTS};

/// The script-facing implementation, in JavaScript.
pub const WEBGL_PRELUDE: &str = include_str!("webgl.js");

static NEXT_CONTEXT: AtomicU32 = AtomicU32::new(1);

static GL_CLASS: HostClass = HostClass {
    name: "WebGLContextHandle",
    parent: None,
    exotic: None,
};

#[derive(Debug)]
struct GlPayload(Rc<RefCell<Context>>);
impl HostPayload for GlPayload {}

/// WebGL contexts of a realm (weak), for presenting and painting.
#[derive(Debug, Default)]
pub struct WebGlRegistry {
    contexts: Vec<(Weak<RefCell<Context>>, Output)>,
    canvases: HashMap<NodeId, Weak<RefCell<Context>>>,
}

/// Where the frames of a context go.
#[derive(Debug)]
enum Output {
    /// Its surface, painted by a `<canvas>` of this realm (or nothing).
    Surface,
    /// Nowhere: an `OffscreenCanvas` that was not transferred from a
    /// `<canvas>` (its pixels are read by `transferToImageBitmap()`,
    /// `drawImage()` & co.). Its commands are flushed after each task.
    Offscreen,
    /// A placeholder `<canvas>` of another thread (an `OffscreenCanvas`
    /// transferred to a worker): a snapshot of each new frame.
    Linked(std::sync::Arc<crate::canvas::PlaceholderSlot>),
}

thread_local! {
    /// The contexts of this thread's GL link, oldest first (the limit of
    /// [`MAX_CONTEXTS`] live contexts is per link).
    static LIVE: RefCell<Vec<Weak<RefCell<Context>>>> = const { RefCell::new(Vec::new()) };
}

/// Makes room for one more context on this thread's link: past
/// [`MAX_CONTEXTS`] live contexts the oldest is lost (as browsers do;
/// the realm that owns it learns it from `isLost`, see `webgl.js`).
fn evict_for_new_context() {
    LIVE.with(|live| {
        let mut live = live.borrow_mut();
        live.retain(|w| {
            w.upgrade()
                .is_some_and(|c| c.try_borrow().map_or(true, |c| !c.is_lost()))
        });
        while live.len() >= MAX_CONTEXTS {
            let oldest = live.remove(0);
            if let Some(c) = oldest.upgrade()
                && let Ok(mut c) = c.try_borrow_mut()
            {
                c.force_lose("too many active WebGL contexts: the oldest was lost");
            }
        }
    });
}

fn gl_of(vm: &Vm, v: &Value) -> Option<Rc<RefCell<Context>>> {
    let Value::Object(o) = v else { return None };
    vm.host_data(*o)?
        .payload::<GlPayload>()
        .map(|p| p.0.clone())
}

fn num(c: &CallCtx<'_>, i: usize) -> f64 {
    match c.arg(i) {
        Value::Number(n) => n,
        Value::Bool(b) => b as u8 as f64,
        _ => 0.0,
    }
}

fn u(c: &CallCtx<'_>, i: usize) -> u32 {
    let n = num(c, i);
    if n.is_finite() { (n as i64) as u32 } else { 0 }
}

fn i(c: &CallCtx<'_>, i_: usize) -> i64 {
    let n = num(c, i_);
    if n.is_finite() { n as i64 } else { 0 }
}

fn f(c: &CallCtx<'_>, i_: usize) -> f32 {
    num(c, i_) as f32
}

fn b(c: &CallCtx<'_>, i_: usize) -> bool {
    match c.arg(i_) {
        Value::Bool(b) => b,
        Value::Number(n) => n != 0.0,
        _ => false,
    }
}

/// An object id argument (0 / null = none).
fn obj(c: &CallCtx<'_>, i_: usize) -> Option<u32> {
    let v = u(c, i_);
    (v != 0).then_some(v)
}

fn string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

/// Bytes of an ArrayBuffer argument `(buffer, offset, length)`.
fn bytes(vm: &Vm, c: &CallCtx<'_>, at: usize) -> Option<Vec<u8>> {
    let Value::Object(o) = c.arg(at) else {
        return None;
    };
    let off = num(c, at + 1).max(0.0) as usize;
    let len = num(c, at + 2).max(0.0) as usize;
    match &vm.obj_for_kind(o).kind {
        ObjectKind::ArrayBuffer(b) => b
            .bytes
            .as_ref()?
            .get(off..off.checked_add(len)?)
            .map(<[u8]>::to_vec),
        _ => None,
    }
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

fn array(vm: &mut Vm, vals: Vec<Value>) -> Value {
    Value::Object(vm.new_array(vals))
}

fn param(vm: &mut Vm, p: Param) -> Value {
    let nums = |vm: &mut Vm, tag: &str, v: Vec<f64>| {
        let mut out = vec![Value::str(tag)];
        out.extend(v.into_iter().map(Value::Number));
        array(vm, out)
    };
    match p {
        Param::Null => Value::Null,
        Param::Bool(b) => Value::Bool(b),
        Param::Int(v) => Value::Number(v as f64),
        Param::Float(v) => Value::Number(v),
        Param::String(s) => Value::str(&s),
        Param::Ints(v) => nums(vm, "Int32Array", v.into_iter().map(f64::from).collect()),
        Param::Uints(v) => nums(vm, "Uint32Array", v.into_iter().map(f64::from).collect()),
        Param::Floats(v) => nums(vm, "Float32Array", v.into_iter().map(f64::from).collect()),
        Param::Bools(v) => {
            let mut out = vec![Value::str("bools")];
            out.extend(v.into_iter().map(Value::Bool));
            array(vm, out)
        }
        Param::Object(kind, id) => {
            let vals = vec![
                Value::str("object"),
                Value::str(kind),
                Value::Number(id as f64),
            ];
            array(vm, vals)
        }
        Param::Objects(kind, ids) => {
            let mut out = vec![Value::str("objects"), Value::str(kind)];
            out.extend(ids.into_iter().map(|i| Value::Number(i as f64)));
            array(vm, out)
        }
    }
}

macro_rules! natives {
    ($($name:ident($g:ident, $vm:ident, $c:ident) $body:block)*) => {
        $(
            fn $name($vm: &mut Vm, $c: &CallCtx<'_>) -> JsResult<Value> {
                let Some(cell) = gl_of($vm, &$c.arg(0)) else { return Ok(Value::Undefined) };
                #[allow(unused_mut)]
                let mut $g = cell.borrow_mut();
                #[allow(unreachable_code)]
                {
                    $body
                }
            }
        )*
    };
}

fn undef() -> JsResult<Value> {
    Ok(Value::Undefined)
}

// ------------------------------------------------------------ creation

/// `N.constants()` → `[[name, value]…(WebGL 1)], [[name, value]…(WebGL 2 only)]`.
fn n_constants(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let mut tables = Vec::new();
    for t in [rustomium_webgl::gl::WEBGL1, rustomium_webgl::gl::WEBGL2] {
        let mut rows = Vec::with_capacity(t.len());
        for (n, v) in t {
            let r = array(vm, vec![Value::str(n), Value::Number(*v as f64)]);
            rows.push(r);
        }
        tables.push(array(vm, rows));
    }
    Ok(array(vm, tables))
}

/// `N.create(canvas, webgl2, alpha, depth, stencil, antialias,
/// premultipliedAlpha, preserveDrawingBuffer, width, height, offscreen,
/// link)` → handle or an error string. `canvas` is the element that
/// paints the context (if any); `offscreen`: no surface presents its
/// frames; `link`: the placeholder slot of another thread that does.
fn n_create(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(host) = crate::view::host_of(vm) else {
        return Ok(Value::str("WebGL is not available here"));
    };
    let Some(transport) = host.webgl_transport() else {
        return Ok(Value::str("WebGL is not available (no GPU)"));
    };
    let attrs = ContextAttrs {
        alpha: b(c, 2),
        depth: b(c, 3),
        stencil: b(c, 4),
        antialias: b(c, 5),
        premultiplied_alpha: b(c, 6),
        preserve_drawing_buffer: b(c, 7),
    };
    let id = NEXT_CONTEXT.fetch_add(1, Ordering::Relaxed);
    evict_for_new_context();
    let ctx = match Context::new(transport, id, attrs, b(c, 1), u(c, 8), u(c, 9)) {
        Ok(ctx) => ctx,
        Err(e) => return Ok(Value::str(&e)),
    };
    let ctx = Rc::new(RefCell::new(ctx));
    LIVE.with(|l| l.borrow_mut().push(Rc::downgrade(&ctx)));
    let link = num(c, 11);
    let output = if link > 0.0 {
        match crate::canvas::placeholder_slot(link as u64) {
            Some(slot) => Output::Linked(slot),
            None => Output::Offscreen,
        }
    } else if b(c, 10) {
        Output::Offscreen
    } else {
        Output::Surface
    };
    let env = crate::state::env(vm);
    {
        let mut reg = env.webgl.borrow_mut();
        reg.contexts.retain(|(w, _)| w.strong_count() > 0);
        reg.contexts.push((Rc::downgrade(&ctx), output));
        if let Some(node) = crate::rt::wrap::node_of_value(vm, &c.arg(0)) {
            reg.canvases.insert(node, Rc::downgrade(&ctx));
        }
    }
    env.canvas_dirty.set(true);
    let proto = vm.current_realm().intrinsics.object_prototype;
    let mut hd = HostData::new(&GL_CLASS);
    hd.payload = Some(Box::new(GlPayload(ctx)));
    Ok(Value::Object(vm.new_object_with(
        Some(proto),
        ObjectKind::Host(Box::new(hd)),
    )))
}

natives! {
    n_resize(g, vm, c) {
        g.resize(u(c, 1), u(c, 2));
        crate::state::env(vm).canvas_dirty.set(true);
        undef()
    }
    n_size(g, vm, c) {
        let (w, h) = g.drawing_buffer_size();
        Ok(array(vm, vec![Value::Number(w as f64), Value::Number(h as f64)]))
    }
    n_is_lost(g, vm, c) {
        let _ = vm;
        g.poll();
        Ok(Value::Bool(g.is_lost()))
    }
    n_lose(g, vm, c) {
        let _ = (vm, c);
        Ok(Value::Bool(g.lose_context()))
    }
    n_commit(g, vm, c) {
        let _ = c;
        g.present();
        crate::state::env(vm).canvas_dirty.set(true);
        undef()
    }
    n_extensions(g, vm, c) {
        let list: Vec<Value> = g.supported_extensions().into_iter().map(Value::str).collect();
        drop(g);
        Ok(array(vm, list))
    }
    n_enable_extension(g, vm, c) {
        let name = string(vm, &c.arg(1))?;
        Ok(Value::Bool(g.enable_extension(&name)))
    }
    n_error(g, vm, c) {
        let _ = (vm, c);
        Ok(Value::Number(g.get_error() as f64))
    }
    n_flush(g, vm, c) {
        let _ = (vm, c);
        g.flush();
        undef()
    }
    n_create_object(g, vm, c) {
        let kind = string(vm, &c.arg(1))?;
        let id = match kind.as_str() {
            "buffer" => g.create_buffer(),
            "texture" => g.create_texture(),
            "renderbuffer" => g.create_renderbuffer(),
            "framebuffer" => g.create_framebuffer(),
            "program" => g.create_program(),
            "vertexArray" => g.create_vertex_array(),
            "sampler" => g.create_sampler(),
            "query" => g.create_query(),
            _ => 0,
        };
        Ok(Value::Number(id as f64))
    }
    n_create_shader(g, vm, c) {
        let _ = vm;
        Ok(Value::Number(g.create_shader(u(c, 1)).unwrap_or(0) as f64))
    }
    n_delete_object(g, vm, c) {
        let kind = string(vm, &c.arg(1))?;
        let id = u(c, 2);
        match kind.as_str() {
            "buffer" => g.delete_buffer(id),
            "texture" => g.delete_texture(id),
            "renderbuffer" => g.delete_renderbuffer(id),
            "framebuffer" => g.delete_framebuffer(id),
            "program" => g.delete_program(id),
            "shader" => g.delete_shader(id),
            "vertexArray" => g.delete_vertex_array(id),
            "sampler" => g.delete_sampler(id),
            "query" => g.delete_query(id),
            _ => {}
        }
        undef()
    }
    n_is_object(g, vm, c) {
        let kind = string(vm, &c.arg(1))?;
        Ok(Value::Bool(g.is_object(&kind, u(c, 2))))
    }
    // ---- buffers
    n_bind_buffer(g, vm, c) { let _ = vm; g.bind_buffer(u(c, 1), obj(c, 2)); undef() }
    n_buffer_data(g, vm, c) {
        // (h, target, buffer|null, offset, length, size, usage)
        let data = match c.arg(2) {
            Value::Object(_) => match bytes(vm, c, 2) {
                Some(b) => Ok(b),
                None => Err(-1),
            },
            _ => Err(i(c, 5)),
        };
        g.buffer_data(u(c, 1), data, u(c, 6));
        undef()
    }
    n_buffer_sub_data(g, vm, c) {
        // (h, target, dstOffset, buffer, offset, length)
        if let Some(d) = bytes(vm, c, 3) {
            g.buffer_sub_data(u(c, 1), i(c, 2), &d);
        }
        undef()
    }
    n_copy_buffer_sub_data(g, vm, c) { let _ = vm; g.copy_buffer_sub_data(u(c, 1), u(c, 2), i(c, 3), i(c, 4), i(c, 5)); undef() }
    n_get_buffer_sub_data(g, vm, c) {
        let r = g.get_buffer_sub_data(u(c, 1), i(c, 2), u(c, 3) as usize);
        drop(g);
        Ok(match r { Some(d) => array_buffer(vm, d), None => Value::Null })
    }
    n_get_buffer_parameter(g, vm, c) { let p = g.get_buffer_parameter(u(c, 1), u(c, 2)); drop(g); Ok(param(vm, p)) }
    // ---- textures
    n_active_texture(g, vm, c) { let _ = vm; g.active_texture(u(c, 1)); undef() }
    n_bind_texture(g, vm, c) { let _ = vm; g.bind_texture(u(c, 1), obj(c, 2)); undef() }
    n_tex_parameter(g, vm, c) { let _ = vm; g.tex_parameter(u(c, 1), u(c, 2), i(c, 3), num(c, 4)); undef() }
    n_get_tex_parameter(g, vm, c) { let p = g.get_tex_parameter(u(c, 1), u(c, 2)); drop(g); Ok(param(vm, p)) }
    n_tex_image(g, vm, c) {
        // (h, target, level, internal, w, h, d, border, format, type, buffer|null, off, len)
        let data = bytes(vm, c, 10);
        let px = match (&c.arg(10), &data) {
            (Value::Object(_), Some(d)) => Pixels::Data(d),
            (Value::Object(_), None) => Pixels::Data(&[]),
            _ => Pixels::Null,
        };
        g.tex_image(u(c, 1), i(c, 2), u(c, 3), i(c, 4), i(c, 5), i(c, 6), i(c, 7), u(c, 8), u(c, 9), px);
        undef()
    }
    n_tex_sub_image(g, vm, c) {
        // (h, target, level, x, y, z, w, h, d, format, type, buffer, off, len)
        let data = bytes(vm, c, 11).unwrap_or_default();
        g.tex_sub_image(u(c, 1), i(c, 2), i(c, 3), i(c, 4), i(c, 5), i(c, 6), i(c, 7), i(c, 8), u(c, 9), u(c, 10), Pixels::Data(&data));
        undef()
    }
    n_tex_storage(g, vm, c) { let _ = vm; g.tex_storage(u(c, 1), i(c, 2), u(c, 3), i(c, 4), i(c, 5), i(c, 6)); undef() }
    n_generate_mipmap(g, vm, c) { let _ = vm; g.generate_mipmap(u(c, 1)); undef() }
    n_copy_tex_image(g, vm, c) {
        let _ = vm;
        g.copy_tex_image(u(c, 1), i(c, 2), u(c, 3), i(c, 4), i(c, 5), i(c, 6), i(c, 7), i(c, 8), i(c, 9), b(c, 10));
        undef()
    }
    // ---- renderbuffers / framebuffers
    n_bind_renderbuffer(g, vm, c) { let _ = vm; g.bind_renderbuffer(u(c, 1), obj(c, 2)); undef() }
    n_renderbuffer_storage(g, vm, c) { let _ = vm; g.renderbuffer_storage(u(c, 1), i(c, 2), u(c, 3), i(c, 4), i(c, 5)); undef() }
    n_get_renderbuffer_parameter(g, vm, c) { let p = g.get_renderbuffer_parameter(u(c, 1), u(c, 2)); drop(g); Ok(param(vm, p)) }
    n_bind_framebuffer(g, vm, c) { let _ = vm; g.bind_framebuffer(u(c, 1), obj(c, 2)); undef() }
    n_framebuffer_texture(g, vm, c) { let _ = vm; g.framebuffer_texture(u(c, 1), u(c, 2), u(c, 3), obj(c, 4), i(c, 5), i(c, 6)); undef() }
    n_framebuffer_renderbuffer(g, vm, c) { let _ = vm; g.framebuffer_renderbuffer(u(c, 1), u(c, 2), u(c, 3), obj(c, 4)); undef() }
    n_check_framebuffer_status(g, vm, c) { let _ = vm; Ok(Value::Number(g.check_framebuffer_status(u(c, 1)) as f64)) }
    n_get_framebuffer_attachment_parameter(g, vm, c) { let p = g.get_framebuffer_attachment_parameter(u(c, 1), u(c, 2), u(c, 3)); drop(g); Ok(param(vm, p)) }
    n_draw_buffers(g, vm, c) {
        let list: Vec<u32> = (1..c.args.len()).map(|k| u(c, k)).collect();
        let _ = vm;
        g.draw_buffers(&list);
        undef()
    }
    n_read_buffer(g, vm, c) { let _ = vm; g.read_buffer(u(c, 1)); undef() }
    n_blit_framebuffer(g, vm, c) {
        let _ = vm;
        let v = |k| i(c, k) as i32;
        g.blit_framebuffer([v(1), v(2), v(3), v(4)], [v(5), v(6), v(7), v(8)], u(c, 9), u(c, 10));
        undef()
    }
    // ---- shaders / programs
    n_shader_source(g, vm, c) { let s = string(vm, &c.arg(2))?; g.shader_source(u(c, 1), s); undef() }
    n_compile_shader(g, vm, c) { let _ = vm; g.compile_shader(u(c, 1)); undef() }
    n_get_shader_parameter(g, vm, c) { let p = g.get_shader_parameter(u(c, 1), u(c, 2)); drop(g); Ok(param(vm, p)) }
    n_get_shader_info_log(g, vm, c) { let _ = vm; Ok(g.get_shader_info_log(u(c, 1)).map_or(Value::Null, |s| Value::str(&s))) }
    n_get_shader_source(g, vm, c) { let _ = vm; Ok(g.get_shader_source(u(c, 1)).map_or(Value::Null, |s| Value::str(&s))) }
    n_attach_shader(g, vm, c) { let _ = vm; g.attach_shader(u(c, 1), u(c, 2)); undef() }
    n_detach_shader(g, vm, c) { let _ = vm; g.detach_shader(u(c, 1), u(c, 2)); undef() }
    n_get_attached_shaders(g, vm, c) {
        let r = g.get_attached_shaders(u(c, 1));
        drop(g);
        Ok(match r { Some(v) => { let vals = v.into_iter().map(|x| Value::Number(x as f64)).collect(); array(vm, vals) } None => Value::Null })
    }
    n_bind_attrib_location(g, vm, c) { let s = string(vm, &c.arg(3))?; g.bind_attrib_location(u(c, 1), u(c, 2), s); undef() }
    n_link_program(g, vm, c) { let _ = vm; g.link_program(u(c, 1)); undef() }
    n_use_program(g, vm, c) { let _ = vm; g.use_program(obj(c, 1)); undef() }
    n_validate_program(g, vm, c) { let _ = vm; g.validate_program(u(c, 1)); undef() }
    n_get_program_parameter(g, vm, c) { let p = g.get_program_parameter(u(c, 1), u(c, 2)); drop(g); Ok(param(vm, p)) }
    n_get_program_info_log(g, vm, c) { let _ = vm; Ok(g.get_program_info_log(u(c, 1)).map_or(Value::Null, |s| Value::str(&s))) }
    n_get_attrib_location(g, vm, c) { let s = string(vm, &c.arg(2))?; Ok(Value::Number(g.get_attrib_location(u(c, 1), &s) as f64)) }
    n_get_frag_data_location(g, vm, c) { let s = string(vm, &c.arg(2))?; Ok(Value::Number(g.get_frag_data_location(u(c, 1), &s) as f64)) }
    n_get_active(g, vm, c) {
        let r = if b(c, 3) { g.get_active_uniform(u(c, 1), u(c, 2)) } else { g.get_active_attrib(u(c, 1), u(c, 2)) };
        drop(g);
        Ok(match r {
            Some((name, size, ty)) => array(vm, vec![Value::str(&name), Value::Number(size as f64), Value::Number(ty as f64)]),
            None => Value::Null,
        })
    }
    n_get_uniform_location(g, vm, c) {
        let s = string(vm, &c.arg(2))?;
        let r = g.get_uniform_location(u(c, 1), &s);
        drop(g);
        Ok(match r {
            Some(l) => array(vm, vec![Value::Number(l.program as f64), Value::Number(l.link as f64), Value::Number(l.uniform as f64), Value::Number(l.element as f64)]),
            None => Value::Null,
        })
    }
    n_uniform(g, vm, c) {
        // (h, program, link, uniform, element, kind, comps, cols, rows, buffer, off, len)
        let loc = (u(c, 1) != 0).then(|| Location { program: u(c, 1), link: u(c, 2), uniform: u(c, 3), element: u(c, 4) });
        let kind = match u(c, 5) { 1 => Scalar::Int, 2 => Scalar::Uint, _ => Scalar::Float };
        let matrix = (u(c, 7) > 0).then(|| (u(c, 7) as u8, u(c, 8) as u8));
        let data = bytes(vm, c, 9).unwrap_or_default();
        let words: Vec<u32> = data.as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
        g.uniform(loc, kind, u(c, 6) as u8, matrix, &words);
        undef()
    }
    n_get_uniform(g, vm, c) {
        let loc = Location { program: u(c, 1), link: u(c, 2), uniform: u(c, 3), element: u(c, 4) };
        let r = g.get_uniform(u(c, 1), loc);
        drop(g);
        let Some((ty, words)) = r else { return Ok(Value::Null) };
        let gl_ty = rustomium_webgl::glsl::gl_type(&ty);
        let kind = match ty.scalar() { Some(Scalar::Int) => "i", Some(Scalar::Uint) => "u", Some(Scalar::Bool) => "b", _ => "f" };
        let mut out = vec![Value::Number(gl_ty as f64), Value::str(kind), Value::Bool(matches!(ty, Ty::Scalar(_)))];
        out.extend(words.into_iter().map(|w| Value::Number(match kind {
            "f" => f32::from_bits(w) as f64,
            "i" | "b" => w as i32 as f64,
            _ => w as f64,
        })));
        Ok(array(vm, out))
    }
    // ---- vertex arrays
    n_enable_vertex_attrib_array(g, vm, c) { let _ = vm; g.enable_vertex_attrib_array(u(c, 1), b(c, 2)); undef() }
    n_vertex_attrib_pointer(g, vm, c) { let _ = vm; g.vertex_attrib_pointer(u(c, 1), i(c, 2), u(c, 3), b(c, 4), i(c, 5), i(c, 6), b(c, 7)); undef() }
    n_vertex_attrib_divisor(g, vm, c) { let _ = vm; g.vertex_attrib_divisor(u(c, 1), u(c, 2)); undef() }
    n_vertex_attrib(g, vm, c) {
        let _ = vm;
        let kind = match u(c, 2) { 1 => Scalar::Int, 2 => Scalar::Uint, _ => Scalar::Float };
        let w = |k| match kind { Scalar::Float => f(c, k).to_bits(), _ => i(c, k) as u32 };
        g.vertex_attrib(u(c, 1), [w(3), w(4), w(5), w(6)], kind);
        undef()
    }
    n_get_vertex_attrib(g, vm, c) { let p = g.get_vertex_attrib(u(c, 1), u(c, 2)); drop(g); Ok(param(vm, p)) }
    n_get_vertex_attrib_offset(g, vm, c) { let _ = vm; Ok(Value::Number(g.get_vertex_attrib_offset(u(c, 1), u(c, 2)) as f64)) }
    n_bind_vertex_array(g, vm, c) { let _ = vm; g.bind_vertex_array(obj(c, 1)); undef() }
    // ---- state
    n_enable(g, vm, c) { let _ = vm; g.enable(u(c, 1), b(c, 2)); undef() }
    n_is_enabled(g, vm, c) { let _ = vm; Ok(Value::Bool(g.is_enabled(u(c, 1)))) }
    n_blend_equation(g, vm, c) { let _ = vm; g.blend_equation(u(c, 1), u(c, 2)); undef() }
    n_blend_func(g, vm, c) { let _ = vm; g.blend_func(u(c, 1), u(c, 2), u(c, 3), u(c, 4)); undef() }
    n_blend_color(g, vm, c) { let _ = vm; g.blend_color([f(c, 1), f(c, 2), f(c, 3), f(c, 4)]); undef() }
    n_color_mask(g, vm, c) { let _ = vm; g.color_mask([b(c, 1), b(c, 2), b(c, 3), b(c, 4)]); undef() }
    n_depth_func(g, vm, c) { let _ = vm; g.depth_func(u(c, 1)); undef() }
    n_depth_mask(g, vm, c) { let _ = vm; g.depth_mask(b(c, 1)); undef() }
    n_depth_range(g, vm, c) { let _ = vm; g.depth_range(f(c, 1), f(c, 2)); undef() }
    n_stencil_func(g, vm, c) { let _ = vm; g.stencil_func(u(c, 1), u(c, 2), i(c, 3) as i32, u(c, 4)); undef() }
    n_stencil_op(g, vm, c) { let _ = vm; g.stencil_op(u(c, 1), u(c, 2), u(c, 3), u(c, 4)); undef() }
    n_stencil_mask(g, vm, c) { let _ = vm; g.stencil_mask(u(c, 1), u(c, 2)); undef() }
    n_clear_color(g, vm, c) { let _ = vm; g.clear_color([f(c, 1), f(c, 2), f(c, 3), f(c, 4)]); undef() }
    n_clear_depth(g, vm, c) { let _ = vm; g.clear_depth(f(c, 1)); undef() }
    n_clear_stencil(g, vm, c) { let _ = vm; g.clear_stencil(i(c, 1) as i32); undef() }
    n_cull_face(g, vm, c) { let _ = vm; g.cull_face(u(c, 1)); undef() }
    n_front_face(g, vm, c) { let _ = vm; g.front_face(u(c, 1)); undef() }
    n_line_width(g, vm, c) { let _ = vm; g.line_width(f(c, 1)); undef() }
    n_polygon_offset(g, vm, c) { let _ = vm; g.polygon_offset(f(c, 1), f(c, 2)); undef() }
    n_scissor(g, vm, c) { let _ = vm; g.scissor([i(c, 1) as i32, i(c, 2) as i32, i(c, 3) as i32, i(c, 4) as i32]); undef() }
    n_viewport(g, vm, c) { let _ = vm; g.viewport([i(c, 1) as i32, i(c, 2) as i32, i(c, 3) as i32, i(c, 4) as i32]); undef() }
    n_sample_coverage(g, vm, c) { let _ = vm; g.sample_coverage(f(c, 1), b(c, 2)); undef() }
    n_hint(g, vm, c) { let _ = vm; g.hint(u(c, 1), u(c, 2)); undef() }
    n_pixel_store(g, vm, c) { let _ = vm; g.pixel_store(u(c, 1), i(c, 2)); undef() }
    n_bind_sampler(g, vm, c) { let _ = vm; g.bind_sampler(u(c, 1), obj(c, 2)); undef() }
    n_sampler_parameter(g, vm, c) { let _ = vm; g.sampler_parameter(u(c, 1), u(c, 2), i(c, 3), num(c, 4)); undef() }
    n_get_sampler_parameter(g, vm, c) { let p = g.get_sampler_parameter(u(c, 1), u(c, 2)); drop(g); Ok(param(vm, p)) }
    // ---- drawing
    n_clear(g, vm, c) { let _ = vm; g.clear(u(c, 1)); undef() }
    n_draw_arrays(g, vm, c) { let _ = vm; g.draw_arrays(u(c, 1), i(c, 2), i(c, 3), i(c, 4)); undef() }
    n_draw_elements(g, vm, c) { let _ = vm; g.draw_elements(u(c, 1), i(c, 2), u(c, 3), i(c, 4), i(c, 5)); undef() }
    n_read_pixels(g, vm, c) {
        let r = g.read_pixels(i(c, 1), i(c, 2), i(c, 3), i(c, 4), u(c, 5), u(c, 6));
        drop(g);
        Ok(match r { Some(d) => array_buffer(vm, d), None => Value::Null })
    }
    n_get_parameter(g, vm, c) { let p = g.get_parameter(u(c, 1)); drop(g); Ok(param(vm, p)) }
    n_shader_precision(g, vm, c) {
        let r = g.shader_precision_format(u(c, 1), u(c, 2));
        drop(g);
        Ok(match r {
            Some((a, b_, p)) => array(vm, vec![Value::Number(a as f64), Value::Number(b_ as f64), Value::Number(p as f64)]),
            None => Value::Null,
        })
    }
    n_snapshot(g, vm, c) {
        let r = g.snapshot();
        drop(g);
        Ok(match r {
            Some((w, h, d)) => { let ab = array_buffer(vm, d); array(vm, vec![Value::Number(w as f64), Value::Number(h as f64), ab]) }
            None => Value::Null,
        })
    }
    n_bind_buffer_range(g, vm, c) { let _ = vm; g.bind_buffer_range(u(c, 1), u(c, 2), obj(c, 3), i(c, 4), i(c, 5), b(c, 6)); undef() }
    n_get_uniform_block_index(g, vm, c) { let s = string(vm, &c.arg(2))?; Ok(Value::Number(g.get_uniform_block_index(u(c, 1), &s) as f64)) }
    n_get_active_uniform_block_name(g, vm, c) { let _ = vm; Ok(g.get_active_uniform_block_name(u(c, 1), u(c, 2)).map_or(Value::Null, |s| Value::str(&s))) }
    n_uniform_block_binding(g, vm, c) { let _ = vm; g.uniform_block_binding(u(c, 1), u(c, 2), u(c, 3)); undef() }
    n_get_active_uniform_block_parameter(g, vm, c) { let p = g.get_active_uniform_block_parameter(u(c, 1), u(c, 2), u(c, 3)); drop(g); Ok(param(vm, p)) }
    n_get_uniform_indices(g, vm, c) {
        let mut names = Vec::new();
        for k in 2..c.args.len() {
            names.push(string(vm, &c.arg(k))?);
        }
        let r = g.get_uniform_indices(u(c, 1), &names);
        drop(g);
        Ok(match r { Some(v) => { let vals = v.into_iter().map(|x| Value::Number(x as f64)).collect(); array(vm, vals) } None => Value::Null })
    }
    n_get_active_uniforms(g, vm, c) {
        let idx: Vec<u32> = (3..c.args.len()).map(|k| u(c, k)).collect();
        let p = g.get_active_uniforms(u(c, 1), &idx, u(c, 2));
        drop(g);
        Ok(param(vm, p))
    }
    n_get_indexed_parameter(g, vm, c) { let p = g.get_indexed_parameter(u(c, 1), u(c, 2)); drop(g); Ok(param(vm, p)) }
    n_unpack_flags(g, vm, c) {
        let (flip, premul) = g.unpack_flags();
        drop(g);
        Ok(array(vm, vec![Value::Bool(flip), Value::Bool(premul)]))
    }
}

/// `N.texImageSource(h, target, level, internal, format, type, source, sub,
/// x, y, z)`: uploads a DOM image source (`<img>`, `<video>`, canvas or
/// `ImageBitmap` handle) as straight-alpha RGBA8.
fn n_tex_image_source(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(cell) = gl_of(vm, &c.arg(0)) else {
        return undef();
    };
    let src = c.arg(6);
    let Some((w, h, rgba)) = source_rgba(vm, &src) else {
        return Ok(Value::Bool(false));
    };
    let mut g = cell.borrow_mut();
    let px = Pixels::Rgba8 {
        width: w,
        height: h,
        data: &rgba,
    };
    if b(c, 7) {
        g.tex_sub_image(
            u(c, 1),
            i(c, 2),
            i(c, 8),
            i(c, 9),
            i(c, 10),
            w as i64,
            h as i64,
            1,
            u(c, 4),
            u(c, 5),
            px,
        );
    } else {
        g.tex_image(
            u(c, 1),
            i(c, 2),
            u(c, 3),
            w as i64,
            h as i64,
            1,
            0,
            u(c, 4),
            u(c, 5),
            px,
        );
    }
    Ok(Value::Bool(true))
}

/// `N.texImageData(h, target, level, internal, format, type, buffer, off,
/// len, width, height, sub, x, y, z)`: uploads `ImageData` pixels.
fn n_tex_image_data(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(cell) = gl_of(vm, &c.arg(0)) else {
        return undef();
    };
    let Some(data) = bytes(vm, c, 6) else {
        return undef();
    };
    let (w, h) = (u(c, 9), u(c, 10));
    let mut g = cell.borrow_mut();
    let px = Pixels::Rgba8 {
        width: w,
        height: h,
        data: &data,
    };
    if b(c, 11) {
        g.tex_sub_image(
            u(c, 1),
            i(c, 2),
            i(c, 12),
            i(c, 13),
            i(c, 14),
            w as i64,
            h as i64,
            1,
            u(c, 4),
            u(c, 5),
            px,
        );
    } else {
        g.tex_image(
            u(c, 1),
            i(c, 2),
            u(c, 3),
            w as i64,
            h as i64,
            1,
            0,
            u(c, 4),
            u(c, 5),
            px,
        );
    }
    undef()
}

/// Straight-alpha RGBA8 pixels of an image source.
fn source_rgba(vm: &Vm, v: &Value) -> Option<(u32, u32, Vec<u8>)> {
    if let Some(cell) = gl_of(vm, v) {
        return cell.borrow_mut().snapshot();
    }
    // `<img>`: the decoded image is straight alpha already.
    if let Some(node) = crate::rt::wrap::node_of_value(vm, v)
        && !crate::state::env(vm)
            .dom
            .borrow()
            .is_html_element(node, "video")
        && let Some(host) = crate::view::host_of(vm)
        && let Some(image) = crate::view::image_data_now(vm, &*host, node)
        && let Some(px) = image.straight_rgba()
    {
        return Some((image.width(), image.height(), px));
    }
    let img = crate::canvas::source_image_pub(vm, v)?;
    let (w, h) = (img.width(), img.height());
    let pre = img.premultiplied_pixels()?;
    let mut out = pre.to_vec();
    for p in out.as_chunks_mut::<4>().0 {
        let a = p[3] as u32;
        if a != 0 && a != 255 {
            for ch in &mut p[..3] {
                *ch = ((*ch as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    Some((w, h, out))
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("constants", 0, n_constants),
    ("create", 12, n_create),
    ("commit", 1, n_commit),
    ("resize", 3, n_resize),
    ("size", 1, n_size),
    ("isLost", 1, n_is_lost),
    ("lose", 1, n_lose),
    ("extensions", 1, n_extensions),
    ("enableExtension", 2, n_enable_extension),
    ("error", 1, n_error),
    ("flush", 1, n_flush),
    ("createObject", 2, n_create_object),
    ("createShader", 2, n_create_shader),
    ("deleteObject", 3, n_delete_object),
    ("isObject", 3, n_is_object),
    ("bindBuffer", 3, n_bind_buffer),
    ("bufferData", 7, n_buffer_data),
    ("bufferSubData", 6, n_buffer_sub_data),
    ("copyBufferSubData", 6, n_copy_buffer_sub_data),
    ("getBufferSubData", 4, n_get_buffer_sub_data),
    ("getBufferParameter", 3, n_get_buffer_parameter),
    ("activeTexture", 2, n_active_texture),
    ("bindTexture", 3, n_bind_texture),
    ("texParameter", 5, n_tex_parameter),
    ("getTexParameter", 3, n_get_tex_parameter),
    ("texImage", 13, n_tex_image),
    ("texSubImage", 14, n_tex_sub_image),
    ("texImageSource", 11, n_tex_image_source),
    ("texImageData", 15, n_tex_image_data),
    ("texStorage", 7, n_tex_storage),
    ("generateMipmap", 2, n_generate_mipmap),
    ("copyTexImage", 11, n_copy_tex_image),
    ("bindRenderbuffer", 3, n_bind_renderbuffer),
    ("renderbufferStorage", 6, n_renderbuffer_storage),
    ("getRenderbufferParameter", 3, n_get_renderbuffer_parameter),
    ("bindFramebuffer", 3, n_bind_framebuffer),
    ("framebufferTexture", 7, n_framebuffer_texture),
    ("framebufferRenderbuffer", 5, n_framebuffer_renderbuffer),
    ("checkFramebufferStatus", 2, n_check_framebuffer_status),
    (
        "getFramebufferAttachmentParameter",
        4,
        n_get_framebuffer_attachment_parameter,
    ),
    ("drawBuffers", 2, n_draw_buffers),
    ("readBuffer", 2, n_read_buffer),
    ("blitFramebuffer", 11, n_blit_framebuffer),
    ("shaderSource", 3, n_shader_source),
    ("compileShader", 2, n_compile_shader),
    ("getShaderParameter", 3, n_get_shader_parameter),
    ("getShaderInfoLog", 2, n_get_shader_info_log),
    ("getShaderSource", 2, n_get_shader_source),
    ("attachShader", 3, n_attach_shader),
    ("detachShader", 3, n_detach_shader),
    ("getAttachedShaders", 2, n_get_attached_shaders),
    ("bindAttribLocation", 4, n_bind_attrib_location),
    ("linkProgram", 2, n_link_program),
    ("useProgram", 2, n_use_program),
    ("validateProgram", 2, n_validate_program),
    ("getProgramParameter", 3, n_get_program_parameter),
    ("getProgramInfoLog", 2, n_get_program_info_log),
    ("getAttribLocation", 3, n_get_attrib_location),
    ("getFragDataLocation", 3, n_get_frag_data_location),
    ("getActive", 4, n_get_active),
    ("getUniformLocation", 3, n_get_uniform_location),
    ("uniform", 12, n_uniform),
    ("getUniform", 5, n_get_uniform),
    ("enableVertexAttribArray", 3, n_enable_vertex_attrib_array),
    ("vertexAttribPointer", 8, n_vertex_attrib_pointer),
    ("vertexAttribDivisor", 3, n_vertex_attrib_divisor),
    ("vertexAttrib", 7, n_vertex_attrib),
    ("getVertexAttrib", 3, n_get_vertex_attrib),
    ("getVertexAttribOffset", 3, n_get_vertex_attrib_offset),
    ("bindVertexArray", 2, n_bind_vertex_array),
    ("enable", 3, n_enable),
    ("isEnabled", 2, n_is_enabled),
    ("blendEquation", 3, n_blend_equation),
    ("blendFunc", 5, n_blend_func),
    ("blendColor", 5, n_blend_color),
    ("colorMask", 5, n_color_mask),
    ("depthFunc", 2, n_depth_func),
    ("depthMask", 2, n_depth_mask),
    ("depthRange", 3, n_depth_range),
    ("stencilFunc", 5, n_stencil_func),
    ("stencilOp", 5, n_stencil_op),
    ("stencilMask", 3, n_stencil_mask),
    ("clearColor", 5, n_clear_color),
    ("clearDepth", 2, n_clear_depth),
    ("clearStencil", 2, n_clear_stencil),
    ("cullFace", 2, n_cull_face),
    ("frontFace", 2, n_front_face),
    ("lineWidth", 2, n_line_width),
    ("polygonOffset", 3, n_polygon_offset),
    ("scissor", 5, n_scissor),
    ("viewport", 5, n_viewport),
    ("sampleCoverage", 3, n_sample_coverage),
    ("hint", 3, n_hint),
    ("pixelStore", 3, n_pixel_store),
    ("bindSampler", 3, n_bind_sampler),
    ("samplerParameter", 5, n_sampler_parameter),
    ("getSamplerParameter", 3, n_get_sampler_parameter),
    ("clear", 2, n_clear),
    ("drawArrays", 5, n_draw_arrays),
    ("drawElements", 6, n_draw_elements),
    ("readPixels", 7, n_read_pixels),
    ("getParameter", 2, n_get_parameter),
    ("shaderPrecision", 3, n_shader_precision),
    ("snapshot", 1, n_snapshot),
    ("unpackFlags", 1, n_unpack_flags),
    ("bindBufferRange", 7, n_bind_buffer_range),
    ("getUniformBlockIndex", 3, n_get_uniform_block_index),
    (
        "getActiveUniformBlockName",
        3,
        n_get_active_uniform_block_name,
    ),
    ("uniformBlockBinding", 4, n_uniform_block_binding),
    (
        "getActiveUniformBlockParameter",
        4,
        n_get_active_uniform_block_parameter,
    ),
    ("getUniformIndices", 2, n_get_uniform_indices),
    ("getActiveUniforms", 3, n_get_active_uniforms),
    ("getIndexedParameter", 3, n_get_indexed_parameter),
];

/// Runs [`WEBGL_PRELUDE`] in the current realm (after the canvas prelude).
pub(crate) fn install_webgl_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:webgl", WEBGL_PRELUDE, NATIVES);
}

/// Presents every context of the realm that drew since its last present
/// and handles context loss reported by the service. Call after each
/// script task (the compositor shows the new image without a repaint).
pub fn present_all(env: &crate::Env) {
    type Slot = Option<std::sync::Arc<crate::canvas::PlaceholderSlot>>;
    let live: Vec<(Rc<RefCell<Context>>, bool, Slot)> = {
        let mut reg = env.webgl.borrow_mut();
        reg.contexts.retain(|(w, _)| w.strong_count() > 0);
        reg.canvases.retain(|_, w| w.strong_count() > 0);
        reg.contexts
            .iter()
            .filter_map(|(w, out)| {
                let c = w.upgrade()?;
                Some(match out {
                    Output::Surface => (c, true, None),
                    Output::Offscreen => (c, false, None),
                    Output::Linked(slot) => (c, true, Some(slot.clone())),
                })
            })
            .collect()
    };
    for (c, presents, slot) in live {
        let Ok(mut c) = c.try_borrow_mut() else {
            continue;
        };
        c.poll();
        if !presents {
            c.flush();
            continue;
        }
        let sent = c.present();
        if sent && let Some(slot) = slot {
            let frame = c.snapshot().map(|(width, height, data)| {
                rustomium_canvas::Image::from_rgba(rustomium_canvas::RgbaImage {
                    width,
                    height,
                    data,
                })
            });
            crate::canvas::push_placeholder_frame(&slot, frame);
        }
    }
}

/// A surface key and its drawing-buffer size.
pub type WebGlSurface = (u64, (u32, u32));

/// The WebGL surface a `<canvas>` paints and its drawing-buffer size.
pub fn webgl_surface(env: &crate::Env, node: NodeId) -> Option<(u64, (u32, u32))> {
    let c = env.webgl.borrow().canvases.get(&node)?.upgrade()?;
    let c = c.try_borrow().ok()?;
    if c.is_lost() {
        return None;
    }
    Some((c.surface, c.drawing_buffer_size()))
}

/// Every `<canvas>` with a live WebGL context: (element, surface, size).
pub fn webgl_canvases(env: &crate::Env) -> Vec<(NodeId, WebGlSurface)> {
    let nodes: Vec<NodeId> = env.webgl.borrow().canvases.keys().copied().collect();
    nodes
        .into_iter()
        .filter_map(|n| webgl_surface(env, n).map(|s| (n, s)))
        .collect()
}

/// Whether the realm has WebGL contexts (the renderer keeps presenting).
pub fn has_contexts(env: &crate::Env) -> bool {
    env.webgl
        .borrow()
        .contexts
        .iter()
        .any(|(w, _)| w.strong_count() > 0)
}
