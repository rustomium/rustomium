//! Built-in pipelines: present (flip + alpha), mipmap generation and
//! scissored/masked clears.

use std::collections::HashMap;

const BLIT_WGSL: &str = r#"
struct P { flip: f32, mode: f32, pad0: f32, pad1: f32 }
@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var smp: sampler;
@group(0) @binding(2) var<uniform> params: P;
struct V { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> }
@vertex fn vs(@builtin(vertex_index) i: u32) -> V {
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    var o: V;
    o.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    // uv (0,0) at the top-left output pixel.
    o.uv = vec2<f32>(x, select(y, 1.0 - y, params.flip > 0.5));
    return o;
}
@fragment fn fs(v: V) -> @location(0) vec4<f32> {
    let c = textureSampleLevel(src, smp, v.uv, 0.0);
    // mode 0: copy; 1: opaque (alpha = 1); 2: premultiply.
    if (params.mode > 1.5) { return vec4<f32>(c.rgb * c.a, c.a); }
    if (params.mode > 0.5) { return vec4<f32>(c.rgb, 1.0); }
    return c;
}
"#;

const CLEAR_WGSL: &str = r#"
struct C { color: vec4<f32>, depth: vec4<f32> }
@group(0) @binding(0) var<uniform> c: C;
@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    return vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, c.depth.x, 1.0);
}
@fragment fn fs() -> @location(0) vec4<f32> { return c.color; }
@fragment fn fs_none() {}
"#;

/// Presentation mode of [`Blit::run`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlitMode {
    Copy = 0,
    Opaque = 1,
    Premultiply = 2,
}

pub(crate) struct Blit {
    module: wgpu::ShaderModule,
    layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    pub(crate) linear: wgpu::Sampler,
    pub(crate) nearest: wgpu::Sampler,
    clear_module: wgpu::ShaderModule,
    clear_layout: wgpu::BindGroupLayout,
    clear_pipeline_layout: wgpu::PipelineLayout,
    clear_pipelines: HashMap<ClearKey, wgpu::RenderPipeline>,
}

/// A clear pipeline: color formats with masks, depth/stencil format and
/// which aspects are written.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ClearKey {
    pub(crate) colors: Vec<Option<(wgpu::TextureFormat, u8)>>,
    pub(crate) depth: Option<(wgpu::TextureFormat, bool, Option<u8>)>,
    pub(crate) samples: u32,
}

impl Blit {
    pub(crate) fn new(device: &wgpu::Device) -> Blit {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("webgl blit"),
            source: wgpu::ShaderSource::Wgsl(BLIT_WGSL.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("webgl blit"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(16),
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("webgl blit"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let sampler = |filter| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("webgl blit"),
                mag_filter: filter,
                min_filter: filter,
                ..Default::default()
            })
        };
        let clear_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("webgl clear"),
            source: wgpu::ShaderSource::Wgsl(CLEAR_WGSL.into()),
        });
        let clear_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("webgl clear"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(32),
                },
                count: None,
            }],
        });
        let clear_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("webgl clear"),
                bind_group_layouts: &[Some(&clear_layout)],
                immediate_size: 0,
            });
        Blit {
            module,
            layout,
            pipeline_layout,
            pipelines: HashMap::new(),
            linear: sampler(wgpu::FilterMode::Linear),
            nearest: sampler(wgpu::FilterMode::Nearest),
            clear_module,
            clear_layout,
            clear_pipeline_layout,
            clear_pipelines: HashMap::new(),
        }
    }

    fn pipeline(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> wgpu::RenderPipeline {
        if let Some(p) = self.pipelines.get(&format) {
            return p.clone();
        }
        let p = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("webgl blit"),
            layout: Some(&self.pipeline_layout),
            vertex: wgpu::VertexState {
                module: &self.module,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &self.module,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        self.pipelines.insert(format, p.clone());
        p
    }

    /// Draws `src` over all of `dst` (whose format is `format`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        src: &wgpu::TextureView,
        dst: &wgpu::TextureView,
        format: wgpu::TextureFormat,
        flip: bool,
        mode: BlitMode,
        linear: bool,
        viewport: Option<[f32; 4]>,
    ) {
        use wgpu::util::DeviceExt;
        let pipeline = self.pipeline(device, format);
        let params: [f32; 4] = [if flip { 1.0 } else { 0.0 }, mode as u32 as f32, 0.0, 0.0];
        let bytes: Vec<u8> = params.iter().flat_map(|f| f.to_le_bytes()).collect();
        let ubuf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("webgl blit"),
            contents: &bytes,
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("webgl blit"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(src),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(if linear {
                        &self.linear
                    } else {
                        &self.nearest
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: ubuf.as_entire_binding(),
                },
            ],
        });
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("webgl blit"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: dst,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: if viewport.is_some() {
                        wgpu::LoadOp::Load
                    } else {
                        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                    },
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bind, &[]);
        if let Some([x, y, w, h]) = viewport {
            pass.set_viewport(x, y, w, h, 0.0, 1.0);
        }
        pass.draw(0..3, 0..1);
    }

    /// The clear pipeline for `key` and a bind group with the values.
    pub(crate) fn clear(
        &mut self,
        device: &wgpu::Device,
        key: &ClearKey,
        color: [f32; 4],
        depth: f32,
    ) -> (wgpu::RenderPipeline, wgpu::BindGroup) {
        use wgpu::util::DeviceExt;
        let pipeline = match self.clear_pipelines.get(key) {
            Some(p) => p.clone(),
            None => {
                let targets: Vec<Option<wgpu::ColorTargetState>> = key
                    .colors
                    .iter()
                    .map(|c| {
                        c.map(|(format, mask)| wgpu::ColorTargetState {
                            format,
                            blend: None,
                            write_mask: wgpu::ColorWrites::from_bits_truncate(mask as u32),
                        })
                    })
                    .collect();
                let has_color = targets.iter().any(Option::is_some);
                let depth_stencil = key.depth.map(|(format, write_depth, stencil)| {
                    let face = wgpu::StencilFaceState {
                        compare: wgpu::CompareFunction::Always,
                        fail_op: wgpu::StencilOperation::Keep,
                        depth_fail_op: wgpu::StencilOperation::Keep,
                        pass_op: if stencil.is_some() {
                            wgpu::StencilOperation::Replace
                        } else {
                            wgpu::StencilOperation::Keep
                        },
                    };
                    wgpu::DepthStencilState {
                        format,
                        depth_write_enabled: Some(write_depth),
                        depth_compare: Some(wgpu::CompareFunction::Always),
                        stencil: wgpu::StencilState {
                            front: face,
                            back: face,
                            read_mask: 0xff,
                            write_mask: stencil.unwrap_or(0) as u32,
                        },
                        bias: wgpu::DepthBiasState::default(),
                    }
                });
                let p = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("webgl clear"),
                    layout: Some(&self.clear_pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &self.clear_module,
                        entry_point: Some("vs"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil,
                    multisample: wgpu::MultisampleState {
                        count: key.samples,
                        ..Default::default()
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &self.clear_module,
                        entry_point: Some(if has_color { "fs" } else { "fs_none" }),
                        compilation_options: Default::default(),
                        targets: if has_color { &targets } else { &[] },
                    }),
                    multiview_mask: None,
                    cache: None,
                });
                self.clear_pipelines.insert(key.clone(), p.clone());
                p
            }
        };
        let vals: [f32; 8] = [color[0], color[1], color[2], color[3], depth, 0.0, 0.0, 0.0];
        let bytes: Vec<u8> = vals.iter().flat_map(|f| f.to_le_bytes()).collect();
        let ubuf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("webgl clear"),
            contents: &bytes,
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("webgl clear"),
            layout: &self.clear_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: ubuf.as_entire_binding(),
            }],
        });
        (pipeline, bind)
    }
}
