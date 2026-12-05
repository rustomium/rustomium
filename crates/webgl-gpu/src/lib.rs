//! The GL service (design: `docs/design-webgl.md`, D-27).
//!
//! Executes [`rustomium_webgl::protocol`] command batches of one renderer
//! link with wgpu's safe API. Every handle, size and range is checked
//! against the context's own tables before it reaches wgpu, all wgpu work
//! of a message runs inside error scopes, and anything rejected or failing
//! loses that context only. The privileged side never parses GLSL: it
//! compiles WGSL through naga (wgpu's `create_shader_module` with its
//! runtime checks: bounds checks and loop bounding).
//!
//! Drawing buffers are stored bottom-up (GL row order; the translated
//! vertex shaders flip Y), so readbacks copy rows directly and `Present`
//! flips once into the surface texture the compositor shows.

#![forbid(unsafe_code)]
#![allow(clippy::type_complexity)]

mod blit;
mod context;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rustomium_webgl::protocol::*;

pub use context::MAX_SAMPLES;

/// The device the service draws with (shared with the compositor).
#[derive(Clone, Debug)]
pub struct Gpu {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    /// Set when the device is lost or replaced; every context is then lost.
    pub lost: Arc<AtomicBool>,
}

impl Gpu {
    /// A device of its own for browsers without a window (headless and
    /// screenshot modes): a hardware adapter if there is one, else the
    /// software fallback adapter (WARP on Windows, lavapipe elsewhere), as
    /// Chrome falls back to SwiftShader. Returns the adapter's description.
    pub fn headless() -> Result<(Gpu, String), String> {
        let backends = wgpu::Backends::from_env().unwrap_or_default();
        let open = |shader_compiler: wgpu::Dx12Compiler| {
            let mut backend_options = wgpu::BackendOptions::from_env_or_default();
            backend_options.dx12.shader_compiler = shader_compiler;
            let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
                backends,
                flags: wgpu::InstanceFlags::from_build_config().with_env(),
                backend_options,
                ..wgpu::InstanceDescriptor::new_without_display_handle()
            });
            let request = |software: bool| {
                pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::from_env().unwrap_or_default(),
                    force_fallback_adapter: software,
                    compatible_surface: None,
                    apply_limit_buckets: false,
                }))
            };
            request(false).or_else(|_| request(true))
        };
        // wgpu leaves D3D12 out when the bundled DXC does not load.
        let compiler = rustomium_gfx::dx12_shader_compiler(backends);
        let adapter = match open(compiler.clone()) {
            Err(_) if rustomium_gfx::dx12_fxc_fallback(&compiler) => open(wgpu::Dx12Compiler::Fxc),
            r => r,
        }
        .map_err(|e| e.to_string())?;
        let info = adapter.get_info();
        let info = format!("{} ({:?}, {:?})", info.name, info.backend, info.device_type);
        // The features and limits of the window's device (gfx `window.rs`).
        let wanted = wgpu::Features::CLEAR_TEXTURE
            | wgpu::Features::PIPELINE_CACHE
            | wgpu::Features::FLOAT32_FILTERABLE
            | wgpu::Features::FLOAT32_BLENDABLE;
        let limits = {
            let a = adapter.limits();
            let mut l = wgpu::Limits::default();
            l.max_vertex_buffers = a.max_vertex_buffers.clamp(l.max_vertex_buffers, 16);
            l.max_texture_dimension_2d = a
                .max_texture_dimension_2d
                .clamp(l.max_texture_dimension_2d, 16384);
            l
        };
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("rustomium headless WebGL"),
            required_features: adapter.features() & wanted,
            required_limits: limits,
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        }))
        .map_err(|e| format!("{info}: {e}"))?;
        let lost = Arc::new(AtomicBool::new(false));
        {
            let lost = lost.clone();
            device.set_device_lost_callback(move |_, _| lost.store(true, Ordering::Release));
        }
        {
            // The default handler panics: log, and give up on the device
            // after out-of-memory or internal errors.
            let lost = lost.clone();
            let logged = AtomicU64::new(0);
            device.on_uncaptured_error(Arc::new(move |error: wgpu::Error| {
                if logged.fetch_add(1, Ordering::Relaxed) < 5 {
                    eprintln!("rustomium: GPU error: {error}");
                }
                if !matches!(error, wgpu::Error::Validation { .. }) {
                    lost.store(true, Ordering::Release);
                }
            }));
        }
        Ok((
            Gpu {
                device,
                queue,
                lost,
            },
            info,
        ))
    }
}

/// A presented WebGL image.
#[derive(Clone, Debug)]
pub struct Surface {
    /// `Rgba8Unorm`, premultiplied alpha, top-down rows.
    pub texture: wgpu::Texture,
    /// Bumped on every present.
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    /// The renderer (link) that owns it.
    pub owner: u64,
}

impl Surface {
    /// Reads the presented image back from `gpu` (the device it lives on):
    /// premultiplied RGBA8, top row first, `width` × `height`. For
    /// compositors without a GPU (CPU screenshots).
    pub fn read(&self, gpu: &Gpu) -> Result<Vec<u8>, String> {
        if gpu.lost.load(Ordering::Acquire) {
            return Err("the GPU device was lost".into());
        }
        context::read_texture(gpu, &self.texture, 0, 0, 0, 0, self.width, self.height, 4)
    }
}

/// Presented surfaces by key, shared with the compositor.
#[derive(Clone, Debug, Default)]
pub struct SurfaceStore(Arc<Mutex<HashMap<u64, Surface>>>);

static NEXT_SURFACE: AtomicU64 = AtomicU64::new(1);

impl SurfaceStore {
    /// The surface `key` if it belongs to `owner`.
    pub fn get(&self, key: u64) -> Option<Surface> {
        self.0.lock().ok()?.get(&key).cloned()
    }
    /// Whether `key` is a surface of `owner` (display-list validation).
    pub fn owned_by(&self, key: u64, owner: u64) -> bool {
        self.0
            .lock()
            .ok()
            .and_then(|m| m.get(&key).map(|s| s.owner == owner))
            .unwrap_or(false)
    }
    fn put(&self, key: u64, s: Surface) {
        if let Ok(mut m) = self.0.lock() {
            m.insert(key, s);
        }
    }
    fn remove(&self, key: u64) {
        if let Ok(mut m) = self.0.lock() {
            m.remove(&key);
        }
    }
    /// Drops every surface of `owner` (its renderer exited).
    pub fn remove_owner(&self, owner: u64) {
        if let Ok(mut m) = self.0.lock() {
            m.retain(|_, s| s.owner != owner);
        }
    }
    /// Number of live surfaces.
    pub fn len(&self) -> usize {
        self.0.lock().map(|m| m.len()).unwrap_or(0)
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The service for one renderer link.
pub struct Service {
    gpu: Gpu,
    surfaces: SurfaceStore,
    owner: u64,
    contexts: HashMap<ContextId, context::Context>,
    blit: blit::Blit,
    limits: Limits,
}

impl std::fmt::Debug for Service {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Service")
            .field("owner", &self.owner)
            .field("contexts", &self.contexts.len())
            .finish()
    }
}

/// Rounds a device limit down to a common value (fingerprinting: pages see
/// bucketed limits, not the adapter's).
fn bucket(v: u32, buckets: &[u32]) -> u32 {
    buckets
        .iter()
        .copied()
        .filter(|b| *b <= v)
        .max()
        .unwrap_or(buckets[0])
}

impl Service {
    pub fn new(gpu: Gpu, surfaces: SurfaceStore, owner: u64) -> Service {
        let l = gpu.device.limits();
        let f = gpu.device.features();
        let tex = bucket(l.max_texture_dimension_2d, &[2048, 4096, 8192, 16384]);
        let limits = Limits {
            max_texture_size: tex,
            max_cube_map_texture_size: tex,
            max_3d_texture_size: bucket(l.max_texture_dimension_3d, &[256, 1024, 2048]),
            max_array_texture_layers: bucket(l.max_texture_array_layers, &[256, 2048]),
            max_renderbuffer_size: tex,
            max_viewport_dims: [tex, tex],
            max_vertex_attribs: 16.min(l.max_vertex_attributes),
            max_samples: MAX_SAMPLES,
            float_filterable: f.contains(wgpu::Features::FLOAT32_FILTERABLE),
            float_blendable: f.contains(wgpu::Features::FLOAT32_BLENDABLE),
            anisotropy: true,
            bc_compression: f.contains(wgpu::Features::TEXTURE_COMPRESSION_BC),
        };
        let blit = blit::Blit::new(&gpu.device);
        Service {
            gpu,
            surfaces,
            owner,
            contexts: HashMap::new(),
            blit,
            limits,
        }
    }

    /// The limits contexts of this service report.
    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Handles one message and returns the replies.
    pub fn handle(&mut self, msg: ToGl) -> Vec<FromGl> {
        let mut out = Vec::new();
        if self.gpu.lost.load(Ordering::Acquire) {
            let lost: Vec<ContextId> = self.contexts.keys().copied().collect();
            for c in lost {
                self.lose(c, "GPU device lost", &mut out);
            }
            match msg {
                ToGl::Create { context, .. } => out.push(FromGl::CreateFailed {
                    context,
                    reason: "GPU device lost".into(),
                }),
                ToGl::Readback { id, .. } => out.push(FromGl::Pixels {
                    id,
                    format: TexFormat::Rgba8,
                    width: 0,
                    height: 0,
                    data: Vec::new(),
                }),
                _ => {}
            }
            return out;
        }
        let device = self.gpu.device.clone();
        let scopes = [
            device.push_error_scope(wgpu::ErrorFilter::Validation),
            device.push_error_scope(wgpu::ErrorFilter::OutOfMemory),
            device.push_error_scope(wgpu::ErrorFilter::Internal),
        ];
        let target = match &msg {
            ToGl::Create { context, .. }
            | ToGl::Batch { context, .. }
            | ToGl::Readback { context, .. }
            | ToGl::Destroy { context } => *context,
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.handle_inner(msg, &mut out)
        }));
        let mut error = match result {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e),
            Err(_) => Some("internal error".to_string()),
        };
        for s in scopes.into_iter().rev() {
            if let Some(e) = pollster::block_on(s.pop())
                && error.is_none()
            {
                error = Some(format!("GPU error: {e}"));
            }
        }
        if let Some(e) = error {
            if std::env::var_os("RUSTOMIUM_WEBGL_DEBUG").is_some() {
                eprintln!("rustomium: WebGL context {target} lost: {e}");
            }
            // A failed readback still gets an (empty) answer.
            let pending_readback = out
                .iter()
                .any(|m| matches!(m, FromGl::Pixels { .. } | FromGl::BufferData { .. }));
            let _ = pending_readback;
            if self.contexts.contains_key(&target) {
                self.lose(target, &e, &mut out);
            } else if !out
                .iter()
                .any(|m| matches!(m, FromGl::CreateFailed { .. } | FromGl::Created { .. }))
            {
                out.push(FromGl::Lost {
                    context: target,
                    reason: e,
                });
            }
        }
        out
    }

    fn lose(&mut self, context: ContextId, reason: &str, out: &mut Vec<FromGl>) {
        if std::env::var_os("RUSTOMIUM_WEBGL_DEBUG").is_some() {
            eprintln!("rustomium: GL service: context {context} lost: {reason}");
        }
        if let Some(c) = self.contexts.remove(&context) {
            self.surfaces.remove(c.surface_key);
            out.push(FromGl::Lost {
                context,
                reason: reason.to_string(),
            });
        }
    }

    fn handle_inner(&mut self, msg: ToGl, out: &mut Vec<FromGl>) -> Result<(), String> {
        match msg {
            ToGl::Create {
                context,
                attrs,
                size,
                webgl2,
            } => {
                if self.contexts.contains_key(&context) {
                    return Err("context exists".into());
                }
                if self.contexts.len() >= MAX_CONTEXTS {
                    // Chrome loses the oldest context; the renderer does
                    // that, so a 17th context here is a protocol error.
                    out.push(FromGl::CreateFailed {
                        context,
                        reason: "too many WebGL contexts".into(),
                    });
                    return Ok(());
                }
                // Bit 63 marks surface keys in `Video` display items.
                let key = (1 << 63)
                    | ((self.owner & 0x3f_ffff) << 40)
                    | (NEXT_SURFACE.fetch_add(1, Ordering::Relaxed) & 0xff_ffff_ffff);
                let c = context::Context::new(
                    &self.gpu,
                    attrs,
                    size,
                    webgl2,
                    key,
                    self.limits.max_texture_size,
                )?;
                self.surfaces.put(key, c.surface(self.owner));
                self.contexts.insert(context, c);
                out.push(FromGl::Created {
                    context,
                    surface: key,
                    limits: self.limits.clone(),
                });
                Ok(())
            }
            ToGl::Batch { context, commands } => {
                let Some(c) = self.contexts.get_mut(&context) else {
                    // Commands for a lost context are dropped.
                    return Ok(());
                };
                for cmd in commands {
                    c.command(&self.gpu, &mut self.blit, cmd)?;
                    if c.presented {
                        c.presented = false;
                        self.surfaces.put(c.surface_key, c.surface(self.owner));
                    }
                }
                c.flush(&self.gpu);
                Ok(())
            }
            ToGl::Readback { context, id, read } => {
                let Some(c) = self.contexts.get_mut(&context) else {
                    out.push(FromGl::Pixels {
                        id,
                        format: TexFormat::Rgba8,
                        width: 0,
                        height: 0,
                        data: Vec::new(),
                    });
                    return Ok(());
                };
                match c.readback(&self.gpu, &mut self.blit, id, read) {
                    Ok(m) => {
                        out.push(m);
                        Ok(())
                    }
                    Err(e) => {
                        out.push(FromGl::Pixels {
                            id,
                            format: TexFormat::Rgba8,
                            width: 0,
                            height: 0,
                            data: Vec::new(),
                        });
                        Err(e)
                    }
                }
            }
            ToGl::Destroy { context } => {
                if let Some(c) = self.contexts.remove(&context) {
                    self.surfaces.remove(c.surface_key);
                }
                Ok(())
            }
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.surfaces.remove_owner(self.owner);
    }
}

/// Runs a service on the current thread until the link closes.
/// `on_present` is called after every batch that presented (the browser
/// requests a redraw).
pub fn run(
    gpu: Gpu,
    surfaces: SurfaceStore,
    owner: u64,
    rx: rustomium_ipc::Receiver<ToGl>,
    tx: rustomium_ipc::Sender<FromGl>,
    on_present: impl Fn(),
) {
    run_with(gpu, surfaces, owner, rx, tx, |_| {}, on_present);
}

/// [`run`], calling `on_surface` with each new surface key before the
/// renderer learns it.
pub fn run_with(
    gpu: Gpu,
    surfaces: SurfaceStore,
    owner: u64,
    rx: rustomium_ipc::Receiver<ToGl>,
    tx: rustomium_ipc::Sender<FromGl>,
    on_surface: impl Fn(u64),
    on_present: impl Fn(),
) {
    let mut service = Service::new(gpu, surfaces.clone(), owner);
    while let Ok(msg) = rx.recv() {
        let generation_before: u64 = service.contexts.values().map(|c| c.generation).sum();
        let replies = service.handle(msg);
        let generation_after: u64 = service.contexts.values().map(|c| c.generation).sum();
        for r in replies {
            if let FromGl::Created { surface, .. } = &r {
                on_surface(*surface);
            }
            if tx.send(r).is_err() {
                return;
            }
        }
        if generation_after != generation_before {
            on_present();
        }
    }
}
