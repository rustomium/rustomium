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
//! marks GPU rendering as "pending" until it has worked for a few seconds,
//! and starts that find it still pending step down — on Windows from any
//! backend (Vulkan first) to D3D12 only, then to the CPU (until the next
//! build).
//!
//! Creating the GPU device costs hundreds of milliseconds (adapter
//! enumeration, device creation, and compiling Vello's shaders: ~200 ms
//! with DXC on D3D12). [`WindowRenderer::prepare_gpu`] starts that on a
//! thread of its own while the caller creates its window; a surface created
//! before it finished is drawn on the CPU (softbuffer) and moves to the GPU
//! at the first render after the device is ready, so the first frame does
//! not wait for the shaders (`RUSTOMIUM_CPU_FIRST_FRAME=0` waits instead).
//!
//! On D3D12 the DXC shader compiler shipped next to the executable is used,
//! or FXC (`d3dcompiler_47.dll`, part of Windows) without it (see
//! [`crate::dx12_shader_compiler`]). The Vulkan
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
use crate::damage::{Damage, DamageRect, DamageStats, DamageTracker, show_damage};
use crate::display_list::DisplayList;
use crate::encode::to_color;
use crate::geom::Color;
use crate::gpu::{RegionRaster, new_vello_renderer, write_rgba};
use crate::gpu_video::{Gpu, GpuVideos, SceneCache, finish_render, prepare_scene};
use crate::video::{NoVideo, VideoFrames};

/// GPU frames, and time since GPU rendering began, after which a start
/// counts as successful for the crash guard: device creation, shader
/// compilation and the first presents are behind it. A crash after that
/// (or a process killed later) is not held against the GPU.
const GUARD_FRAMES: u64 = 5;
const GUARD_TIME: std::time::Duration = std::time::Duration::from_secs(3);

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
    /// Backends the GPU device may use (`None`: wgpu's defaults or
    /// `WGPU_BACKEND`); the crash guard narrows it to D3D12 after crashes.
    backends: Option<wgpu::Backends>,
    /// The GPU device being created by [`WindowRenderer::prepare_gpu`].
    pending: Option<PendingGpu>,
}

/// The device, queue, lost flag and generation of a GPU device, as
/// [`WindowRenderer::shared_device`] gives them.
pub type SharedDevice = (wgpu::Device, wgpu::Queue, Arc<AtomicBool>, u64);

/// A GPU device created on another thread.
struct PendingGpu {
    thread: std::thread::JoinHandle<Result<GpuDevice, String>>,
    software: bool,
}

/// Whether a surface created while the GPU device is still being prepared
/// starts on the CPU (default) rather than waiting for the device.
fn cpu_first_frame() -> bool {
    std::env::var_os("RUSTOMIUM_CPU_FIRST_FRAME").is_none_or(|v| v != "0")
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
    /// Drawn on the CPU until the GPU device being prepared is ready.
    gpu_later: bool,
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

    /// What the window's frames changed and drew (see
    /// [`crate::damage`]).
    pub fn damage_stats(&self) -> DamageStats {
        match &self.kind {
            SurfaceKind::Gpu(g) => g.damage.stats(),
            SurfaceKind::Cpu(c) => c.damage.stats(),
            SurfaceKind::None => DamageStats::default(),
        }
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
    /// What each frame changes: only that is drawn into `target`, which
    /// keeps the window's pixels between frames.
    damage: DamageTracker,
    /// Draws damaged regions into `target`.
    regions: RegionRaster,
    /// `target` changed since it was last presented.
    unpresented: bool,
    /// The last configuration of the surface was accepted (wgpu panics
    /// when the texture of an unconfigured surface is asked for).
    configured: bool,
}

struct CpuSurface {
    surface: softbuffer::Surface<SharedWindow, SharedWindow>,
    _context: softbuffer::Context<SharedWindow>,
    /// The window's pixels (drawn where frames change them).
    frame: Option<crate::RgbaImage>,
    damage: DamageTracker,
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
            backends: None,
            pending: None,
        }
    }

    /// Starts creating the GPU device (instance, adapter, device and
    /// Vello's pipelines) on a thread of its own, so that it overlaps with
    /// the creation of the first window. `on_ready` is called on that
    /// thread when it finished, with the device (`None` if it failed): the
    /// caller then renders again, which moves CPU-drawn surfaces to the GPU
    /// (see [`create_surface`](Self::create_surface)). Does nothing on the
    /// CPU path or when a device exists or is being prepared.
    pub fn prepare_gpu(&mut self, on_ready: impl FnOnce(Option<SharedDevice>) + Send + 'static) {
        if self.gpu.is_some() || self.pending.is_some() {
            return;
        }
        let software = match self.path {
            RenderPath::Auto | RenderPath::Hardware => false,
            RenderPath::Software => true,
            RenderPath::Cpu => return,
        };
        // As in `create_kind`: pending before the driver is touched.
        if let Some(guard) = &mut self.guard {
            guard.begin();
        }
        self.generation += 1;
        let generation = self.generation;
        let backends = self.backends;
        // The thread records the adapter's backend in the status file as
        // soon as it is known (a Vulkan driver crash moves the next start
        // to D3D12); the renderer's own guard learns it when joining.
        let mut guard = self.guard.clone();
        let spawned = std::thread::Builder::new()
            .name("gpu-init".into())
            .spawn(move || {
                let attempt = catch_unwind(AssertUnwindSafe(|| {
                    let mut on_adapter = |backend: wgpu::Backend| {
                        if let Some(guard) = guard.as_mut() {
                            guard.using(backend);
                        }
                    };
                    GpuDevice::new(None, software, false, generation, backends, &mut on_adapter)
                }));
                let result = match attempt {
                    Ok(Ok((dev, _))) => Ok(dev),
                    Ok(Err(e)) => Err(e.to_string()),
                    Err(p) => Err(format!("panicked: {}", panic_text(&*p))),
                };
                on_ready(result.as_ref().ok().map(GpuDevice::shared));
                result
            });
        match spawned {
            Ok(thread) => self.pending = Some(PendingGpu { thread, software }),
            // `create_kind` creates the device then.
            Err(e) => eprintln!("rustomium: cannot start the GPU setup thread: {e}"),
        }
    }

    /// Whether a GPU device is being prepared ([`prepare_gpu`](Self::prepare_gpu)).
    pub fn gpu_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Takes the device [`prepare_gpu`](Self::prepare_gpu) created, waiting
    /// for it if `wait`. Returns `None` while it is still being created
    /// (without `wait`), else why it failed (if it did).
    fn finish_pending(&mut self, wait: bool) -> Option<Option<String>> {
        let pending = self.pending.as_ref()?;
        if !wait && !pending.thread.is_finished() {
            return None;
        }
        let pending = self.pending.take().expect("checked");
        let what = if pending.software {
            "software adapter"
        } else {
            "GPU"
        };
        let error = match pending.thread.join() {
            Ok(Ok(dev)) => {
                if let Some(guard) = &mut self.guard {
                    guard.using(dev.adapter.get_info().backend);
                }
                self.gpu = Some(dev);
                return Some(None);
            }
            Ok(Err(e)) => format!("{what}: {e}"),
            Err(p) => format!("{what}: panicked: {}", panic_text(&*p)),
        };
        // As in `create_kind`: not a crash.
        if let Some(guard) = &mut self.guard {
            guard.confirm();
        }
        Some(Some(error))
    }

    /// Enables the crash guard with the status file `file` (created as
    /// needed) for the build `version` (a version, ideally with a build id:
    /// another build starts afresh). A start that began GPU rendering and
    /// never confirmed it (the process died, e.g. in a GPU driver, within
    /// the first seconds) counts as a failure; [`CRASH_GUARD_STARTS`] in a
    /// row step down, with [`RenderPath::Auto`]:
    ///
    /// 1. on Windows, from any backend to D3D12 only: a crash in a Vulkan
    ///    driver keeps the GPU (D3D12 is already the default there unless
    ///    `WGPU_BACKEND` asks for more; elsewhere this step is skipped);
    /// 2. to the CPU — until the build changes, [`CRASH_GUARD_RETRY_SECS`]
    ///    pass (then one more unconfirmed start disables it again), the GPU
    ///    is asked for explicitly ([`RenderPath::Hardware`]: it uses D3D12
    ///    then) or [`reset_crash_guard`] is called.
    ///
    /// One unconfirmed start alone (a process killed while starting) does
    /// not change anything.
    pub fn with_crash_guard(mut self, file: PathBuf, version: &str) -> Self {
        let decided = Decided::load(file, version, self.path);
        self.path = decided.path;
        self.backends = decided.backends;
        self.guard_fallback = decided.fallback;
        self.guard = Some(decided.guard);
        self
    }

    /// Restricts the GPU device to `backends` (`None`: the defaults): what
    /// a [`ProcessCrashGuard`] decided for a GPU process, which has no
    /// status file of its own.
    #[doc(hidden)]
    pub fn with_backends(mut self, backends: Option<wgpu::Backends>) -> Self {
        self.backends = backends;
        self
    }

    /// The backend of the current GPU device (`None` on the CPU path or
    /// before a device was created).
    #[doc(hidden)]
    pub fn gpu_backend(&self) -> Option<wgpu::Backend> {
        self.gpu.as_ref().map(|d| d.adapter.get_info().backend)
    }

    /// GPU frames presented so far (all windows).
    #[doc(hidden)]
    pub fn gpu_frames(&self) -> u64 {
        self.gpu_frames
    }

    /// Backends a GPU device may use, if the crash guard narrowed them.
    #[doc(hidden)]
    pub fn guard_backends(&self) -> Option<wgpu::Backends> {
        self.backends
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
        // The device is still being created: the CPU draws until it is ready.
        if self
            .pending
            .as_ref()
            .is_some_and(|p| !p.thread.is_finished())
            && cpu_first_frame()
        {
            match CpuSurface::new(window.clone(), width, height) {
                Ok(c) => {
                    return Ok(WindowSurface {
                        window,
                        width,
                        height,
                        info: String::new(),
                        kind: SurfaceKind::Cpu(c),
                        fallbacks,
                        gpu_later: true,
                    });
                }
                Err(e) => fallbacks.push(format!("CPU first frame: {e}")),
            }
        }
        let kind = self.create_kind(&window, width, height, self.path, &mut fallbacks)?;
        Ok(WindowSurface {
            window,
            width,
            height,
            info: self.gpu_info(&kind),
            kind,
            fallbacks,
            gpu_later: false,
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
        // A device being prepared is the one to use (its failure is the
        // GPU's: it is not tried again here).
        let prepared_error = self.finish_pending(true).flatten();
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
            _ if prepared_error.is_some() => &[],
            RenderPath::Auto | RenderPath::Hardware => &[false],
            RenderPath::Software => &[true],
            RenderPath::Cpu => &[],
        };
        fallbacks.extend(prepared_error);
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
            let backends = self.backends;
            let after_loss = self.gpu_losses > 0;
            let guard = &mut self.guard;
            let attempt = catch_unwind(AssertUnwindSafe(|| {
                // Recorded before the device and pipelines are created: a
                // crash in a Vulkan driver then moves the next starts to D3D12.
                let mut on_adapter = |backend: wgpu::Backend| {
                    if let Some(guard) = guard.as_mut() {
                        guard.using(backend);
                    }
                };
                let (dev, surface) = GpuDevice::new(
                    Some(window),
                    software,
                    after_loss,
                    generation,
                    backends,
                    &mut on_adapter,
                )?;
                let surface = surface.ok_or_else(|| GfxError::Gpu("no surface".into()))?;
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
    pub fn shared_device(&self) -> Option<SharedDevice> {
        self.gpu.as_ref().map(GpuDevice::shared)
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
        if surface.gpu_later
            && let Some(error) = self.finish_pending(false).or_else(|| {
                // Another surface already took the prepared device.
                self.pending.is_none().then_some(None)
            })
        {
            surface.gpu_later = false;
            match error {
                Some(e) => {
                    eprintln!("rustomium: not using {e}");
                    surface.fallbacks.push(e);
                }
                None if self.gpu.is_some() => {
                    // Release the softbuffer surface, then present with the GPU.
                    surface.kind = SurfaceKind::None;
                    let mut fallbacks = Vec::new();
                    surface.kind = self.create_kind(
                        &surface.window,
                        size.0,
                        size.1,
                        self.path,
                        &mut fallbacks,
                    )?;
                    surface.info = self.gpu_info(&surface.kind);
                    for f in &fallbacks {
                        eprintln!("rustomium: not using {f}");
                    }
                    eprintln!("rustomium: now rendering with {}", surface.description());
                    surface.fallbacks.extend(fallbacks);
                }
                None => {}
            }
        }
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
                                if let Some(guard) = &mut self.guard
                                    && guard.due(self.gpu_frames)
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
        // Release the old swap chain first, before its device: a window
        // has one swap chain at a time, and the new one is made for the
        // same window.
        surface.kind = SurfaceKind::None;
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
    fn shared(&self) -> SharedDevice {
        (
            self.device.clone(),
            self.queue.clone(),
            self.lost.clone(),
            self.generation,
        )
    }

    /// Creates an instance (on `backends` if given), a surface for
    /// `window` if given, an adapter (that can present to it), a device and
    /// Vello's pipelines. `on_adapter` learns the adapter's backend before
    /// the device is created. Without a window, surfaces are checked when
    /// they are created ([`GpuDevice::surface_for`]). `after_loss`: a lost
    /// device came before, whose D3D12 swap chain may still hold the window
    /// (a window has one swap chain of its own; D3D12 then presents through
    /// DirectComposition, which has no such limit).
    fn new(
        window: Option<&SharedWindow>,
        software: bool,
        after_loss: bool,
        generation: u64,
        backends: Option<wgpu::Backends>,
        on_adapter: &mut dyn FnMut(wgpu::Backend),
    ) -> Result<(GpuDevice, Option<wgpu::Surface<'static>>), GfxError> {
        let gpu = |e: &dyn fmt::Display| GfxError::Gpu(e.to_string());
        // WARP is a D3D12 adapter; elsewhere the fallback adapter of the
        // default backends (e.g. lavapipe on Vulkan). Only the backends
        // asked for are initialized: creating a Vulkan instance alone loads
        // and initializes the Vulkan driver.
        let mut backends = backends.unwrap_or_else(crate::default_backends);
        if software && cfg!(windows) {
            backends = wgpu::Backends::DX12;
        }
        let open = |shader_compiler: wgpu::Dx12Compiler| {
            let mut backend_options = wgpu::BackendOptions::from_env_or_default();
            backend_options.dx12.shader_compiler = shader_compiler;
            if after_loss {
                backend_options.dx12.presentation_system = wgpu::Dx12SwapchainKind::DxgiFromVisual;
            }
            let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
                display: None,
                backends,
                flags: wgpu::InstanceFlags::from_build_config().with_env(),
                memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
                backend_options,
            });
            let surface = window
                .map(|w| instance.create_surface(w.clone()))
                .transpose()
                .map_err(|e| gpu(&e))?;
            let adapter =
                pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::from_env().unwrap_or_default(),
                    force_fallback_adapter: software,
                    compatible_surface: surface.as_ref(),
                    apply_limit_buckets: false,
                }))
                .map_err(|e| gpu(&e))?;
            Ok::<_, GfxError>((instance, surface, adapter))
        };
        // wgpu leaves D3D12 out when the bundled DXC does not load.
        let compiler = crate::dx12_shader_compiler(backends);
        let (instance, surface, adapter) = match open(compiler.clone()) {
            Err(_) if crate::dx12_fxc_fallback(&compiler) => open(wgpu::Dx12Compiler::Fxc)?,
            r => r?,
        };
        let info = adapter.get_info();
        if !software && info.device_type == wgpu::DeviceType::Cpu {
            return Err(GfxError::Gpu(format!(
                "no hardware adapter (only the software rasterizer {})",
                info.name
            )));
        }
        on_adapter(info.backend);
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
        // Compiling Vello's shaders dominates device setup (on D3D12 several
        // times longer with FXC than with DXC): logged to compare.
        let start = std::time::Instant::now();
        let renderer =
            new_vello_renderer(&device).map_err(|e| GfxError::Gpu(format!("{info}: {e}")))?;
        eprintln!(
            "rustomium: Vello pipelines created in {} ms",
            start.elapsed().as_millis()
        );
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

/// Configures `surface` for `dev`. wgpu reports a rejected configuration
/// (e.g. D3D12 cannot create a swap chain for the window) as an error of
/// the device, not to the caller: it is caught here and returned.
fn configure_surface(
    dev: &GpuDevice,
    surface: &wgpu::Surface<'static>,
    config: &wgpu::SurfaceConfiguration,
) -> Result<(), GfxError> {
    let scope = dev.device.push_error_scope(wgpu::ErrorFilter::Validation);
    surface.configure(&dev.device, config);
    match pollster::block_on(scope.pop()) {
        None => Ok(()),
        Some(e) => Err(GfxError::Gpu(format!(
            "{}: configuring the surface failed: {e}",
            dev.info
        ))),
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
        configure_surface(dev, &surface, &config)?;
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
            damage: DamageTracker::new(),
            regions: RegionRaster::default(),
            unpresented: true,
            configured: true,
        })
    }

    /// Configures the surface again with `config` (see [`configure_surface`]).
    fn reconfigure(&mut self, dev: &GpuDevice) {
        self.configured = match configure_surface(dev, &self.surface, &self.config) {
            Ok(()) => true,
            Err(e) => {
                eprintln!("rustomium: {e}");
                false
            }
        };
    }

    fn resize(&mut self, dev: &GpuDevice, width: u32, height: u32) {
        self.config.width = width;
        self.config.height = height;
        self.reconfigure(dev);
        self.target = create_target(&dev.device, width, height);
        self.target_view = self
            .target
            .create_view(&wgpu::TextureViewDescriptor::default());
        self.damage.invalidate();
    }

    #[allow(clippy::too_many_arguments)]
    fn render(
        &mut self,
        dev: &mut GpuDevice,
        cpu: &mut CpuRenderer,
        list: &DisplayList,
        scale: f32,
        background: Color,
        size: (u32, u32),
        videos: &dyn VideoFrames,
    ) -> Result<(), GfxError> {
        let start = std::time::Instant::now();
        let damage_span =
            rustomium_base::trace::span(rustomium_base::trace::Category::Gpu, "Damage");
        let damage = self.damage.update(list, scale, size, background);
        let (draw, tints) = if show_damage() {
            let draw = self.damage.with_flashed(damage.clone(), size);
            (draw, self.damage.flash(&damage, size))
        } else {
            (damage, Vec::new())
        };
        drop(damage_span);
        let frame = Frame {
            list,
            scale,
            background,
            size,
            videos,
        };
        let mut result = match &draw {
            Damage::None => Ok(()),
            Damage::Full => self.draw_whole(dev, cpu, &frame),
            Damage::Rects(rects) => {
                let rects: Vec<_> = rects.iter().map(|r| (*r, None)).collect();
                self.draw_regions(dev, cpu, &frame, &rects)
            }
        };
        if result.is_ok() && !tints.is_empty() {
            let tints: Vec<_> = tints.into_iter().map(|(r, c)| (r, Some(c))).collect();
            result = self.draw_regions(dev, cpu, &frame, &tints);
        }
        if draw != Damage::None || result.is_err() {
            finish_render(&mut dev.videos, &mut dev.renderer);
        }
        let drawn = std::time::Instant::now();
        if result.is_err() {
            // What the target holds is unknown.
            self.damage.invalidate();
        } else if draw != Damage::None {
            self.unpresented = true;
        }
        if result.is_ok() && self.unpresented {
            result = self.present(dev);
        }
        self.timings = (
            (drawn - start).as_micros() as u64,
            drawn.elapsed().as_micros() as u64,
        );
        result
    }

    /// Draws all of `frame` into the target.
    fn draw_whole(
        &mut self,
        dev: &mut GpuDevice,
        cpu: &mut CpuRenderer,
        frame: &Frame<'_>,
    ) -> Result<(), GfxError> {
        let (width, height) = frame.size;
        let prepare_span =
            rustomium_base::trace::span(rustomium_base::trace::Category::Gpu, "Encode scene");
        let stats = prepare_scene(
            &mut self.scene,
            &mut self.cache,
            &mut dev.videos,
            frame.list,
            frame.scale,
            frame.size,
            frame.videos,
            &mut Gpu {
                device: &dev.device,
                queue: &dev.queue,
                renderer: &mut dev.renderer,
            },
        );
        drop(prepare_span);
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
                        base_color: to_color(frame.background),
                        width,
                        height,
                        antialiasing_method: AaConfig::Area,
                    },
                )
                .map_err(|e| GfxError::Gpu(e.to_string()))
        } else {
            self.draw_on_cpu(dev, cpu, frame, &stats);
            Ok(())
        }
    }

    /// Vello's buffers have fixed sizes, and it draws nothing at all for a
    /// scene that overflows them (the window would keep showing the
    /// previous frame): such frames are drawn on the CPU.
    fn draw_on_cpu(
        &mut self,
        dev: &GpuDevice,
        cpu: &mut CpuRenderer,
        frame: &Frame<'_>,
        stats: &crate::SceneStats,
    ) {
        if self.cpu_frames == 0 {
            eprintln!(
                "rustomium: a frame is too complex for the GPU rasterizer \
                 ({stats:?}); drawing such frames on the CPU"
            );
        }
        self.cpu_frames += 1;
        let (width, height) = frame.size;
        let image = cpu.render_with_videos(
            frame.list,
            width,
            height,
            frame.scale,
            frame.background,
            frame.videos,
        );
        write_rgba(&dev.queue, &self.target, &image);
    }

    /// Draws the regions `rects` of `frame` into the target, each tinted
    /// with its colour if it has one ([`show_damage`]).
    fn draw_regions(
        &mut self,
        dev: &mut GpuDevice,
        cpu: &mut CpuRenderer,
        frame: &Frame<'_>,
        rects: &[(DamageRect, Option<Color>)],
    ) -> Result<(), GfxError> {
        let mut raster =
            rustomium_base::trace::span(rustomium_base::trace::Category::Gpu, "Raster regions");
        raster.arg("regions", rects.len());
        // One render for all regions (tinted ones, `RUSTOMIUM_SHOW_DAMAGE`,
        // are drawn one by one).
        if rects.iter().all(|(_, tint)| tint.is_none()) {
            let regions: Vec<DamageRect> = rects.iter().map(|(r, _)| *r).collect();
            let drawn = self.regions.draw_all(
                &mut Gpu {
                    device: &dev.device,
                    queue: &dev.queue,
                    renderer: &mut dev.renderer,
                },
                &mut dev.videos,
                frame.list,
                frame.scale,
                frame.background,
                frame.size,
                frame.videos,
                &regions,
                &self.target,
            )?;
            if !drawn {
                let stats = crate::scene_stats(frame.list, frame.scale, frame.size);
                self.draw_on_cpu(dev, cpu, frame, &stats);
            }
            return Ok(());
        }
        for (i, &(rect, tint)) in rects.iter().enumerate() {
            let drawn = self.regions.draw(
                &mut Gpu {
                    device: &dev.device,
                    queue: &dev.queue,
                    renderer: &mut dev.renderer,
                },
                &mut dev.videos,
                i == 0,
                frame.list,
                frame.scale,
                frame.background,
                frame.size,
                frame.videos,
                rect,
                tint,
                &self.target,
            )?;
            if !drawn {
                let stats = crate::scene_stats(frame.list, frame.scale, frame.size);
                self.draw_on_cpu(dev, cpu, frame, &stats);
                return Ok(());
            }
        }
        Ok(())
    }

    /// Shows the target in the window.
    fn present(&mut self, dev: &GpuDevice) -> Result<(), GfxError> {
        let acquire = rustomium_base::trace::span(
            rustomium_base::trace::Category::Gpu,
            "Acquire surface texture",
        );
        if !self.configured {
            // Configuring it failed (a swap chain for a window whose old
            // one is still held by a lost device): another try, else the
            // frame fails and enough failures replace the surface.
            self.reconfigure(dev);
            if !self.configured {
                return Err(GfxError::Gpu("the surface is not configured".into()));
            }
        }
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
                self.reconfigure(dev);
                return Ok(());
            }
            other => return Err(GfxError::Gpu(format!("surface error: {other:?}"))),
        };
        drop(acquire);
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
        self.unpresented = false;
        Ok(())
    }
}

/// One frame to draw.
struct Frame<'a> {
    list: &'a DisplayList,
    scale: f32,
    background: Color,
    size: (u32, u32),
    videos: &'a dyn VideoFrames,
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
            frame: None,
            damage: DamageTracker::new(),
        })
    }

    fn resize(&mut self, width: u32, height: u32) {
        if let Err(e) = self.surface.resize(nonzero(width), nonzero(height)) {
            eprintln!("rustomium: cannot resize the CPU surface: {e}");
        }
        self.frame = None;
        self.damage.invalidate();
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
        let damage = self.damage.update(list, scale, (w, h), background);
        let (mut draw, tints) = if show_damage() {
            let draw = self.damage.with_flashed(damage.clone(), (w, h));
            (draw, self.damage.flash(&damage, (w, h)))
        } else {
            (damage, Vec::new())
        };
        if self
            .frame
            .as_ref()
            .is_none_or(|f| (f.width, f.height) != (w, h))
        {
            draw = Damage::Full;
        }
        let raster =
            rustomium_base::trace::span(rustomium_base::trace::Category::Gpu, "Raster (CPU)");
        let rects: Vec<DamageRect> = match &draw {
            Damage::None => Vec::new(),
            Damage::Full => {
                self.frame = Some(cpu.render_with_videos(list, w, h, scale, background, videos));
                vec![DamageRect::new(0, 0, w, h)]
            }
            Damage::Rects(rects) => {
                let frame = self.frame.as_mut().expect("a frame");
                for r in rects {
                    let image = cpu.render_region(list, w, h, scale, background, videos, *r);
                    blit(frame, &image, r.x, r.y);
                }
                rects.clone()
            }
        };
        let frame = self.frame.as_mut().expect("a frame");
        for (r, tint) in &tints {
            tint_rect(frame, *r, *tint);
        }
        drop(raster);
        if rects.is_empty() {
            return Ok(());
        }
        let _present = rustomium_base::trace::span(rustomium_base::trace::Category::Gpu, "Present");
        let err = |e: softbuffer::SoftBufferError| GfxError::Gpu(format!("softbuffer: {e}"));
        let mut buffer = self.surface.buffer_mut().map_err(err)?;
        // A buffer that still holds the last frame only needs the changed
        // regions; others get everything.
        let rects = if buffer.age() == 1 {
            rects
        } else {
            vec![DamageRect::new(0, 0, w, h)]
        };
        // softbuffer pixels are 0x00RRGGBB; the image is opaque (cleared to
        // the background), so alpha is dropped.
        let stride = width as usize;
        for r in &rects {
            for y in r.y..r.y + r.height {
                let src = (y as usize * w as usize + r.x as usize) * 4;
                let Some(row) = frame.data.get(src..src + r.width as usize * 4) else {
                    break;
                };
                let start = y as usize * stride + r.x as usize;
                let Some(dst) = buffer.get_mut(start..start + r.width as usize) else {
                    break;
                };
                for (d, [r, g, b, _]) in dst.iter_mut().zip(row.as_chunks::<4>().0) {
                    *d = (u32::from(*r) << 16) | (u32::from(*g) << 8) | u32::from(*b);
                }
            }
        }
        let damage: Vec<softbuffer::Rect> = rects
            .iter()
            .filter_map(|r| {
                Some(softbuffer::Rect {
                    x: r.x,
                    y: r.y,
                    width: NonZeroU32::new(r.width)?,
                    height: NonZeroU32::new(r.height)?,
                })
            })
            .collect();
        buffer.present_with_damage(&damage).map_err(err)
    }
}

/// Copies `src` into `dst` at (`x`, `y`).
fn blit(dst: &mut crate::RgbaImage, src: &crate::RgbaImage, x: u32, y: u32) {
    let (dw, sw) = (dst.width as usize, src.width as usize);
    for row in 0..src.height as usize {
        let d = ((y as usize + row) * dw + x as usize) * 4;
        let s = row * sw * 4;
        if let (Some(d), Some(s)) = (dst.data.get_mut(d..d + sw * 4), src.data.get(s..s + sw * 4)) {
            d.copy_from_slice(s);
        }
    }
}

/// Blends `tint` over the region `r` of `image` ([`show_damage`]).
fn tint_rect(image: &mut crate::RgbaImage, r: DamageRect, tint: Color) {
    let a = u32::from(tint.a);
    let w = image.width as usize;
    for y in r.y..(r.y + r.height).min(image.height) {
        for x in r.x..(r.x + r.width).min(image.width) {
            let i = (y as usize * w + x as usize) * 4;
            for (c, t) in image.data[i..i + 3]
                .iter_mut()
                .zip([tint.r, tint.g, tint.b])
            {
                *c = ((u32::from(*c) * (255 - a) + u32::from(t) * a) / 255) as u8;
            }
        }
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

/// What the crash guard's status file decided for a start with `path`.
struct Decided {
    guard: CrashGuard,
    path: RenderPath,
    backends: Option<wgpu::Backends>,
    /// The guard chose the CPU.
    fallback: bool,
}

impl Decided {
    /// Reads the status `file` of build `version` (see
    /// [`WindowRenderer::with_crash_guard`]); logs and records new
    /// decisions.
    fn load(file: PathBuf, version: &str, path: RenderPath) -> Decided {
        let status = std::fs::read_to_string(&file).unwrap_or_default();
        let now = unix_secs();
        let (guard, decision) = CrashGuard::load(file, version, &status, now, cfg!(windows));
        let mut out = Decided {
            backends: (guard.level == GuardLevel::D3d12
                && std::env::var_os("WGPU_BACKEND").is_none())
            .then_some(wgpu::Backends::DX12),
            guard,
            path,
            fallback: false,
        };
        match decision {
            GuardDecision::Gpu => {}
            GuardDecision::NewlyD3d12 => eprintln!(
                "rustomium: GPU rendering did not complete the last {CRASH_GUARD_STARTS} times ({}); using D3D12 only",
                out.guard.file.display()
            ),
            GuardDecision::Disabled { newly } if path == RenderPath::Auto => {
                eprintln!(
                    "rustomium: GPU rendering did not complete the last {CRASH_GUARD_STARTS} times ({}); using the CPU (Settings → Graphics, or RUSTOMIUM_GPU=gpu, tries the GPU again)",
                    out.guard.file.display()
                );
                // The time of the first decision is kept: rewriting it at
                // every start would postpone the retry forever.
                if newly {
                    out.guard
                        .write(&format!("disabled {} {now}", out.guard.version));
                }
                out.path = RenderPath::Cpu;
                out.fallback = true;
            }
            GuardDecision::Disabled { .. } => {}
        }
        out
    }
}

/// The crash guard of a GPU *process* (docs/design-gpu-process.md §7),
/// kept by the browser: the sandboxed GPU process cannot write the status
/// file, and its crashes do not end the browser, so the guard steps down
/// while the browser runs. Same file, states and thresholds as
/// [`WindowRenderer::with_crash_guard`]:
///
/// - [`ProcessCrashGuard::begin`] before a GPU process that will use the
///   GPU starts (`pending`), [`ProcessCrashGuard::using`] with the backend
///   it reports;
/// - [`ProcessCrashGuard::due`] / [`ProcessCrashGuard::confirm`] once it
///   presented for a while (`ok`);
/// - [`ProcessCrashGuard::crashed`] when it died: the file is read again,
///   exactly as the next browser start would read it, which gives the
///   path and backends for the replacement process.
#[derive(Debug)]
pub struct ProcessCrashGuard {
    guard: CrashGuard,
    /// The path asked for (`--disable-gpu`, `RUSTOMIUM_GPU`).
    requested: RenderPath,
    path: RenderPath,
    backends: Option<wgpu::Backends>,
    fallback: bool,
    version: String,
}

impl ProcessCrashGuard {
    /// Reads the status `file` for build `version` and a start asking for
    /// `path`.
    pub fn load(file: PathBuf, version: &str, path: RenderPath) -> ProcessCrashGuard {
        let d = Decided::load(file, version, path);
        ProcessCrashGuard {
            guard: d.guard,
            requested: path,
            path: d.path,
            backends: d.backends,
            fallback: d.fallback,
            version: version.to_owned(),
        }
    }

    /// The path the next GPU process should use.
    pub fn path(&self) -> RenderPath {
        self.path
    }

    /// The backends it may use (`None`: the defaults).
    pub fn backends(&self) -> Option<wgpu::Backends> {
        self.backends
    }

    /// Whether the guard chose the CPU (GPU rendering failed before).
    pub fn fell_back(&self) -> bool {
        self.fallback
    }

    /// A GPU process that may use the GPU is starting.
    pub fn begin(&mut self) {
        if self.path != RenderPath::Cpu {
            self.guard.begin();
        }
    }

    /// The GPU process chose an adapter of `backend`.
    pub fn using(&mut self, backend: wgpu::Backend) {
        self.guard.using(backend);
    }

    /// Whether `frames` presented GPU frames confirm the GPU process.
    pub fn due(&self, frames: u64) -> bool {
        self.guard.due(frames)
    }

    /// GPU rendering works (or the process ended normally).
    pub fn confirm(&mut self) {
        self.guard.confirm();
    }

    /// Whether a start is pending (not confirmed).
    pub fn pending(&self) -> bool {
        self.guard.pending
    }

    /// The GPU process died: the start stays unconfirmed and the status
    /// file decides again (one more crash in a row, possibly the next
    /// level).
    pub fn crashed(&mut self) {
        let file = self.guard.file.clone();
        // Not confirmed: dropping the old guard writes nothing.
        self.guard.pending = false;
        *self = ProcessCrashGuard::load(file, &self.version.clone(), self.requested);
    }
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The backends the crash guard lets the GPU device use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuardLevel {
    /// wgpu's defaults (Vulkan before D3D12 on Windows).
    Any,
    /// D3D12 only (Windows), after crashes with any backend.
    D3d12,
}

impl GuardLevel {
    fn name(self) -> &'static str {
        match self {
            GuardLevel::Any => "any",
            GuardLevel::D3d12 => "d3d12",
        }
    }
}

/// A parsed crash guard status file. Extra words are `key=value`
/// (`level=d3d12`, `backend=vulkan`); files without them still parse.
#[derive(Debug, PartialEq)]
enum GuardState<'a> {
    /// `pending <version> <failures> level=<level> [backend=<backend>]`:
    /// GPU rendering started and is not confirmed yet; `failures`
    /// unconfirmed starts came before it; `backend` is the adapter's, once
    /// one was chosen.
    Pending {
        version: &'a str,
        failures: u32,
        level: GuardLevel,
        backend: Option<&'a str>,
    },
    /// `ok <version> [level=<level>]`: GPU rendering worked.
    Ok { version: &'a str, level: GuardLevel },
    /// `disabled <version> <unix secs>`: the CPU is used since then.
    Disabled { version: &'a str, since: u64 },
    /// An empty or unknown file.
    Other,
}

impl GuardState<'_> {
    fn parse(status: &str) -> GuardState<'_> {
        let mut words = status.split_whitespace();
        let state = words.next().unwrap_or("");
        let version = words.next().unwrap_or("");
        let rest: Vec<&str> = words.collect();
        let number = rest.iter().find_map(|w| w.parse::<u64>().ok());
        let value = |key: &str| {
            rest.iter()
                .find_map(|w| w.strip_prefix(key)?.strip_prefix('='))
        };
        let level = match value("level") {
            Some("d3d12") => GuardLevel::D3d12,
            _ => GuardLevel::Any,
        };
        match state {
            "pending" => GuardState::Pending {
                version,
                failures: number.map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX)),
                level,
                backend: value("backend"),
            },
            "ok" => GuardState::Ok { version, level },
            // An older file without a time: treat it as just disabled.
            "disabled" => GuardState::Disabled {
                version,
                since: number.unwrap_or_else(unix_secs),
            },
            _ => GuardState::Other,
        }
    }
}

/// What the crash guard decided for this start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuardDecision {
    /// The GPU may be used (at the guard's level).
    Gpu,
    /// The GPU may be used, with D3D12 only from now on.
    NewlyD3d12,
    /// The CPU should be used (`newly`: decided by this start).
    Disabled { newly: bool },
}

/// The crash guard's status file (see [`GuardState`]): `pending` while GPU
/// rendering is unconfirmed, `ok` once it worked, `disabled` after
/// [`CRASH_GUARD_STARTS`] unconfirmed starts in a row at the last level.
#[derive(Debug, Clone)]
struct CrashGuard {
    file: PathBuf,
    version: String,
    /// `pending` was written by this process.
    pending: bool,
    /// Unconfirmed starts in a row before this one (at this level).
    failures: u32,
    level: GuardLevel,
    /// The backend of the adapter this process chose (while pending).
    backend: Option<wgpu::Backend>,
    /// When `pending` was written.
    begun: Option<std::time::Instant>,
}

impl CrashGuard {
    /// The guard for build `version` given the status file's contents at
    /// `now`; `windows`: the D3D12-only level exists.
    fn load(
        file: PathBuf,
        version: &str,
        status: &str,
        now: u64,
        windows: bool,
    ) -> (CrashGuard, GuardDecision) {
        let mut guard = CrashGuard {
            file,
            version: version.to_owned(),
            pending: false,
            failures: 0,
            level: GuardLevel::Any,
            backend: None,
            begun: None,
        };
        let decision = match GuardState::parse(status) {
            // The last start died before confirming: one more failure.
            GuardState::Pending {
                version: v,
                failures,
                level,
                backend,
            } if v == version => {
                guard.level = level;
                guard.failures = failures.saturating_add(1);
                if guard.failures < CRASH_GUARD_STARTS {
                    GuardDecision::Gpu
                } else if level == GuardLevel::Any
                    && windows
                    // Unknown: it died before an adapter was chosen (e.g.
                    // while the Vulkan driver initialized).
                    && backend.is_none_or(|b| b == "vulkan")
                {
                    guard.level = GuardLevel::D3d12;
                    guard.failures = 0;
                    GuardDecision::NewlyD3d12
                } else {
                    GuardDecision::Disabled { newly: true }
                }
            }
            GuardState::Ok { version: v, level } if v == version => {
                guard.level = level;
                GuardDecision::Gpu
            }
            GuardState::Disabled { version: v, since } if v == version => {
                // An explicit or later retry uses what failed last.
                if windows {
                    guard.level = GuardLevel::D3d12;
                }
                if now.saturating_sub(since) < CRASH_GUARD_RETRY_SECS {
                    GuardDecision::Disabled { newly: false }
                } else {
                    // Retry after a while; a failure disables it again.
                    guard.failures = CRASH_GUARD_STARTS - 1;
                    GuardDecision::Gpu
                }
            }
            // No file, or another build: GPU allowed.
            _ => GuardDecision::Gpu,
        };
        (guard, decision)
    }

    fn write(&self, line: &str) {
        if let Some(dir) = self.file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&self.file, format!("{line}\n"));
    }

    fn write_pending(&self) {
        let backend = self
            .backend
            .map(|b| format!(" backend={}", format!("{b:?}").to_ascii_lowercase()))
            .unwrap_or_default();
        self.write(&format!(
            "pending {} {} level={}{backend}",
            self.version,
            self.failures,
            self.level.name()
        ));
    }

    /// GPU rendering is starting.
    fn begin(&mut self) {
        if !self.pending {
            self.backend = None;
            self.pending = true;
            self.begun = Some(std::time::Instant::now());
            self.write_pending();
        }
    }

    /// The adapter chosen while starting uses `backend`.
    fn using(&mut self, backend: wgpu::Backend) {
        if self.pending && self.backend != Some(backend) {
            self.backend = Some(backend);
            self.write_pending();
        }
    }

    /// Whether `frames` GPU frames since the start confirm GPU rendering.
    fn due(&self, frames: u64) -> bool {
        self.pending
            && frames >= GUARD_FRAMES
            && self.begun.is_some_and(|t| t.elapsed() >= GUARD_TIME)
    }

    /// GPU rendering worked (or failed recoverably).
    fn confirm(&mut self) {
        if self.pending {
            match self.level {
                GuardLevel::Any => self.write(&format!("ok {}", self.version)),
                level => self.write(&format!("ok {} level={}", self.version, level.name())),
            }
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
    fn crash_guard_steps_down_after_unconfirmed_starts() {
        let dir = std::env::temp_dir().join(format!("rustomium-guard-{}", std::process::id()));
        let file = dir.join("gpu-status.txt");
        let _ = std::fs::remove_dir_all(&dir);
        let start = |path: RenderPath, version: &str| {
            WindowRenderer::new(path).with_crash_guard(file.clone(), version)
        };
        let read = || std::fs::read_to_string(&file).unwrap();
        // A start that begins GPU rendering, then "dies" (no confirm).
        let die = |r: &mut WindowRenderer| {
            if let Some(g) = r.guard.as_mut() {
                g.begin();
                g.pending = false;
            }
        };
        // `WGPU_BACKEND` takes precedence over the guard's level.
        let env_backend = std::env::var_os("WGPU_BACKEND").is_some();
        let d3d12 =
            |r: &WindowRenderer| env_backend || r.guard_backends() == Some(wgpu::Backends::DX12);
        // No status yet: GPU allowed, any backend.
        let mut r = start(RenderPath::Auto, "1.0");
        assert_eq!(r.path(), RenderPath::Auto);
        assert_eq!(r.guard_backends(), None);
        die(&mut r);
        drop(r);
        assert_eq!(read(), "pending 1.0 0 level=any\n");
        // One unconfirmed start (e.g. a killed process) changes nothing.
        let mut r = start(RenderPath::Auto, "1.0");
        assert_eq!(r.path(), RenderPath::Auto);
        assert_eq!(r.guard_backends(), None);
        assert!(!r.crash_guard_fallback());
        die(&mut r);
        drop(r);
        if cfg!(windows) {
            // The second one in a row: D3D12 only (Vulkan crashed, or the
            // process died before an adapter was chosen).
            let mut r = start(RenderPath::Auto, "1.0");
            assert_eq!(r.path(), RenderPath::Auto);
            assert!(d3d12(&r));
            die(&mut r);
            drop(r);
            assert_eq!(read(), "pending 1.0 0 level=d3d12\n");
            let mut r = start(RenderPath::Auto, "1.0");
            assert!(d3d12(&r) && r.path() == RenderPath::Auto);
            die(&mut r);
            drop(r);
        }
        // Then the CPU.
        let r = start(RenderPath::Auto, "1.0");
        assert_eq!(r.path(), RenderPath::Cpu);
        assert!(r.crash_guard_fallback());
        drop(r);
        let disabled = read();
        assert!(disabled.starts_with("disabled 1.0 "), "{disabled}");
        // Still disabled for this build; the time of the decision is kept
        // (rewriting it at every start would postpone the retry forever).
        let r = start(RenderPath::Auto, "1.0");
        assert_eq!(r.path(), RenderPath::Cpu);
        drop(r);
        assert_eq!(read(), disabled);
        // Asked for explicitly: the GPU, on the last level tried.
        let r = start(RenderPath::Hardware, "1.0");
        assert_eq!(r.path(), RenderPath::Hardware);
        assert!(!cfg!(windows) || d3d12(&r));
        drop(r);
        // Another build (a new version or build id) starts afresh; a
        // confirmed start stays allowed.
        let mut r = start(RenderPath::Auto, "1.0+b2");
        assert_eq!(r.path(), RenderPath::Auto);
        assert_eq!(r.guard_backends(), None);
        if let Some(g) = r.guard.as_mut() {
            g.begin();
        }
        drop(r);
        assert_eq!(read(), "ok 1.0+b2\n");
        // A confirmed start resets the count: one more failure is fine.
        let mut r = start(RenderPath::Auto, "1.0+b2");
        die(&mut r);
        drop(r);
        let r = start(RenderPath::Auto, "1.0+b2");
        assert_eq!(r.path(), RenderPath::Auto);
        assert_eq!(r.guard_backends(), None);
        drop(r);
        // "Try the GPU again".
        std::fs::write(&file, "disabled 1.0+b2 1000\n").unwrap();
        reset_crash_guard(&file, "1.0+b2").unwrap();
        let r = start(RenderPath::Auto, "1.0+b2");
        assert_eq!(r.path(), RenderPath::Auto);
        assert_eq!(r.guard_backends(), None);
        drop(r);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_guard_levels() {
        let load = |status: &str, now: u64, windows: bool| {
            let (g, d) = CrashGuard::load(PathBuf::from("unused"), "1.0", status, now, windows);
            (d, g.level, g.failures)
        };
        use GuardDecision::*;
        use GuardLevel::*;
        let now = 10 * CRASH_GUARD_RETRY_SECS;
        // A Vulkan crash, or a death before an adapter was chosen, moves
        // Windows to D3D12; elsewhere (no D3D12) to the CPU.
        let vulkan = "pending 1.0 1 level=any backend=vulkan";
        assert_eq!(load(vulkan, now, true), (NewlyD3d12, D3d12, 0));
        assert_eq!(
            load("pending 1.0 1 level=any", now, true),
            (NewlyD3d12, D3d12, 0)
        );
        assert_eq!(load(vulkan, now, false), (Disabled { newly: true }, Any, 2));
        // A crash on D3D12 itself skips that step.
        let dx12 = "pending 1.0 1 level=any backend=dx12";
        assert_eq!(load(dx12, now, true), (Disabled { newly: true }, Any, 2));
        let d3d12 = "pending 1.0 1 level=d3d12 backend=dx12";
        assert_eq!(load(d3d12, now, true), (Disabled { newly: true }, D3d12, 2));
        // The level is kept by confirmed starts.
        assert_eq!(load("ok 1.0 level=d3d12", now, true), (Gpu, D3d12, 0));
        // Disabled: kept for a week, then one retry (on D3D12 on Windows).
        let recent = format!("disabled 1.0 {}", now - 60);
        assert_eq!(
            load(&recent, now, true),
            (Disabled { newly: false }, D3d12, 0)
        );
        assert_eq!(load("disabled 1.0 1000", now, true), (Gpu, D3d12, 1));
        assert_eq!(load("disabled 1.0 1000", now, false), (Gpu, Any, 1));
        // Another build's status does not count.
        assert_eq!(load("pending 0.9 1 level=d3d12", now, true), (Gpu, Any, 0));
        assert_eq!(load("disabled 1.0+old 1000", now, true), (Gpu, Any, 0));
        // Files written by older versions still parse.
        assert_eq!(
            GuardState::parse("pending 1.0\n"),
            GuardState::Pending {
                version: "1.0",
                failures: 0,
                level: Any,
                backend: None,
            }
        );
        assert_eq!(load("pending 1.0 1", now, true), (NewlyD3d12, D3d12, 0));
        assert_eq!(
            GuardState::parse("ok 1.0"),
            GuardState::Ok {
                version: "1.0",
                level: Any
            }
        );
    }

    #[test]
    fn process_crash_guard_steps_down_while_running() {
        let dir = std::env::temp_dir().join(format!("rustomium-pguard-{}", std::process::id()));
        let file = dir.join("gpu-status.txt");
        let _ = std::fs::remove_dir_all(&dir);
        let read = || std::fs::read_to_string(&file).unwrap();
        let mut g = ProcessCrashGuard::load(file.clone(), "2.0", RenderPath::Auto);
        assert_eq!(g.path(), RenderPath::Auto);
        // A process that worked, then was killed: nothing changes.
        g.begin();
        g.using(wgpu::Backend::Dx12);
        assert!(g.pending());
        g.confirm();
        assert_eq!(read(), "ok 2.0\n");
        g.crashed();
        assert_eq!(g.path(), RenderPath::Auto);
        // Two processes in a row that die before confirming: the CPU (a
        // D3D12 adapter crashed, so the D3D12-only step is skipped).
        g.begin();
        g.using(wgpu::Backend::Dx12);
        g.crashed();
        assert_eq!(g.path(), RenderPath::Auto, "one crash is not enough");
        g.begin();
        g.using(wgpu::Backend::Dx12);
        g.crashed();
        assert_eq!(g.path(), RenderPath::Cpu);
        assert!(g.fell_back());
        assert!(read().starts_with("disabled 2.0 "));
        // A CPU process does not touch the file.
        g.begin();
        assert!(!g.pending());
        if cfg!(windows) && std::env::var_os("WGPU_BACKEND").is_none() {
            // Vulkan crashes step down to D3D12 first.
            std::fs::write(&file, "ok 3.0\n").unwrap();
            let mut g = ProcessCrashGuard::load(file.clone(), "3.0", RenderPath::Auto);
            for _ in 0..2 {
                g.begin();
                g.using(wgpu::Backend::Vulkan);
                g.crashed();
            }
            assert_eq!(g.path(), RenderPath::Auto);
            assert_eq!(g.backends(), Some(wgpu::Backends::DX12));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_guard_confirms_after_a_few_frames_and_seconds() {
        let (mut g, _) = CrashGuard::load(PathBuf::from("unused"), "1.0", "", 0, true);
        assert!(!g.due(1000), "not pending");
        g.pending = true;
        g.begun = Some(std::time::Instant::now());
        assert!(!g.due(1000), "too early");
        g.begun = std::time::Instant::now().checked_sub(GUARD_TIME);
        assert!(!g.due(GUARD_FRAMES - 1), "too few frames");
        assert!(g.due(GUARD_FRAMES));
    }
}
