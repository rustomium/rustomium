//! Window presentation with automatic fallback.
//!
//! [`WindowRenderer::create_surface`] uses, by default ([`RenderPath::Auto`]):
//!
//! 1. **GPU**: Vello on a hardware `wgpu` adapter (D3D12 or Vulkan on
//!    Windows, Vulkan on Linux, Metal on macOS), one device shared by all
//!    windows;
//! 2. otherwise the **CPU**: the display list is rasterized by
//!    [`CpuRenderer`] and copied to the window with `softbuffer` (GDI on
//!    Windows, X11/Wayland shared memory on Linux, CoreGraphics on macOS).
//!
//! A software adapter (`force_fallback_adapter`: WARP on Windows,
//! llvmpipe/lavapipe on Linux) is only used when asked for
//! ([`RenderPath::Software`], `RUSTOMIUM_GPU=warp`): it is no faster than
//! the CPU renderer, and WARP's shader JIT crashes the process
//! (an access violation in `d3d10warp.dll`) on some of Vello's compute
//! shaders. An adapter that reports itself as a CPU device is never taken
//! for a hardware one.
//!
//! A GPU device lost while running (driver reset or update, TDR, or
//! repeated errors) is recreated once, then the windows fall back to the
//! CPU. [`WindowRenderer::with_crash_guard`] also handles crashes that
//! cannot be caught (a driver faulting inside the process): a status file
//! marks GPU rendering as "pending" until it has worked for a while, and a
//! start that finds it still pending uses the CPU (until the next version).
//!
//! On D3D12 the FXC shader compiler (`d3dcompiler_47.dll`, part of
//! Windows) is used unless `WGPU_DX12_COMPILER=dxc` is set: DXC
//! (`dxcompiler.dll`) is not installed on Windows by default. The Vulkan
//! loader (`vulkan-1.dll`) is optional: without it the Vulkan backend is
//! simply unavailable.

use std::fmt;
use std::num::NonZeroU32;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use vello::{AaConfig, RenderParams, Renderer, Scene};

use crate::GfxError;
use crate::cpu::CpuRenderer;
use crate::display_list::DisplayList;
use crate::encode::to_color;
use crate::geom::Color;
use crate::gpu::{new_vello_renderer, write_rgba};
use crate::gpu_video::{Gpu, GpuVideos, SceneCache, finish_render, prepare_scene};
use crate::video::{NoVideo, VideoFrames};

/// GPU frames after which a start counts as successful for the crash guard.
const GUARD_FRAMES: u64 = 300;

/// A window that can be rendered to: anything with raw window and display
/// handles that can be shared across threads (e.g. `Arc<winit::window::Window>`).
pub trait WindowHandle: HasWindowHandle + HasDisplayHandle + Send + Sync + 'static {}

impl<T: HasWindowHandle + HasDisplayHandle + Send + Sync + 'static> WindowHandle for T {}

type SharedWindow = Arc<dyn WindowHandle>;

/// Which presentation paths [`WindowRenderer`] may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RenderPath {
    /// A hardware GPU, else the CPU (default; subject to the crash guard).
    #[default]
    Auto,
    /// A hardware GPU, else the CPU, ignoring the crash guard.
    Hardware,
    /// The software adapter (WARP on Windows), else the CPU.
    Software,
    /// The CPU renderer only (`--disable-gpu`).
    Cpu,
}

impl RenderPath {
    /// Parses `auto`, `gpu`/`hardware`, `warp`/`software`, `cpu` (e.g. the
    /// value of `RUSTOMIUM_GPU`), case-insensitively.
    pub fn parse(s: &str) -> Option<RenderPath> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Some(RenderPath::Auto),
            "gpu" | "hardware" => Some(RenderPath::Hardware),
            "warp" | "software" => Some(RenderPath::Software),
            "cpu" | "off" | "none" | "disabled" => Some(RenderPath::Cpu),
            _ => None,
        }
    }

    /// Whether a GPU adapter of this kind (`software`: a fallback adapter)
    /// may be used.
    fn allows(self, software: bool) -> bool {
        match self {
            RenderPath::Auto | RenderPath::Hardware => !software,
            RenderPath::Software => software,
            RenderPath::Cpu => false,
        }
    }
}

/// Creates window surfaces and renders display lists to them, choosing the
/// presentation path automatically (see the module documentation).
pub struct WindowRenderer {
    path: RenderPath,
    cpu: CpuRenderer,
    /// The GPU device shared by all GPU surfaces.
    gpu: Option<GpuDevice>,
    /// Incremented for every device created (surfaces remember theirs).
    generation: u64,
    /// GPU devices lost (or abandoned after errors) so far.
    gpu_losses: u32,
    /// Frames presented with the GPU.
    gpu_frames: u64,
    /// Test hook: destroy the GPU device after this many GPU frames
    /// (`RUSTOMIUM_TEST_GPU_LOSS=<frames>`), to exercise the recovery path.
    lose_after: Option<u64>,
    guard: Option<CrashGuard>,
    /// The crash guard chose the CPU for this start.
    guard_fallback: bool,
}

impl fmt::Debug for WindowRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowRenderer")
            .field("path", &self.path)
            .field("gpu", &self.gpu.as_ref().map(|g| &g.info))
            .field("gpu_losses", &self.gpu_losses)
            .finish_non_exhaustive()
    }
}

impl Default for WindowRenderer {
    fn default() -> Self {
        Self::new(RenderPath::Auto)
    }
}

impl Drop for WindowRenderer {
    fn drop(&mut self) {
        // Closing normally after using the GPU: it works.
        if let Some(guard) = &mut self.guard {
            guard.confirm();
        }
    }
}

/// A window's presentation target, created by [`WindowRenderer::create_surface`].
pub struct WindowSurface {
    window: SharedWindow,
    width: u32,
    height: u32,
    kind: SurfaceKind,
    /// Description of the device (for GPU surfaces).
    info: String,
    /// Why faster paths were not used (for logs).
    fallbacks: Vec<String>,
}

enum SurfaceKind {
    Gpu(Box<GpuSurface>),
    Cpu(CpuSurface),
    /// Transient state while switching paths.
    None,
}

impl fmt::Debug for WindowSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowSurface")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("path", &self.description())
            .finish_non_exhaustive()
    }
}

impl WindowSurface {
    /// Current size in device pixels.
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Whether the window is rendered on the CPU.
    pub fn is_cpu(&self) -> bool {
        matches!(self.kind, SurfaceKind::Cpu(_))
    }

    /// The active presentation path, e.g. `GPU: NVIDIA GeForce RTX 4070
    /// (Dx12, DiscreteGpu)`, `software adapter: Microsoft Basic Render
    /// Driver (Dx12, Cpu)` or `CPU (Vello CPU + softbuffer)`.
    pub fn description(&self) -> String {
        match &self.kind {
            SurfaceKind::Gpu(_) => self.info.clone(),
            SurfaceKind::Cpu(_) => "CPU (Vello CPU + softbuffer)".to_owned(),
            SurfaceKind::None => "none".to_owned(),
        }
    }

    /// Why the faster paths were not used (empty when the first choice
    /// worked).
    pub fn fallback_reasons(&self) -> &[String] {
        &self.fallbacks
    }

    /// GPU rendering measurements (zero on the CPU path): scenes encoded
    /// so far, and the time the last render spent preparing the scene
    /// (encoding, video uploads) and drawing it (Vello, present), in µs.
    #[doc(hidden)]
    pub fn render_stats(&self) -> (u64, u64, u64) {
        match &self.kind {
            SurfaceKind::Gpu(g) => (g.cache.encodes, g.timings.0, g.timings.1),
            _ => (0, 0, 0),
        }
    }
}

/// A `wgpu` device with Vello's pipelines.
struct GpuDevice {
    renderer: Renderer,
    device: wgpu::Device,
    queue: wgpu::Queue,
    adapter: wgpu::Adapter,
    instance: wgpu::Instance,
    software: bool,
    /// `GPU: <adapter> (<backend>, <type>)`.
    info: String,
    /// Set by the device-lost callback or a fatal uncaptured error.
    lost: Arc<AtomicBool>,
    generation: u64,
    /// Video frames shown through `renderer`'s image overrides.
    videos: GpuVideos,
}

struct GpuSurface {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    target: wgpu::Texture,
    target_view: wgpu::TextureView,
    blitter: wgpu::util::TextureBlitter,
    /// The encoded scene, reused while only video frames change.
    scene: Scene,
    cache: SceneCache,
    /// µs the last render spent preparing and drawing.
    timings: (u64, u64),
    /// Frames too complex for Vello were drawn on the CPU (reported once).
    cpu_frames: u64,
    /// The device generation this surface belongs to.
    generation: u64,
    /// Consecutive failed frames.
    failures: u32,
}

struct CpuSurface {
    surface: softbuffer::Surface<SharedWindow, SharedWindow>,
    _context: softbuffer::Context<SharedWindow>,
}

impl WindowRenderer {
    /// A renderer restricted to `path`.
    pub fn new(path: RenderPath) -> Self {
        Self {
            path,
            cpu: CpuRenderer::new(),
            gpu: None,
            generation: 0,
            gpu_losses: 0,
            gpu_frames: 0,
            lose_after: std::env::var("RUSTOMIUM_TEST_GPU_LOSS")
                .ok()
                .and_then(|v| v.trim().parse().ok()),
            guard: None,
            guard_fallback: false,
        }
    }

    /// Enables the crash guard with the status file `file` (created as
    /// needed) for app version `version`: with [`RenderPath::Auto`], if the
    /// last [`CRASH_GUARD_STARTS`] starts in a row began GPU rendering and
    /// never confirmed it (the process died, e.g. in a GPU driver), the CPU
    /// is used — until the version changes, [`CRASH_GUARD_RETRY_SECS`]
    /// pass (then one more unconfirmed start disables it again), the GPU
    /// is asked for explicitly ([`RenderPath::Hardware`]) or
    /// [`reset_crash_guard`] is called. One unconfirmed start alone (a
    /// process killed while starting) does not disable the GPU.
    pub fn with_crash_guard(mut self, file: PathBuf, version: &str) -> Self {
        let status = std::fs::read_to_string(&file).unwrap_or_default();
        let now = unix_secs();
        let mut guard = CrashGuard {
            file,
            version: version.to_owned(),
            pending: false,
            failures: 0,
        };
        let disable = match GuardState::parse(&status) {
            // The last start died before confirming: one more failure.
            GuardState::Pending {
                version: v,
                failures,
            } if v == version => {
                guard.failures = failures.saturating_add(1);
                guard.failures >= CRASH_GUARD_STARTS
            }
            GuardState::Disabled { version: v, since } if v == version => {
                if now.saturating_sub(since) < CRASH_GUARD_RETRY_SECS {
                    true
                } else {
                    // Retry after a while; a failure disables it again.
                    guard.failures = CRASH_GUARD_STARTS - 1;
                    false
                }
            }
            // `ok`, no file, or another version: GPU allowed.
            _ => false,
        };
        if self.path == RenderPath::Auto && disable {
            eprintln!(
                "rustomium: GPU rendering did not complete the last {CRASH_GUARD_STARTS} times ({}); using the CPU (Settings → Graphics, or RUSTOMIUM_GPU=gpu, tries the GPU again)",
                guard.file.display()
            );
            guard.write(&format!("disabled {} {now}", guard.version));
            self.path = RenderPath::Cpu;
            self.guard_fallback = true;
        }
        self.guard = Some(guard);
        self
    }

    /// Whether the crash guard chose the CPU for this start (GPU rendering
    /// failed in earlier starts); the settings page offers a retry then.
    pub fn crash_guard_fallback(&self) -> bool {
        self.guard_fallback
    }

    /// The configured path preference (after the crash guard).
    pub fn path(&self) -> RenderPath {
        self.path
    }

    /// Creates the presentation target for `window` (`width` × `height`
    /// device pixels), falling back as described in the module
    /// documentation. Fails only if even the CPU path cannot present to
    /// the window. Blocks while the GPU device and shaders are prepared.
    pub fn create_surface(
        &mut self,
        window: impl WindowHandle,
        width: u32,
        height: u32,
    ) -> Result<WindowSurface, GfxError> {
        let window: SharedWindow = Arc::new(window);
        let (width, height) = (width.max(1), height.max(1));
        let mut fallbacks = Vec::new();
        let kind = self.create_kind(&window, width, height, self.path, &mut fallbacks)?;
        Ok(WindowSurface {
            window,
            width,
            height,
            info: self.gpu_info(&kind),
            kind,
            fallbacks,
        })
    }

    fn gpu_info(&self, kind: &SurfaceKind) -> String {
        match (kind, &self.gpu) {
            (SurfaceKind::Gpu(_), Some(g)) => g.info.clone(),
            _ => String::new(),
        }
    }

    fn create_kind(
        &mut self,
        window: &SharedWindow,
        width: u32,
        height: u32,
        path: RenderPath,
        fallbacks: &mut Vec<String>,
    ) -> Result<SurfaceKind, GfxError> {
        // wgpu reports most failures as errors, but a driver can still make
        // it panic: such panics count as failures too.
        if let Some(dev) = &self.gpu
            && !dev.lost.load(Ordering::Acquire)
            && path.allows(dev.software)
        {
            let attempt = catch_unwind(AssertUnwindSafe(|| {
                let surface = dev.surface_for(window)?;
                GpuSurface::new(dev, surface, width, height)
            }));
            match attempt {
                Ok(Ok(s)) => return Ok(SurfaceKind::Gpu(Box::new(s))),
                Ok(Err(e)) => fallbacks.push(format!("{}: {e}", dev.info)),
                Err(p) => fallbacks.push(format!("{}: panicked: {}", dev.info, panic_text(&*p))),
            }
        }
        let attempts: &[bool] = match path {
            RenderPath::Auto | RenderPath::Hardware => &[false],
            RenderPath::Software => &[true],
            RenderPath::Cpu => &[],
        };
        for &software in attempts {
            self.generation += 1;
            let generation = self.generation;
            let what = if software { "software adapter" } else { "GPU" };
            // Mark the start as pending *before* touching the driver: a
            // driver that faults (or hangs until the user kills the
            // process) while the device, the surface or Vello's pipelines
            // are created must count against the GPU at the next start.
            if let Some(guard) = &mut self.guard {
                guard.begin();
            }
            let attempt = catch_unwind(AssertUnwindSafe(|| {
                let (dev, surface) = GpuDevice::new(window, software, generation)?;
                let s = GpuSurface::new(&dev, surface, width, height)?;
                Ok::<_, GfxError>((dev, s))
            }));
            match attempt {
                Ok(Ok((dev, s))) => {
                    // Surfaces of a previous device are moved over when they
                    // next render (their generation no longer matches).
                    self.gpu = Some(dev);
                    return Ok(SurfaceKind::Gpu(Box::new(s)));
                }
                Ok(Err(e)) => fallbacks.push(format!("{what}: {e}")),
                Err(p) => fallbacks.push(format!("{what}: panicked: {}", panic_text(&*p))),
            }
            // A failure reported as an error or a panic is not a crash: the
            // CPU path takes over and the next start may try the GPU again.
            if let Some(guard) = &mut self.guard {
                guard.confirm();
            }
        }
        CpuSurface::new(window.clone(), width, height)
            .map(SurfaceKind::Cpu)
            .map_err(|e| {
                fallbacks.push(format!("CPU: {e}"));
                GfxError::Gpu(format!(
                    "no way to present to the window ({})",
                    fallbacks.join("; ")
                ))
            })
    }

    /// The GPU device, its queue, its lost flag and generation (`None` on
    /// the CPU path), for components that draw with the compositor's
    /// device (the WebGL service).
    pub fn shared_device(&self) -> Option<(wgpu::Device, wgpu::Queue, Arc<AtomicBool>, u64)> {
        self.gpu.as_ref().map(|d| {
            (
                d.device.clone(),
                d.queue.clone(),
                d.lost.clone(),
                d.generation,
            )
        })
    }

    /// Human-readable description of the path used by `surface`.
    pub fn adapter_info(&self, surface: &WindowSurface) -> String {
        surface.description()
    }

    /// Resizes the surface (device pixels). Zero sizes are ignored.
    pub fn resize_surface(&mut self, surface: &mut WindowSurface, width: u32, height: u32) {
        if width == 0 || height == 0 || surface.size() == (width, height) {
            return;
        }
        surface.width = width;
        surface.height = height;
        match &mut surface.kind {
            SurfaceKind::Gpu(g) => {
                if let Some(dev) = self.gpu.as_ref().filter(|d| d.generation == g.generation) {
                    g.resize(dev, width, height);
                }
            }
            SurfaceKind::Cpu(c) => c.resize(width, height),
            SurfaceKind::None => {}
        }
    }

    /// Renders `list` (logical coordinates multiplied by `scale`) to the
    /// window and presents it. A lost GPU device is recreated or replaced
    /// by the CPU path transparently. `Video` items draw nothing (see
    /// [`WindowRenderer::render_with_videos`]).
    pub fn render(
        &mut self,
        surface: &mut WindowSurface,
        list: &DisplayList,
        scale: f32,
        background: Color,
    ) -> Result<(), GfxError> {
        self.render_with_videos(surface, list, scale, background, &NoVideo)
    }

    /// [`WindowRenderer::render`], drawing the current frame of each
    /// [`crate::DisplayItem::Video`] from `videos`. On the GPU the
    /// encoded scene is reused when only video frames changed since the
    /// surface's last render.
    pub fn render_with_videos(
        &mut self,
        surface: &mut WindowSurface,
        list: &DisplayList,
        scale: f32,
        background: Color,
        videos: &dyn VideoFrames,
    ) -> Result<(), GfxError> {
        let size = surface.size();
        // Why the surface must change path; `true` if its device failed.
        let (reason, device_failed) = match &mut surface.kind {
            SurfaceKind::Cpu(c) => {
                return c.render(&mut self.cpu, list, scale, background, size, videos);
            }
            SurfaceKind::None => ("no surface".to_owned(), false),
            SurfaceKind::Gpu(g) => match self.gpu.as_mut() {
                Some(dev) if dev.generation == g.generation => {
                    if self.lose_after.is_some_and(|n| self.gpu_frames >= n) {
                        self.lose_after = None;
                        eprintln!("rustomium: RUSTOMIUM_TEST_GPU_LOSS: destroying the GPU device");
                        dev.device.destroy();
                    }
                    if dev.lost.load(Ordering::Acquire) {
                        ("the GPU device was lost".to_owned(), true)
                    } else {
                        match g.render(dev, &mut self.cpu, list, scale, background, size, videos) {
                            Ok(()) => {
                                g.failures = 0;
                                self.gpu_frames += 1;
                                if self.gpu_frames == GUARD_FRAMES
                                    && let Some(guard) = &mut self.guard
                                {
                                    guard.confirm();
                                }
                                return Ok(());
                            }
                            Err(e) => {
                                g.failures += 1;
                                if g.failures < 3 && !dev.lost.load(Ordering::Acquire) {
                                    // Possibly transient (e.g. a swap chain being resized).
                                    return Err(e);
                                }
                                (e.to_string(), true)
                            }
                        }
                    }
                }
                // Another window replaced the device: move to the new one.
                _ => ("the GPU device was replaced".to_owned(), false),
            },
        };
        let mut path = self.path;
        if device_failed {
            // Recreate the device once, then use the CPU.
            self.gpu = None;
            self.gpu_losses += 1;
            if self.gpu_losses > 1 {
                path = RenderPath::Cpu;
            }
            // Not a crash: do not hold it against the GPU at the next start.
            if let Some(guard) = &mut self.guard {
                guard.confirm();
            }
            eprintln!(
                "rustomium: GPU rendering failed ({reason}); {}",
                if path == RenderPath::Cpu {
                    "switching to CPU rendering"
                } else {
                    "recreating the GPU device"
                }
            );
        }
        // Release the old swap chain before anything else presents to the window.
        surface.kind = SurfaceKind::None;
        let mut fallbacks = Vec::new();
        surface.kind = self.create_kind(&surface.window, size.0, size.1, path, &mut fallbacks)?;
        surface.info = self.gpu_info(&surface.kind);
        if device_failed {
            for f in &fallbacks {
                eprintln!("rustomium: not using {f}");
            }
            eprintln!("rustomium: now rendering with {}", surface.description());
        }
        surface.fallbacks.extend(fallbacks);
        match &mut surface.kind {
            SurfaceKind::Gpu(g) => match self.gpu.as_mut() {
                Some(dev) => g.render(dev, &mut self.cpu, list, scale, background, size, videos),
                None => Ok(()),
            },
            SurfaceKind::Cpu(c) => c.render(&mut self.cpu, list, scale, background, size, videos),
            SurfaceKind::None => Ok(()),
        }
    }
}

impl GpuDevice {
    /// Creates an instance, a surface for `window`, an adapter that can
    /// present to it, a device and Vello's pipelines.
    fn new(
        window: &SharedWindow,
        software: bool,
        generation: u64,
    ) -> Result<(GpuDevice, wgpu::Surface<'static>), GfxError> {
        let gpu = |e: &dyn fmt::Display| GfxError::Gpu(e.to_string());
        // WARP is a D3D12 adapter; elsewhere the fallback adapter of the
        // default backends (e.g. lavapipe on Vulkan).
        let mut backends = wgpu::Backends::from_env().unwrap_or_default();
        if software && cfg!(windows) {
            backends = wgpu::Backends::DX12;
        }
        let mut backend_options = wgpu::BackendOptions::from_env_or_default();
        backend_options.dx12.shader_compiler = dx12_compiler();
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            display: None,
            backends,
            flags: wgpu::InstanceFlags::from_build_config().with_env(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            backend_options,
        });
        let surface = instance
            .create_surface(window.clone())
            .map_err(|e| gpu(&e))?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::from_env().unwrap_or_default(),
            force_fallback_adapter: software,
            compatible_surface: Some(&surface),
            apply_limit_buckets: false,
        }))
        .map_err(|e| gpu(&e))?;
        let info = adapter.get_info();
        if !software && info.device_type == wgpu::DeviceType::Cpu {
            return Err(GfxError::Gpu(format!(
                "no hardware adapter (only the software rasterizer {})",
                info.name
            )));
        }
        let info = format!(
            "{}: {} ({:?}, {:?})",
            if software { "software adapter" } else { "GPU" },
            info.name,
            info.backend,
            info.device_type
        );
        // FLOAT32_*, BC compression, more vertex buffers: WebGL (D-27)
        // draws with this device too.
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
            label: Some("rustomium window"),
            required_features: adapter.features() & wanted,
            required_limits: limits,
            // Smaller memory blocks: the window draws one scene at a time,
            // and the default (`Performance`) reserves hundreds of MB.
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        }))
        .map_err(|e| GfxError::Gpu(format!("{info}: {e}")))?;
        let lost = Arc::new(AtomicBool::new(false));
        {
            let lost = lost.clone();
            device.set_device_lost_callback(move |reason, message| {
                eprintln!("rustomium: GPU device lost ({reason:?}): {message}");
                lost.store(true, Ordering::Release);
            });
        }
        {
            // The default handler panics; log instead, and give up on the
            // device after out-of-memory or internal errors.
            let lost = lost.clone();
            let logged = AtomicU32::new(0);
            device.on_uncaptured_error(Arc::new(move |error: wgpu::Error| {
                if logged.fetch_add(1, Ordering::Relaxed) < 5 {
                    eprintln!("rustomium: GPU error: {error}");
                }
                if !matches!(error, wgpu::Error::Validation { .. }) {
                    lost.store(true, Ordering::Release);
                }
            }));
        }
        let renderer =
            new_vello_renderer(&device).map_err(|e| GfxError::Gpu(format!("{info}: {e}")))?;
        if lost.load(Ordering::Acquire) {
            return Err(GfxError::Gpu(format!("{info}: device failed during setup")));
        }
        Ok((
            GpuDevice {
                renderer,
                device,
                queue,
                adapter,
                instance,
                software,
                info,
                lost,
                generation,
                videos: GpuVideos::default(),
            },
            surface,
        ))
    }

    /// A surface for another window on this device.
    fn surface_for(&self, window: &SharedWindow) -> Result<wgpu::Surface<'static>, GfxError> {
        let surface = self
            .instance
            .create_surface(window.clone())
            .map_err(|e| GfxError::Gpu(e.to_string()))?;
        if !self.adapter.is_surface_supported(&surface) {
            return Err(GfxError::Gpu(
                "the window is not supported by the adapter".into(),
            ));
        }
        Ok(surface)
    }
}

impl GpuSurface {
    fn new(
        dev: &GpuDevice,
        surface: wgpu::Surface<'static>,
        width: u32,
        height: u32,
    ) -> Result<GpuSurface, GfxError> {
        let capabilities = surface.get_capabilities(&dev.adapter);
        let format = capabilities
            .formats
            .iter()
            .copied()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm
                )
            })
            .ok_or_else(|| GfxError::Gpu(format!("{}: no RGBA8/BGRA8 surface format", dev.info)))?;
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width,
            height,
            present_mode: wgpu::PresentMode::AutoVsync,
            color_space: wgpu::SurfaceColorSpace::Auto,
            desired_maximum_frame_latency: 2,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
        };
        surface.configure(&dev.device, &config);
        let target = create_target(&dev.device, width, height);
        Ok(GpuSurface {
            target: target.clone(),
            target_view: target.create_view(&wgpu::TextureViewDescriptor::default()),
            cpu_frames: 0,
            blitter: wgpu::util::TextureBlitter::new(&dev.device, format),
            scene: Scene::new(),
            cache: SceneCache::default(),
            timings: (0, 0),
            surface,
            config,
            generation: dev.generation,
            failures: 0,
        })
    }

    fn resize(&mut self, dev: &GpuDevice, width: u32, height: u32) {
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&dev.device, &self.config);
        self.target = create_target(&dev.device, width, height);
        self.target_view = self
            .target
            .create_view(&wgpu::TextureViewDescriptor::default());
    }

    #[allow(clippy::too_many_arguments)]
    fn render(
        &mut self,
        dev: &mut GpuDevice,
        cpu: &mut CpuRenderer,
        list: &DisplayList,
        scale: f32,
        background: Color,
        (width, height): (u32, u32),
        videos: &dyn VideoFrames,
    ) -> Result<(), GfxError> {
        let start = std::time::Instant::now();
        let prepare_span =
            rustomium_base::trace::span(rustomium_base::trace::Category::Gpu, "Encode scene");
        let stats = prepare_scene(
            &mut self.scene,
            &mut self.cache,
            &mut dev.videos,
            list,
            scale,
            (width, height),
            videos,
            &mut Gpu {
                device: &dev.device,
                queue: &dev.queue,
                renderer: &mut dev.renderer,
            },
        );
        drop(prepare_span);
        let prepared = std::time::Instant::now();
        let result = self.draw(
            dev,
            cpu,
            list,
            scale,
            background,
            (width, height),
            videos,
            stats,
        );
        finish_render(&mut dev.videos, &mut dev.renderer);
        self.timings = (
            (prepared - start).as_micros() as u64,
            prepared.elapsed().as_micros() as u64,
        );
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        dev: &mut GpuDevice,
        cpu: &mut CpuRenderer,
        list: &DisplayList,
        scale: f32,
        background: Color,
        (width, height): (u32, u32),
        videos: &dyn VideoFrames,
        stats: crate::SceneStats,
    ) -> Result<(), GfxError> {
        let acquire = rustomium_base::trace::span(
            rustomium_base::trace::Category::Gpu,
            "Acquire surface texture",
        );
        let surface_texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t)
            | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                if std::env::var_os("RUSTOMIUM_TRACE_REDRAW").is_some() {
                    eprintln!("rustomium: no surface texture (timeout or occluded): frame dropped");
                }
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&dev.device, &self.config);
                return Ok(());
            }
            other => return Err(GfxError::Gpu(format!("surface error: {other:?}"))),
        };
        drop(acquire);
        let mut raster =
            rustomium_base::trace::span(rustomium_base::trace::Category::Gpu, "Raster");
        raster.arg("gpu", stats.fits_gpu());
        if stats.fits_gpu() {
            dev.renderer
                .render_to_texture(
                    &dev.device,
                    &dev.queue,
                    &self.scene,
                    &self.target_view,
                    &RenderParams {
                        base_color: to_color(background),
                        width,
                        height,
                        antialiasing_method: AaConfig::Area,
                    },
                )
                .map_err(|e| GfxError::Gpu(e.to_string()))?;
        } else {
            // Vello's buffers have fixed sizes, and it draws nothing at all
            // for a scene that overflows them (the window would keep
            // showing the previous frame): draw this one on the CPU.
            if self.cpu_frames == 0 {
                eprintln!(
                    "rustomium: a frame is too complex for the GPU rasterizer \
                     ({stats:?}); drawing such frames on the CPU"
                );
            }
            self.cpu_frames += 1;
            let image = cpu.render_with_videos(list, width, height, scale, background, videos);
            write_rgba(&dev.queue, &self.target, &image);
        }
        drop(raster);
        let _present = rustomium_base::trace::span(rustomium_base::trace::Category::Gpu, "Present");
        let mut encoder = dev
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("rustomium present"),
            });
        let view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        self.blitter
            .copy(&dev.device, &mut encoder, &self.target_view, &view);
        dev.queue.submit([encoder.finish()]);
        dev.queue.present(surface_texture);
        Ok(())
    }
}

/// The D3D12 shader compiler: FXC (always present on Windows) unless the
/// environment asks for dynamic DXC. Static DXC is not compiled in (wgpu
/// would panic) and "auto" would search `PATH` for a `dxcompiler.dll`.
fn dx12_compiler() -> wgpu::Dx12Compiler {
    match wgpu::Dx12Compiler::from_env() {
        Some(c @ wgpu::Dx12Compiler::DynamicDxc { .. }) => c,
        _ => wgpu::Dx12Compiler::Fxc,
    }
}

/// Vello renders with a compute shader into a storage texture (or the CPU
/// path copies a frame into it), which is then blitted to the surface
/// texture.
fn create_target(device: &wgpu::Device, width: u32, height: u32) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("rustomium window target"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        usage: wgpu::TextureUsages::STORAGE_BINDING
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST,
        format: wgpu::TextureFormat::Rgba8Unorm,
        view_formats: &[],
    })
}

impl CpuSurface {
    fn new(window: SharedWindow, width: u32, height: u32) -> Result<CpuSurface, GfxError> {
        let err = |e: softbuffer::SoftBufferError| GfxError::Gpu(format!("softbuffer: {e}"));
        let context = softbuffer::Context::new(window.clone()).map_err(err)?;
        let mut surface = softbuffer::Surface::new(&context, window).map_err(err)?;
        surface
            .resize(nonzero(width), nonzero(height))
            .map_err(err)?;
        Ok(CpuSurface {
            surface,
            _context: context,
        })
    }

    fn resize(&mut self, width: u32, height: u32) {
        if let Err(e) = self.surface.resize(nonzero(width), nonzero(height)) {
            eprintln!("rustomium: cannot resize the CPU surface: {e}");
        }
    }

    fn render(
        &mut self,
        cpu: &mut CpuRenderer,
        list: &DisplayList,
        scale: f32,
        background: Color,
        (width, height): (u32, u32),
        videos: &dyn VideoFrames,
    ) -> Result<(), GfxError> {
        // Vello CPU's limit; larger windows are clipped.
        let (w, h) = (
            width.min(u32::from(u16::MAX)),
            height.min(u32::from(u16::MAX)),
        );
        let raster =
            rustomium_base::trace::span(rustomium_base::trace::Category::Gpu, "Raster (CPU)");
        let image = cpu.render_with_videos(list, w, h, scale, background, videos);
        drop(raster);
        let _present = rustomium_base::trace::span(rustomium_base::trace::Category::Gpu, "Present");
        let err = |e: softbuffer::SoftBufferError| GfxError::Gpu(format!("softbuffer: {e}"));
        let mut buffer = self.surface.buffer_mut().map_err(err)?;
        // softbuffer pixels are 0x00RRGGBB; the image is opaque (cleared to
        // the background), so alpha is dropped.
        let stride = width as usize;
        for (y, row) in image.data.chunks_exact(w as usize * 4).enumerate() {
            let start = y * stride;
            let Some(dst) = buffer.get_mut(start..start + w as usize) else {
                break;
            };
            for (d, [r, g, b, _]) in dst.iter_mut().zip(row.as_chunks::<4>().0) {
                *d = (u32::from(*r) << 16) | (u32::from(*g) << 8) | u32::from(*b);
            }
        }
        buffer.present().map_err(err)
    }
}

/// Unconfirmed GPU starts in a row after which the crash guard uses the
/// CPU.
pub const CRASH_GUARD_STARTS: u32 = 2;
/// Seconds after which a crash guard that disabled the GPU lets one start
/// try it again (7 days).
pub const CRASH_GUARD_RETRY_SECS: u64 = 7 * 24 * 60 * 60;

/// Lets the next start use the GPU again (the settings page's "Try the
/// GPU again"): writes `ok` to the crash guard's status file `file`.
pub fn reset_crash_guard(file: &std::path::Path, version: &str) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(file, format!("ok {version}\n"))
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A parsed crash guard status file.
#[derive(Debug, PartialEq)]
enum GuardState<'a> {
    /// `pending <version> <failures>`: GPU rendering started and is not
    /// confirmed yet; `failures` unconfirmed starts came before it.
    Pending { version: &'a str, failures: u32 },
    /// `disabled <version> <unix secs>`: the CPU is used since then.
    Disabled { version: &'a str, since: u64 },
    /// `ok <version>`, an empty or unknown file.
    Other,
}

impl GuardState<'_> {
    fn parse(status: &str) -> GuardState<'_> {
        let mut words = status.split_whitespace();
        let state = words.next().unwrap_or("");
        let version = words.next().unwrap_or("");
        let number = words.next().and_then(|n| n.parse::<u64>().ok());
        match state {
            "pending" => GuardState::Pending {
                version,
                failures: number.map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX)),
            },
            // An older file without a time: treat it as just disabled.
            "disabled" => GuardState::Disabled {
                version,
                since: number.unwrap_or_else(unix_secs),
            },
            _ => GuardState::Other,
        }
    }
}

/// The crash guard's status file: `pending <version> <failures>` while
/// GPU rendering is unconfirmed, `ok <version>` once it worked,
/// `disabled <version> <unix secs>` after [`CRASH_GUARD_STARTS`]
/// unconfirmed starts in a row.
#[derive(Debug)]
struct CrashGuard {
    file: PathBuf,
    version: String,
    /// `pending` was written by this process.
    pending: bool,
    /// Unconfirmed starts in a row before this one.
    failures: u32,
}

impl CrashGuard {
    fn write(&self, line: &str) {
        if let Some(dir) = self.file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&self.file, format!("{line}\n"));
    }

    /// GPU rendering is starting.
    fn begin(&mut self) {
        if !self.pending {
            self.write(&format!("pending {} {}", self.version, self.failures));
            self.pending = true;
        }
    }

    /// GPU rendering worked (or failed recoverably).
    fn confirm(&mut self) {
        if self.pending {
            self.write(&format!("ok {}", self.version));
            self.pending = false;
            self.failures = 0;
        }
    }
}

fn nonzero(v: u32) -> NonZeroU32 {
    NonZeroU32::new(v).unwrap_or(NonZeroU32::MIN)
}

fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_render_paths() {
        assert_eq!(RenderPath::parse("auto"), Some(RenderPath::Auto));
        assert_eq!(RenderPath::parse(""), Some(RenderPath::Auto));
        assert_eq!(RenderPath::parse("GPU"), Some(RenderPath::Hardware));
        assert_eq!(RenderPath::parse("warp"), Some(RenderPath::Software));
        assert_eq!(RenderPath::parse(" cpu "), Some(RenderPath::Cpu));
        assert_eq!(RenderPath::parse("opengl"), None);
        assert!(RenderPath::Auto.allows(false) && !RenderPath::Auto.allows(true));
        assert!(RenderPath::Software.allows(true) && !RenderPath::Software.allows(false));
        assert!(!RenderPath::Cpu.allows(false));
    }

    #[test]
    fn crash_guard_disables_the_gpu_after_an_unconfirmed_start() {
        let dir = std::env::temp_dir().join(format!("rustomium-guard-{}", std::process::id()));
        let file = dir.join("gpu-status.txt");
        let _ = std::fs::remove_dir_all(&dir);
        // A start that begins GPU rendering, then "dies" (no confirm).
        let die = |r: &mut WindowRenderer| {
            if let Some(g) = r.guard.as_mut() {
                g.begin();
                g.pending = false;
            }
        };
        // No status yet: GPU allowed.
        let mut r = WindowRenderer::new(RenderPath::Auto).with_crash_guard(file.clone(), "1.0");
        assert_eq!(r.path(), RenderPath::Auto);
        die(&mut r);
        drop(r);
        assert!(
            std::fs::read_to_string(&file)
                .unwrap()
                .starts_with("pending")
        );
        // One unconfirmed start (e.g. a killed process) is not enough.
        let mut r = WindowRenderer::new(RenderPath::Auto).with_crash_guard(file.clone(), "1.0");
        assert_eq!(r.path(), RenderPath::Auto);
        assert!(!r.crash_guard_fallback());
        die(&mut r);
        drop(r);
        // The second one in a row disables the GPU.
        let r = WindowRenderer::new(RenderPath::Auto).with_crash_guard(file.clone(), "1.0");
        assert_eq!(r.path(), RenderPath::Cpu);
        assert!(r.crash_guard_fallback());
        drop(r);
        // Still disabled for this version, unless asked for explicitly.
        let r = WindowRenderer::new(RenderPath::Auto).with_crash_guard(file.clone(), "1.0");
        assert_eq!(r.path(), RenderPath::Cpu);
        let r2 = WindowRenderer::new(RenderPath::Hardware).with_crash_guard(file.clone(), "1.0");
        assert_eq!(r2.path(), RenderPath::Hardware);
        drop((r, r2));
        // A new version tries the GPU again; a confirmed start stays allowed.
        let mut r = WindowRenderer::new(RenderPath::Auto).with_crash_guard(file.clone(), "1.1");
        assert_eq!(r.path(), RenderPath::Auto);
        if let Some(g) = r.guard.as_mut() {
            g.begin();
        }
        drop(r);
        assert!(std::fs::read_to_string(&file).unwrap().starts_with("ok"));
        let r = WindowRenderer::new(RenderPath::Auto).with_crash_guard(file.clone(), "1.1");
        assert_eq!(r.path(), RenderPath::Auto);
        drop(r);
        // A confirmed start resets the count: one more failure is fine.
        let mut r = WindowRenderer::new(RenderPath::Auto).with_crash_guard(file.clone(), "1.1");
        die(&mut r);
        drop(r);
        let r = WindowRenderer::new(RenderPath::Auto).with_crash_guard(file.clone(), "1.1");
        assert_eq!(r.path(), RenderPath::Auto);
        drop(r);
        // Disabled long ago: one retry; failing it disables again at once.
        std::fs::write(&file, "disabled 1.1 1000\n").unwrap();
        let mut r = WindowRenderer::new(RenderPath::Auto).with_crash_guard(file.clone(), "1.1");
        assert_eq!(r.path(), RenderPath::Auto);
        die(&mut r);
        drop(r);
        let r = WindowRenderer::new(RenderPath::Auto).with_crash_guard(file.clone(), "1.1");
        assert_eq!(r.path(), RenderPath::Cpu);
        drop(r);
        // "Try the GPU again".
        reset_crash_guard(&file, "1.1").unwrap();
        let r = WindowRenderer::new(RenderPath::Auto).with_crash_guard(file.clone(), "1.1");
        assert_eq!(r.path(), RenderPath::Auto);
        drop(r);
        // Files written by older versions still parse.
        assert_eq!(
            GuardState::parse("pending 1.0\n"),
            GuardState::Pending {
                version: "1.0",
                failures: 0
            }
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
