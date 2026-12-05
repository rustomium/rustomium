//! Headless pixel tests: GLSL through the translator, commands through the
//! service, pixels read back. Skipped when no adapter is available.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rustomium_webgl::glsl::{self, AttrInput, CompileOptions, Stage, TargetKind};
use rustomium_webgl::protocol::*;
use rustomium_webgl_gpu::{Gpu, Service, SurfaceStore};

mod support;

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
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .or_else(|_| {
                pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    force_fallback_adapter: true,
                    ..Default::default()
                }))
            })
            .ok();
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

struct Ctx {
    svc: Service,
    cmds: Vec<Command>,
    /// Last: dropped after the service's device.
    _gpu: support::GpuLock,
}

const C: ContextId = 1;

impl Ctx {
    fn new(attrs: ContextAttrs, w: u32, h: u32) -> Option<Ctx> {
        let (lock, gpu) = gpu()?;
        let mut svc = Service::new(gpu, SurfaceStore::default(), 1);
        let r = svc.handle(ToGl::Create {
            context: C,
            attrs,
            size: (w, h),
            webgl2: true,
        });
        assert!(matches!(r[0], FromGl::Created { .. }), "{r:?}");
        Some(Ctx {
            svc,
            cmds: Vec::new(),
            _gpu: lock,
        })
    }
    fn flush(&mut self) -> Vec<FromGl> {
        let commands = std::mem::take(&mut self.cmds);
        self.svc.handle(ToGl::Batch {
            context: C,
            commands,
        })
    }
    fn read(&mut self, fb: Option<ObjectId>, x: u32, y: u32, w: u32, h: u32) -> Vec<u8> {
        let r = self.flush();
        assert!(r.is_empty(), "{r:?}");
        let r = self.svc.handle(ToGl::Readback {
            context: C,
            id: 7,
            read: Read::Pixels {
                framebuffer: fb,
                attachment: 0,
                x,
                y,
                width: w,
                height: h,
            },
        });
        match &r[..] {
            [FromGl::Pixels { data, .. }] => data.clone(),
            other => panic!("{other:?}"),
        }
    }
    /// Compiles and registers a program; returns (program, vs, fs, layout).
    fn program(&mut self, id: u32, vs: &str, fs: &str, inputs: &[AttrInput]) -> glsl::Program {
        let o = CompileOptions {
            webgl2: true,
            macros: Vec::new(),
        };
        let v = glsl::compile(vs, Stage::Vertex, &o).unwrap();
        let f = glsl::compile(fs, Stage::Fragment, &o).unwrap();
        let p = glsl::link(&v, &f, &HashMap::new(), 16).unwrap();
        self.cmds.push(Command::Program {
            id,
            samplers: p.samplers.clone(),
            vertex_uniform_size: p.vertex_uniform_size,
            fragment_uniform_size: p.fragment_uniform_size,
        });
        self.cmds.push(Command::Module {
            id: id + 1,
            stage: Stage::Vertex,
            wgsl: p.vertex_module(inputs, false),
        });
        self.cmds.push(Command::Module {
            id: id + 2,
            stage: Stage::Fragment,
            wgsl: p.fragment_module(&[Some(TargetKind::Float)], false),
        });
        p
    }
}

fn state() -> PipelineState {
    PipelineState {
        topology: Topology::Triangles,
        cull_front: None,
        front_ccw: true,
        depth: None,
        stencil: None,
        blend: None,
        color_mask: [true; 4],
        polygon_offset: None,
        alpha_to_coverage: false,
    }
}

fn floats(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

fn draw(program: u32, buffer: u32, count: u32, size: (i32, i32)) -> Draw {
    Draw {
        framebuffer: None,
        program,
        vertex_module: program + 1,
        fragment_module: program + 2,
        state: state(),
        buffers: vec![VertexBuffer {
            source: VertexSource::Buffer(buffer),
            offset: 0,
            stride: 8,
            per_instance: false,
            attributes: vec![VertexAttribute {
                location: 0,
                format: VertexFormat::Float32x2,
                offset: 0,
            }],
        }],
        index: None,
        first: 0,
        count,
        instances: 1,
        first_instance: 0,
        viewport: [0, 0, size.0, size.1],
        depth_range: [0.0, 1.0],
        scissor: None,
        stencil_ref: 0,
        blend_color: [0.0; 4],
        textures: Vec::new(),
        draw_buffers: 1,
    }
}

const VS: &str = "attribute vec2 p; void main() { gl_Position = vec4(p, 0.0, 1.0); }";
const FS: &str =
    "precision mediump float; uniform vec4 color; void main() { gl_FragColor = color; }";

fn attrs() -> ContextAttrs {
    ContextAttrs {
        antialias: false,
        ..Default::default()
    }
}

fn px(data: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * w + x) * 4) as usize;
    [data[i], data[i + 1], data[i + 2], data[i + 3]]
}

#[test]
fn clear_and_triangle_orientation() {
    let Some(mut c) = Ctx::new(attrs(), 16, 16) else {
        return;
    };
    let p = c.program(10, VS, FS, &[AttrInput::Float]);
    c.cmds.push(Command::Clear(Clear {
        framebuffer: None,
        color: Some([0.0, 0.0, 1.0, 1.0]),
        color_mask: [true; 4],
        depth: None,
        stencil: None,
        scissor: None,
        draw_buffers: 1,
    }));
    // A triangle covering the bottom-left half (GL: y up).
    c.cmds.push(Command::BufferData {
        id: 1,
        size: 24,
        index: false,
        data: Some(floats(&[-1.0, -1.0, 1.0, -1.0, -1.0, 1.0])),
    });
    let mut u = vec![0u8; p.fragment_uniform_size as usize];
    u[..16].copy_from_slice(&floats(&[1.0, 0.0, 0.0, 1.0]));
    c.cmds.push(Command::Uniforms {
        program: 10,
        stage: Stage::Fragment,
        data: u,
    });
    c.cmds
        .push(Command::Draw(Box::new(draw(10, 1, 3, (16, 16)))));
    let d = c.read(None, 0, 0, 16, 16);
    // Row 0 of a readback is the bottom row (GL order).
    assert_eq!(px(&d, 16, 1, 1), [255, 0, 0, 255], "bottom-left is red");
    assert_eq!(px(&d, 16, 14, 14), [0, 0, 255, 255], "top-right stays blue");
}

#[test]
fn viewport_larger_than_target_and_scissor() {
    let Some(mut c) = Ctx::new(attrs(), 16, 16) else {
        return;
    };
    let p = c.program(10, VS, FS, &[AttrInput::Float]);
    c.cmds.push(Command::Clear(Clear {
        framebuffer: None,
        color: Some([0.0; 4]),
        color_mask: [true; 4],
        depth: None,
        stencil: None,
        scissor: None,
        draw_buffers: 1,
    }));
    // A full-viewport quad drawn with a viewport of 32x32 at (-8,-8):
    // covers everything; a scissor limits it to x < 4.
    c.cmds.push(Command::BufferData {
        id: 1,
        size: 48,
        index: false,
        data: Some(floats(&[
            -1., -1., 1., -1., -1., 1., -1., 1., 1., -1., 1., 1.,
        ])),
    });
    let mut u = vec![0u8; p.fragment_uniform_size as usize];
    u[..16].copy_from_slice(&floats(&[0.0, 1.0, 0.0, 1.0]));
    c.cmds.push(Command::Uniforms {
        program: 10,
        stage: Stage::Fragment,
        data: u,
    });
    let mut d = draw(10, 1, 6, (32, 32));
    d.viewport = [-8, -8, 32, 32];
    d.scissor = Some([0, 0, 4, 16]);
    c.cmds.push(Command::Draw(Box::new(d)));
    let px_data = c.read(None, 0, 0, 16, 16);
    assert_eq!(px(&px_data, 16, 2, 8), [0, 255, 0, 255]);
    assert_eq!(px(&px_data, 16, 8, 8), [0, 0, 0, 0]);
    // A half-size viewport in the top-right quadrant.
    let mut d = draw(10, 1, 6, (8, 8));
    d.viewport = [8, 8, 8, 8];
    c.cmds.push(Command::Draw(Box::new(d)));
    let px_data = c.read(None, 0, 0, 16, 16);
    assert_eq!(px(&px_data, 16, 12, 12), [0, 255, 0, 255]);
    assert_eq!(px(&px_data, 16, 12, 4), [0, 0, 0, 0]);
}

#[test]
fn textured_quad_and_render_to_texture() {
    let Some(mut c) = Ctx::new(attrs(), 8, 8) else {
        return;
    };
    let vs = "attribute vec2 p; varying vec2 uv; void main() { uv = p * 0.5 + 0.5; gl_Position = vec4(p, 0.0, 1.0); }";
    let fs = "precision mediump float; varying vec2 uv; uniform sampler2D t; void main() { gl_FragColor = texture2D(t, uv); }";
    let p = c.program(10, vs, fs, &[AttrInput::Float]);
    assert_eq!(p.samplers.len(), 1);
    // 2x2 texture: row 0 (t = 0, bottom) red/green, row 1 blue/white.
    c.cmds.push(Command::TextureStorage {
        id: 5,
        desc: TextureDesc {
            dim: TexDim::D2,
            format: TexFormat::Rgba8,
            width: 2,
            height: 2,
            depth: 1,
            levels: 1,
            samples: 1,
        },
    });
    c.cmds.push(Command::TexImage {
        id: 5,
        level: 0,
        layer: 0,
        x: 0,
        y: 0,
        z: 0,
        width: 2,
        height: 2,
        depth: 1,
        data: vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ],
    });
    c.cmds.push(Command::BufferData {
        id: 1,
        size: 48,
        index: false,
        data: Some(floats(&[
            -1., -1., 1., -1., -1., 1., -1., 1., 1., -1., 1., 1.,
        ])),
    });
    let sampler = SamplerDesc {
        wrap: [Wrap::Clamp; 3],
        mag_linear: false,
        min_linear: false,
        mip: None,
        min_lod: 0,
        max_lod: 1000,
        anisotropy: 1,
        compare: None,
    };
    let mut d = draw(10, 1, 6, (8, 8));
    d.textures = vec![TextureBinding {
        binding: 2,
        texture: Some(5),
        dim: TexDim::D2,
        sampler,
    }];
    c.cmds.push(Command::Draw(Box::new(d.clone())));
    let data = c.read(None, 0, 0, 8, 8);
    assert_eq!(px(&data, 8, 1, 1), [255, 0, 0, 255], "bottom-left texel");
    assert_eq!(px(&data, 8, 6, 1), [0, 255, 0, 255], "bottom-right texel");
    assert_eq!(px(&data, 8, 1, 6), [0, 0, 255, 255], "top-left texel");
    // Render the quad into a texture, then sample that texture: GL keeps
    // orientation through render-to-texture.
    c.cmds.push(Command::TextureStorage {
        id: 6,
        desc: TextureDesc {
            dim: TexDim::D2,
            format: TexFormat::Rgba8,
            width: 8,
            height: 8,
            depth: 1,
            levels: 1,
            samples: 1,
        },
    });
    c.cmds.push(Command::Framebuffer {
        id: 7,
        color: vec![Some(Attachment::Texture {
            texture: 6,
            level: 0,
            layer: 0,
        })],
        depth_stencil: None,
    });
    let mut rt = d.clone();
    rt.framebuffer = Some(7);
    c.cmds.push(Command::Draw(Box::new(rt)));
    let mut d2 = d.clone();
    d2.textures[0].texture = Some(6);
    c.cmds.push(Command::Draw(Box::new(d2)));
    let data = c.read(None, 0, 0, 8, 8);
    assert_eq!(px(&data, 8, 1, 1), [255, 0, 0, 255]);
    assert_eq!(px(&data, 8, 1, 6), [0, 0, 255, 255]);
    let fbo = c.read(Some(7), 0, 0, 8, 8);
    assert_eq!(px(&fbo, 8, 6, 1), [0, 255, 0, 255]);
}

#[test]
fn depth_test_and_indexed_u8() {
    let Some(mut c) = Ctx::new(
        ContextAttrs {
            antialias: false,
            depth: true,
            ..Default::default()
        },
        8,
        8,
    ) else {
        return;
    };
    let vs = "attribute vec3 p; void main() { gl_Position = vec4(p, 1.0); }";
    let p = c.program(10, vs, FS, &[AttrInput::Float]);
    c.cmds.push(Command::Clear(Clear {
        framebuffer: None,
        color: Some([0.0; 4]),
        color_mask: [true; 4],
        depth: Some(1.0),
        stencil: None,
        scissor: None,
        draw_buffers: 1,
    }));
    // Two full-screen quads: near (z = -0.5) red first, far (z = 0.5) green second.
    let quad = |z: f32| vec![-1., -1., z, 1., -1., z, -1., 1., z, 1., 1., z];
    let mut v = quad(-0.5);
    v.extend(quad(0.5));
    c.cmds.push(Command::BufferData {
        id: 1,
        size: 96,
        index: false,
        data: Some(floats(&v)),
    });
    c.cmds.push(Command::BufferData {
        id: 2,
        size: 12,
        index: true,
        data: Some(vec![0, 1, 2, 2, 1, 3, 4, 5, 6, 6, 5, 7]),
    });
    let mut st = state();
    st.depth = Some((Compare::Less, true));
    for (i, col) in [[1.0, 0.0, 0.0, 1.0], [0.0, 1.0, 0.0, 1.0]]
        .iter()
        .enumerate()
    {
        let mut u = vec![0u8; p.fragment_uniform_size as usize];
        u[..16].copy_from_slice(&floats(col));
        c.cmds.push(Command::Uniforms {
            program: 10,
            stage: Stage::Fragment,
            data: u,
        });
        let mut d = draw(10, 1, 6, (8, 8));
        d.state = st;
        d.buffers[0].stride = 12;
        d.buffers[0].attributes[0].format = VertexFormat::Float32x3;
        d.index = Some((2, IndexFormat::U8, i as u64 * 6));
        c.cmds.push(Command::Draw(Box::new(d)));
    }
    let data = c.read(None, 0, 0, 8, 8);
    assert_eq!(px(&data, 8, 4, 4), [255, 0, 0, 255], "the near quad wins");
}

// ---- security ----

#[test]
fn out_of_range_draws_lose_the_context_not_the_process() {
    let Some(mut c) = Ctx::new(attrs(), 8, 8) else {
        return;
    };
    c.program(10, VS, FS, &[AttrInput::Float]);
    c.cmds.push(Command::BufferData {
        id: 1,
        size: 24,
        index: false,
        data: Some(vec![0; 24]),
    });
    // 3 vertices of 8 bytes exist; drawing 1000 reads far past the end.
    c.cmds
        .push(Command::Draw(Box::new(draw(10, 1, 1000, (8, 8)))));
    let r = c.flush();
    assert!(matches!(&r[..], [FromGl::Lost { .. }]), "{r:?}");
}

#[test]
fn indices_past_the_vertex_buffer_are_rejected() {
    let Some(mut c) = Ctx::new(attrs(), 8, 8) else {
        return;
    };
    c.program(10, VS, FS, &[AttrInput::Float]);
    c.cmds.push(Command::BufferData {
        id: 1,
        size: 24,
        index: false,
        data: Some(vec![0; 24]),
    });
    c.cmds.push(Command::BufferData {
        id: 2,
        size: 6,
        index: true,
        data: Some(
            [0u16, 1, 60000]
                .iter()
                .flat_map(|i| i.to_le_bytes())
                .collect(),
        ),
    });
    let mut d = draw(10, 1, 3, (8, 8));
    d.index = Some((2, IndexFormat::U16, 0));
    c.cmds.push(Command::Draw(Box::new(d)));
    let r = c.flush();
    assert!(matches!(&r[..], [FromGl::Lost { .. }]), "{r:?}");
}

#[test]
fn huge_allocations_are_refused() {
    let Some(mut c) = Ctx::new(attrs(), 8, 8) else {
        return;
    };
    c.cmds.push(Command::BufferData {
        id: 1,
        size: 1 << 40,
        index: false,
        data: None,
    });
    assert!(matches!(&c.flush()[..], [FromGl::Lost { .. }]));
    let Some(mut c) = Ctx::new(attrs(), 8, 8) else {
        return;
    };
    // Many large textures exceed the per-context budget.
    for i in 0..40 {
        c.cmds.push(Command::TextureStorage {
            id: 100 + i,
            desc: TextureDesc {
                dim: TexDim::D2,
                format: TexFormat::Rgba32F,
                width: 2048,
                height: 2048,
                depth: 1,
                levels: 1,
                samples: 1,
            },
        });
    }
    assert!(matches!(&c.flush()[..], [FromGl::Lost { .. }]));
}

#[test]
fn malformed_wgsl_and_bad_handles_lose_the_context() {
    let Some(mut c) = Ctx::new(attrs(), 8, 8) else {
        return;
    };
    c.cmds.push(Command::Module {
        id: 3,
        stage: Stage::Vertex,
        wgsl: "fn main( {".into(),
    });
    assert!(matches!(&c.flush()[..], [FromGl::Lost { .. }]));
    let Some(mut c) = Ctx::new(attrs(), 8, 8) else {
        return;
    };
    c.cmds.push(Command::TexImage {
        id: 99,
        level: 0,
        layer: 0,
        x: 0,
        y: 0,
        z: 0,
        width: 1,
        height: 1,
        depth: 1,
        data: vec![0; 4],
    });
    assert!(matches!(&c.flush()[..], [FromGl::Lost { .. }]));
    let Some(mut c) = Ctx::new(attrs(), 8, 8) else {
        return;
    };
    c.cmds.push(Command::TextureStorage {
        id: 5,
        desc: TextureDesc {
            dim: TexDim::D2,
            format: TexFormat::Rgba8,
            width: 2,
            height: 2,
            depth: 1,
            levels: 1,
            samples: 1,
        },
    });
    c.cmds.push(Command::TexImage {
        id: 5,
        level: 0,
        layer: 0,
        x: 1,
        y: 1,
        z: 0,
        width: 2,
        height: 2,
        depth: 1,
        data: vec![0; 16],
    });
    assert!(matches!(&c.flush()[..], [FromGl::Lost { .. }]));
    // After loss, further batches are ignored and readbacks answer empty.
    assert!(c.flush().is_empty());
}

#[test]
fn present_updates_the_surface() {
    // The lock first: dropped after the device.
    let Some((_gpu, gpu)) = gpu() else { return };
    let store = SurfaceStore::default();
    let mut svc = Service::new(gpu, store.clone(), 3);
    let r = svc.handle(ToGl::Create {
        context: 1,
        attrs: attrs(),
        size: (4, 4),
        webgl2: false,
    });
    let FromGl::Created { surface, .. } = r[0] else {
        panic!()
    };
    assert!(store.owned_by(surface, 3));
    assert!(!store.owned_by(surface, 4));
    let g0 = store.get(surface).unwrap().generation;
    svc.handle(ToGl::Batch {
        context: 1,
        commands: vec![
            Command::Clear(Clear {
                framebuffer: None,
                color: Some([1.0, 0.0, 0.0, 1.0]),
                color_mask: [true; 4],
                depth: None,
                stencil: None,
                scissor: None,
                draw_buffers: 1,
            }),
            Command::Present,
        ],
    });
    assert!(store.get(surface).unwrap().generation > g0);
    let r = svc.handle(ToGl::Readback {
        context: 1,
        id: 1,
        read: Read::Presented,
    });
    let FromGl::Pixels { data, .. } = &r[0] else {
        panic!()
    };
    assert_eq!(&data[..4], &[255, 0, 0, 255]);
    drop(svc);
    assert!(
        store.get(surface).is_none(),
        "surfaces die with the service"
    );
}
