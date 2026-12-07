//! The renderer-side GL state machine driving the real service in process:
//! GL calls in, pixels out (no JS, no IPC).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rustomium_webgl::context::{Context, Pixels, Transport};
use rustomium_webgl::gl::*;
use rustomium_webgl::glsl::Scalar;
use rustomium_webgl::protocol::{ContextAttrs, FromGl, ToGl};
use rustomium_webgl_gpu::{Gpu, Service, SurfaceStore};

mod support;

struct Direct {
    svc: RefCell<Service>,
    pending: RefCell<Vec<FromGl>>,
    /// Last: dropped after the service's device.
    _gpu: support::GpuLock,
}

impl Transport for Direct {
    fn send(&self, msg: ToGl) -> bool {
        let r = self.svc.borrow_mut().handle(msg);
        self.pending.borrow_mut().extend(r);
        true
    }
    fn call(&self, msg: ToGl, want: &dyn Fn(&FromGl) -> bool) -> Option<FromGl> {
        let r = self.svc.borrow_mut().handle(msg);
        let mut found = None;
        for m in r {
            if found.is_none() && want(&m) {
                found = Some(m);
            } else {
                self.pending.borrow_mut().push(m);
            }
        }
        found
    }
    fn poll(&self) -> Vec<FromGl> {
        std::mem::take(&mut *self.pending.borrow_mut())
    }
    fn requeue(&self, msgs: Vec<FromGl>) {
        self.pending.borrow_mut().extend(msgs);
    }
}

/// A device, with the lock that keeps other GPU tests waiting.
fn gpu() -> Option<(support::GpuLock, Gpu)> {
    let lock = support::gpu_lock();
    let backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::PRIMARY);
    let mut backend_options = wgpu::BackendOptions::from_env_or_default();
    backend_options.dx12.shader_compiler = rustomium_gfx::dx12_shader_compiler(backends);
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends,
        backend_options,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter =
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).ok();
    let Some(adapter) = adapter else {
        assert!(
            std::env::var_os("RUSTOMIUM_WEBGL_REQUIRE_GPU").is_none(),
            "no GPU adapter"
        );
        return None;
    };
    let (device, queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()?;
    device.on_uncaptured_error(Arc::new(|e| panic!("uncaptured GPU error: {e}")));
    let gpu = Gpu {
        device,
        queue,
        lost: Arc::new(AtomicBool::new(false)),
    };
    Some((lock, gpu))
}

fn context(webgl2: bool, w: u32, h: u32) -> Option<(Context, Rc<Direct>)> {
    let (lock, gpu) = gpu()?;
    let t = Rc::new(Direct {
        svc: RefCell::new(Service::new(gpu, SurfaceStore::default(), 1)),
        pending: RefCell::new(Vec::new()),
        _gpu: lock,
    });
    let attrs = ContextAttrs {
        antialias: false,
        ..Default::default()
    };
    let c = Context::new(t.clone(), 1, attrs, webgl2, w, h).expect("context");
    Some((c, t))
}

fn program(c: &mut Context, vs: &str, fs: &str) -> u32 {
    let v = c.create_shader(VERTEX_SHADER).unwrap();
    c.shader_source(v, vs.into());
    c.compile_shader(v);
    assert_eq!(c.get_shader_info_log(v).unwrap(), "");
    let f = c.create_shader(FRAGMENT_SHADER).unwrap();
    c.shader_source(f, fs.into());
    c.compile_shader(f);
    assert_eq!(c.get_shader_info_log(f).unwrap(), "");
    let p = c.create_program();
    c.attach_shader(p, v);
    c.attach_shader(p, f);
    c.link_program(p);
    assert_eq!(c.get_program_info_log(p).unwrap(), "");
    c.use_program(Some(p));
    p
}

fn floats(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

fn px(d: &[u8], w: usize, x: usize, y: usize) -> [u8; 4] {
    let i = (y * w + x) * 4;
    [d[i], d[i + 1], d[i + 2], d[i + 3]]
}

#[test]
fn triangle_through_the_state_machine() {
    let Some((mut c, _t)) = context(false, 32, 32) else {
        return;
    };
    let p = program(
        &mut c,
        "attribute vec2 pos; attribute vec3 col; varying vec3 v; void main() { v = col; gl_Position = vec4(pos, 0.0, 1.0); }",
        "precision mediump float; varying vec3 v; uniform float k; void main() { gl_FragColor = vec4(v * k, 1.0); }",
    );
    let b = c.create_buffer();
    c.bind_buffer(ARRAY_BUFFER, Some(b));
    // Interleaved position + colour (all red), a full-screen pair of triangles.
    let mut data = Vec::new();
    for (x, y) in [
        (-1.0, -1.0),
        (1.0, -1.0),
        (-1.0, 1.0),
        (-1.0, 1.0),
        (1.0, -1.0),
        (1.0, 1.0),
    ] {
        data.extend([x, y, 1.0, 0.0, 0.0]);
    }
    c.buffer_data(ARRAY_BUFFER, Ok(floats(&data)), STATIC_DRAW);
    let pos = c.get_attrib_location(p, "pos") as u32;
    let col = c.get_attrib_location(p, "col") as u32;
    c.enable_vertex_attrib_array(pos, true);
    c.vertex_attrib_pointer(pos, 2, FLOAT, false, 20, 0, false);
    c.enable_vertex_attrib_array(col, true);
    c.vertex_attrib_pointer(col, 3, FLOAT, false, 20, 8, false);
    let k = c.get_uniform_location(p, "k");
    assert!(k.is_some());
    c.uniform(k, Scalar::Float, 1, None, &[0.5f32.to_bits()]);
    c.clear_color([0.0, 0.0, 1.0, 1.0]);
    c.clear(COLOR_BUFFER_BIT);
    c.draw_arrays(TRIANGLES, 0, 6, 1);
    assert_eq!(c.get_error(), NO_ERROR);
    let d = c.read_pixels(0, 0, 32, 32, RGBA, UNSIGNED_BYTE).unwrap();
    let p = px(&d, 32, 16, 16);
    assert!(
        (127..=128).contains(&p[0]) && p[1..] == [0, 0, 255],
        "{p:?}"
    );
    // Drawing past the end of the buffer is INVALID_OPERATION, not a draw.
    c.draw_arrays(TRIANGLES, 0, 60, 1);
    assert_eq!(c.get_error(), INVALID_OPERATION);
    assert!(!c.is_lost());
}

#[test]
fn texture_upload_with_flip_and_elements() {
    let Some((mut c, _t)) = context(false, 4, 4) else {
        return;
    };
    let p = program(
        &mut c,
        "attribute vec2 pos; varying vec2 uv; void main() { uv = pos * 0.5 + 0.5; gl_Position = vec4(pos, 0.0, 1.0); }",
        "precision mediump float; varying vec2 uv; uniform sampler2D t; void main() { gl_FragColor = texture2D(t, uv); }",
    );
    let tex = c.create_texture();
    c.bind_texture(TEXTURE_2D, Some(tex));
    c.tex_parameter(TEXTURE_2D, TEXTURE_MIN_FILTER, NEAREST as i64, 0.0);
    c.tex_parameter(TEXTURE_2D, TEXTURE_MAG_FILTER, NEAREST as i64, 0.0);
    c.tex_parameter(TEXTURE_2D, TEXTURE_WRAP_S, CLAMP_TO_EDGE as i64, 0.0);
    c.tex_parameter(TEXTURE_2D, TEXTURE_WRAP_T, CLAMP_TO_EDGE as i64, 0.0);
    // A DOM-like source: top row red, bottom row green; FLIP_Y puts the
    // top row at t = 1 (GL convention).
    c.pixel_store(UNPACK_FLIP_Y_WEBGL, 1);
    let img = [
        255, 0, 0, 255, 255, 0, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255,
    ];
    c.tex_image(
        TEXTURE_2D,
        0,
        RGBA,
        0,
        0,
        1,
        0,
        RGBA,
        UNSIGNED_BYTE,
        Pixels::Rgba8 {
            width: 2,
            height: 2,
            data: &img,
        },
    );
    assert_eq!(c.get_error(), NO_ERROR);
    let s = c.get_uniform_location(p, "t");
    c.uniform(s, Scalar::Int, 1, None, &[0]);
    let b = c.create_buffer();
    c.bind_buffer(ARRAY_BUFFER, Some(b));
    c.buffer_data(
        ARRAY_BUFFER,
        Ok(floats(&[-1.0, -1.0, 1.0, -1.0, -1.0, 1.0, 1.0, 1.0])),
        STATIC_DRAW,
    );
    c.enable_vertex_attrib_array(0, true);
    c.vertex_attrib_pointer(0, 2, FLOAT, false, 0, 0, false);
    let e = c.create_buffer();
    c.bind_buffer(ELEMENT_ARRAY_BUFFER, Some(e));
    c.buffer_data(
        ELEMENT_ARRAY_BUFFER,
        Ok(vec![0, 1, 2, 2, 1, 3]),
        STATIC_DRAW,
    );
    c.draw_elements(TRIANGLES, 6, UNSIGNED_BYTE, 0, 1);
    assert_eq!(c.get_error(), NO_ERROR);
    let d = c.read_pixels(0, 0, 4, 4, RGBA, UNSIGNED_BYTE).unwrap();
    // readPixels row 0 is the bottom: green there, red at the top.
    assert_eq!(px(&d, 4, 1, 0), [0, 255, 0, 255]);
    assert_eq!(px(&d, 4, 1, 3), [255, 0, 0, 255]);
    // An index past the vertex data: INVALID_OPERATION.
    c.buffer_data(ELEMENT_ARRAY_BUFFER, Ok(vec![0, 1, 9]), STATIC_DRAW);
    c.draw_elements(TRIANGLES, 3, UNSIGNED_BYTE, 0, 1);
    assert_eq!(c.get_error(), INVALID_OPERATION);
}

#[test]
fn errors_without_round_trips() {
    let Some((mut c, _t)) = context(true, 4, 4) else {
        return;
    };
    c.bind_buffer(0x1234, None);
    assert_eq!(c.get_error(), INVALID_ENUM);
    c.draw_arrays(TRIANGLES, 0, 3, 1);
    assert_eq!(c.get_error(), INVALID_OPERATION, "no program");
    let s = c.create_shader(VERTEX_SHADER).unwrap();
    c.shader_source(
        s,
        "void main() { gl_Position = vec4(undefined_name); }".into(),
    );
    c.compile_shader(s);
    assert!(
        c.get_shader_info_log(s)
            .unwrap()
            .contains("undeclared identifier")
    );
    let fb = c.create_framebuffer();
    c.bind_framebuffer(FRAMEBUFFER, Some(fb));
    assert_eq!(
        c.check_framebuffer_status(FRAMEBUFFER),
        FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT
    );
    c.clear(COLOR_BUFFER_BIT);
    assert_eq!(c.get_error(), INVALID_FRAMEBUFFER_OPERATION);
    assert_eq!(c.get_error(), NO_ERROR);
}

#[test]
fn webgl2_render_to_float_texture_and_lose_context() {
    let Some((mut c, _t)) = context(true, 4, 4) else {
        return;
    };
    assert!(c.enable_extension("EXT_color_buffer_float"));
    let p = program(
        &mut c,
        "#version 300 es\nin vec2 pos; void main() { gl_Position = vec4(pos, 0.0, 1.0); }",
        "#version 300 es\nprecision highp float; out vec4 o; void main() { o = vec4(2.5, -1.0, 0.25, 1.0); }",
    );
    let _ = p;
    let tex = c.create_texture();
    c.bind_texture(TEXTURE_2D, Some(tex));
    c.tex_storage(TEXTURE_2D, 1, RGBA32F, 4, 4, 1);
    let fb = c.create_framebuffer();
    c.bind_framebuffer(FRAMEBUFFER, Some(fb));
    c.framebuffer_texture(FRAMEBUFFER, COLOR_ATTACHMENT0, TEXTURE_2D, Some(tex), 0, 0);
    assert_eq!(
        c.check_framebuffer_status(FRAMEBUFFER),
        FRAMEBUFFER_COMPLETE
    );
    let vao = c.create_vertex_array();
    c.bind_vertex_array(Some(vao));
    let b = c.create_buffer();
    c.bind_buffer(ARRAY_BUFFER, Some(b));
    c.buffer_data(
        ARRAY_BUFFER,
        Ok(floats(&[-1.0, -1.0, 3.0, -1.0, -1.0, 3.0])),
        STATIC_DRAW,
    );
    c.enable_vertex_attrib_array(0, true);
    c.vertex_attrib_pointer(0, 2, FLOAT, false, 0, 0, false);
    c.viewport([0, 0, 4, 4]);
    c.draw_arrays(TRIANGLES, 0, 3, 1);
    assert_eq!(c.get_error(), NO_ERROR);
    let d = c.read_pixels(0, 0, 1, 1, RGBA, FLOAT).unwrap();
    let f: Vec<f32> = d
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    assert_eq!(f, vec![2.5, -1.0, 0.25, 1.0]);
    assert!(c.lose_context());
    assert!(c.is_lost());
    assert_eq!(c.get_error(), CONTEXT_LOST_WEBGL);
    assert_eq!(c.get_error(), NO_ERROR);
}

/// `framebufferTextureLayer()` (textarget 0: the texture's own target)
/// attaches one layer of a 2D array texture; a 2D texture is refused.
#[test]
fn webgl2_render_to_a_2d_array_layer() {
    let Some((mut c, _t)) = context(true, 4, 4) else {
        return;
    };
    let arr = c.create_texture();
    c.bind_texture(TEXTURE_2D_ARRAY, Some(arr));
    c.tex_storage(TEXTURE_2D_ARRAY, 1, RGBA8, 4, 4, 3);
    let fb = c.create_framebuffer();
    c.bind_framebuffer(FRAMEBUFFER, Some(fb));
    c.framebuffer_texture(FRAMEBUFFER, COLOR_ATTACHMENT0, 0, Some(arr), 0, 2);
    assert_eq!(c.get_error(), NO_ERROR);
    assert_eq!(
        c.check_framebuffer_status(FRAMEBUFFER),
        FRAMEBUFFER_COMPLETE
    );
    c.clear_color([0.0, 1.0, 0.0, 1.0]);
    c.clear(COLOR_BUFFER_BIT);
    assert_eq!(
        c.read_pixels(0, 0, 1, 1, RGBA, UNSIGNED_BYTE).unwrap(),
        vec![0, 255, 0, 255]
    );
    let flat = c.create_texture();
    c.bind_texture(TEXTURE_2D, Some(flat));
    c.tex_storage(TEXTURE_2D, 1, RGBA8, 4, 4, 1);
    c.framebuffer_texture(FRAMEBUFFER, COLOR_ATTACHMENT0, 0, Some(flat), 0, 0);
    assert_eq!(c.get_error(), INVALID_OPERATION);
}

#[test]
fn discarding_clears_a_preserved_drawing_buffer() {
    let Some((lock, gpu)) = gpu() else {
        return;
    };
    let t = Rc::new(Direct {
        svc: RefCell::new(Service::new(gpu, SurfaceStore::default(), 1)),
        pending: RefCell::new(Vec::new()),
        _gpu: lock,
    });
    let attrs = ContextAttrs {
        antialias: false,
        preserve_drawing_buffer: true,
        ..Default::default()
    };
    let mut c = Context::new(t.clone(), 1, attrs, true, 4, 4).expect("context");
    c.clear_color([1.0, 0.0, 0.0, 1.0]);
    c.clear(COLOR_BUFFER_BIT);
    assert_eq!(
        c.read_pixels(0, 0, 1, 1, RGBA, UNSIGNED_BYTE).unwrap(),
        vec![255, 0, 0, 255]
    );
    // What transferToImageBitmap does: the buffer starts over cleared
    // even though the context preserves it.
    c.discard_drawing_buffer();
    assert_eq!(
        c.read_pixels(0, 0, 1, 1, RGBA, UNSIGNED_BYTE).unwrap(),
        vec![0, 0, 0, 0]
    );
    assert_eq!(c.get_error(), NO_ERROR);
}

#[test]
fn uniform_blocks_read_std140_buffers() {
    let Some((mut c, _t)) = context(true, 4, 4) else {
        return;
    };
    let p = program(
        &mut c,
        "#version 300 es\nin vec2 pos; layout(std140) uniform Frame { float scale; vec3 tint; mat2 rot; } frame; void main() { gl_Position = vec4(frame.rot * pos * frame.scale, 0.0, 1.0); }",
        "#version 300 es\nprecision highp float; layout(std140) uniform Frame { float scale; vec3 tint; mat2 rot; } frame; out vec4 o; void main() { o = vec4(frame.tint, 1.0); }",
    );
    let bi = c.get_uniform_block_index(p, "Frame");
    assert_eq!(bi, 0);
    c.uniform_block_binding(p, bi, 3);
    // std140: scale @0, tint @16, rot @32 (columns at 32 and 48).
    let mut data = vec![0f32; 16];
    data[0] = 1.0;
    data[4..7].copy_from_slice(&[0.0, 1.0, 0.0]);
    data[8] = 1.0; // rot[0] = (1, 0)
    data[13] = 1.0; // rot[1] = (0, 1)
    let ubo = c.create_buffer();
    c.bind_buffer(UNIFORM_BUFFER, Some(ubo));
    c.buffer_data(UNIFORM_BUFFER, Ok(floats(&data)), DYNAMIC_DRAW);
    c.bind_buffer_range(UNIFORM_BUFFER, 3, Some(ubo), 0, 0, false);
    let b = c.create_buffer();
    c.bind_buffer(ARRAY_BUFFER, Some(b));
    c.buffer_data(
        ARRAY_BUFFER,
        Ok(floats(&[-1.0, -1.0, 3.0, -1.0, -1.0, 3.0])),
        STATIC_DRAW,
    );
    c.enable_vertex_attrib_array(0, true);
    c.vertex_attrib_pointer(0, 2, FLOAT, false, 0, 0, false);
    c.draw_arrays(TRIANGLES, 0, 3, 1);
    assert_eq!(c.get_error(), NO_ERROR);
    let d = c.read_pixels(1, 1, 1, 1, RGBA, UNSIGNED_BYTE).unwrap();
    assert_eq!(d, vec![0, 255, 0, 255]);
    // New buffer contents show up in the next draw.
    data[4..7].copy_from_slice(&[1.0, 0.0, 1.0]);
    c.buffer_sub_data(UNIFORM_BUFFER, 0, &floats(&data));
    c.draw_arrays(TRIANGLES, 0, 3, 1);
    let d = c.read_pixels(1, 1, 1, 1, RGBA, UNSIGNED_BYTE).unwrap();
    assert_eq!(d, vec![255, 0, 255, 255]);
    assert_eq!(
        c.get_uniform_indices(p, &["Frame.tint".into(), "nope".into()])
            .unwrap(),
        vec![1, INVALID_INDEX]
    );
}

#[test]
fn point_sprites_have_size_and_coords() {
    let Some((mut c, _t)) = context(false, 16, 16) else {
        return;
    };
    program(
        &mut c,
        "attribute vec2 p; void main() { gl_PointSize = 8.0; gl_Position = vec4(p, 0.0, 1.0); }",
        "precision mediump float; void main() { gl_FragColor = vec4(gl_PointCoord, 0.0, 1.0); }",
    );
    let b = c.create_buffer();
    c.bind_buffer(ARRAY_BUFFER, Some(b));
    c.buffer_data(ARRAY_BUFFER, Ok(floats(&[0.0, 0.0, 0.5, 0.5])), STATIC_DRAW);
    c.enable_vertex_attrib_array(0, true);
    c.vertex_attrib_pointer(0, 2, FLOAT, false, 0, 0, false);
    c.clear(COLOR_BUFFER_BIT);
    c.draw_arrays(POINTS, 0, 1, 1);
    assert_eq!(c.get_error(), NO_ERROR);
    let d = c.read_pixels(0, 0, 16, 16, RGBA, UNSIGNED_BYTE).unwrap();
    // An 8x8 square centred at (8, 8): x 4..12, y 4..12.
    assert_eq!(px(&d, 16, 2, 2), [0, 0, 0, 0]);
    let lo = px(&d, 16, 4, 4); // bottom-left: s ~ 0, t ~ 1 (t runs downwards)
    let hi = px(&d, 16, 11, 11); // top-right: s ~ 1, t ~ 0
    assert!(lo[0] < 40 && lo[1] > 215 && lo[3] == 255, "{lo:?}");
    assert!(hi[0] > 215 && hi[1] < 40, "{hi:?}");
    // The second point (first = 1) alone, at (0.5, 0.5) -> pixel (12, 12).
    c.clear(COLOR_BUFFER_BIT);
    c.draw_arrays(POINTS, 1, 1, 1);
    let d = c.read_pixels(0, 0, 16, 16, RGBA, UNSIGNED_BYTE).unwrap();
    assert_eq!(px(&d, 16, 12, 12)[3], 255);
    assert_eq!(px(&d, 16, 6, 6)[3], 0);
}
