//! The GPU process (`--process-type=gpu`, docs/design-gpu-process.md):
//! owns the wgpu device through a [`WindowRenderer`] (GPU, else CPU
//! presentation, device-loss recovery), decodes the browser's composited
//! display lists and presents them into child windows of its own that the
//! browser re-parents into its windows.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustomium_gfx::transfer::ListDecoder;
use rustomium_gfx::{
    GlSurface, Image, RenderPath, VideoFrame, VideoFrames, WindowRenderer, WindowSurface,
};
use rustomium_ipc::os::SharedMemory;
use rustomium_ipc::{Endpoint, Sender};

use super::protocol::{
    FrameData, FromGpu, GpuFrame, MAX_FRAME_BUFFER, MAX_SURFACE_SIDE, ToGpu, WireGlImage,
    backend_name,
};
use super::win::{ChildWindow, WindowThread};

/// One browser window's surface.
struct Surface {
    window: ChildWindow,
    /// Created once the browser attached the window.
    target: Option<WindowSurface>,
    decoder: ListDecoder,
    /// Where the browser writes frames (see [`ToGpu::FrameBuffer`]).
    buffer: Option<SharedMemory>,
}

impl Surface {
    /// The bytes of a frame.
    fn read(&self, data: FrameData) -> Result<Vec<u8>, String> {
        match data {
            FrameData::Inline(bytes) => Ok(bytes),
            FrameData::Shared { len } => {
                let buffer = self.buffer.as_ref().ok_or("no frame buffer")?;
                usize::try_from(len)
                    .ok()
                    .and_then(|len| buffer.read(0, len).ok())
                    .ok_or_else(|| "frame outside its buffer".to_owned())
            }
        }
    }
}

/// A WebGL image the browser sent: its pixels (premultiplied), as an
/// image for the CPU path, and as a texture for the GPU path.
struct GlImage {
    rgba: rustomium_gfx::RgbaImage,
    image: Image,
    /// Changes with every upload (the compositor redraws the surface).
    generation: u64,
    /// The texture and the generation of the device it lives on.
    texture: Option<(GlSurface, u64)>,
}

/// Video frames and WebGL images the browser sent, by key.
#[derive(Default)]
struct Media {
    frames: HashMap<u64, Arc<VideoFrame>>,
    gl: HashMap<u64, GlImage>,
}

impl VideoFrames for Media {
    fn frame(&self, player: u64) -> Option<Arc<VideoFrame>> {
        self.frames.get(&player).cloned()
    }

    fn gl_surface(&self, key: u64) -> Option<GlSurface> {
        self.gl
            .get(&key)
            .and_then(|g| g.texture.as_ref().map(|t| t.0.clone()))
    }

    fn image(&self, key: u64) -> Option<Image> {
        self.gl.get(&key).map(|g| g.image.clone())
    }
}

impl Media {
    /// Keeps only what `keys` name.
    fn retain(&mut self, keys: &HashSet<u64>) {
        self.frames.retain(|k, _| keys.contains(k));
        self.gl.retain(|k, _| keys.contains(k));
    }

    fn take_gl(&mut self, image: WireGlImage) {
        let rgba = rustomium_gfx::RgbaImage {
            width: image.width,
            height: image.height,
            data: image.rgba,
        };
        if rgba.data.len() as u64 != u64::from(rgba.width) * u64::from(rgba.height) * 4 {
            return;
        }
        let generation = self.gl.get(&image.key).map_or(1, |g| g.generation + 1);
        self.gl.insert(
            image.key,
            GlImage {
                image: Image::from_premultiplied_rgba(rgba.clone()),
                rgba,
                generation,
                texture: None,
            },
        );
    }

    /// Uploads new images, and again those of a replaced device.
    fn follow_device(&mut self, renderer: &WindowRenderer) {
        let Some((device, queue, _, current)) = renderer.shared_device() else {
            return;
        };
        for g in self.gl.values_mut() {
            if g.texture.as_ref().is_none_or(|t| t.1 != current) {
                g.generation += 1;
                g.texture = Some((upload(&device, &queue, &g.rgba, g.generation), current));
            }
        }
    }
}

/// A texture holding `rgba` (premultiplied), as a WebGL surface.
fn upload(
    device: &rustomium_gfx::wgpu::Device,
    queue: &rustomium_gfx::wgpu::Queue,
    rgba: &rustomium_gfx::RgbaImage,
    generation: u64,
) -> GlSurface {
    use rustomium_gfx::wgpu;
    let size = wgpu::Extent3d {
        width: rgba.width.max(1),
        height: rgba.height.max(1),
        depth_or_array_layers: 1,
    };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("rustomium WebGL image"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    if rgba.width > 0 && rgba.height > 0 {
        queue.write_texture(
            texture.as_image_copy(),
            &rgba.data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(rgba.width * 4),
                rows_per_image: Some(rgba.height),
            },
            size,
        );
    }
    GlSurface {
        texture,
        generation,
        width: rgba.width,
        height: rgba.height,
    }
}

/// The display clock: while the browser asks for it, a
/// [`FromGpu::BeginFrame`] per frame of the desktop compositor (which
/// composes once per display refresh).
#[derive(Default)]
struct Clock {
    on: Mutex<bool>,
    changed: Condvar,
}

/// Interval assumed when the compositor cannot tell (60 Hz).
const DEFAULT_INTERVAL: Duration = Duration::from_micros(16_667);

impl Clock {
    fn start(sender: Sender<FromGpu>) -> Arc<Clock> {
        let clock = Arc::new(Clock::default());
        let c = clock.clone();
        let spawned = std::thread::Builder::new()
            .name("rustomium-gpu-clock".into())
            .spawn(move || c.run(&sender));
        if let Err(e) = spawned {
            eprintln!("rustomium gpu process: no display clock: {e}");
        }
        clock
    }

    fn set(&self, on: bool) {
        *self.on.lock().unwrap_or_else(PoisonError::into_inner) = on;
        self.changed.notify_all();
    }

    fn run(&self, sender: &Sender<FromGpu>) {
        let mut interval = DEFAULT_INTERVAL;
        let mut last: Option<Instant> = None;
        loop {
            {
                let mut on = self.on.lock().unwrap_or_else(PoisonError::into_inner);
                if !*on {
                    last = None;
                }
                while !*on {
                    on = self
                        .changed
                        .wait(on)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            }
            let waited = super::win::wait_for_compositor();
            let mut now = Instant::now();
            let since = last.map(|l| now.duration_since(l));
            // No compositor, or one that does not block: sleep a frame.
            if !waited || since.is_some_and(|d| d < Duration::from_millis(2)) {
                std::thread::sleep(interval.saturating_sub(since.unwrap_or_default()));
                now = Instant::now();
            }
            if let Some(d) = last.map(|l| now.duration_since(l))
                && (Duration::from_millis(2)..=Duration::from_millis(100)).contains(&d)
            {
                // Smoothed: one late wake-up does not change the rate.
                interval = (interval * 7 + d) / 8;
            }
            last = Some(now);
            let tick = FromGpu::BeginFrame {
                interval_us: interval.as_micros() as u64,
            };
            if sender.send(tick).is_err() {
                return;
            }
        }
    }
}

/// The GPU process's entry point: serves the browser's link until it
/// closes.
pub(crate) fn gpu_process_main(endpoint: Endpoint<FromGpu, ToGpu>) {
    let Endpoint { sender, receiver } = endpoint;
    let clock = Clock::start(sender.clone());
    let windows = match WindowThread::start() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("rustomium gpu process: no window thread: {e}");
            return;
        }
    };
    let mut renderer: Option<WindowRenderer> = None;
    let mut surfaces: HashMap<u64, Surface> = HashMap::new();
    let mut media = Media::default();
    while let Ok(msg) = receiver.recv() {
        match msg {
            ToGpu::Init { path, d3d12_only } => {
                let path = RenderPath::parse(&path).unwrap_or_default();
                let backends = d3d12_only.then_some(rustomium_gfx::wgpu::Backends::DX12);
                renderer = Some(WindowRenderer::new(path).with_backends(backends));
            }
            ToGpu::CreateSurface { id, width, height } => {
                if surfaces.contains_key(&id)
                    || !(1..=MAX_SURFACE_SIDE).contains(&width)
                    || !(1..=MAX_SURFACE_SIDE).contains(&height)
                {
                    fail(&sender, id, "bad surface".into());
                    continue;
                }
                match windows.create(width, height) {
                    Ok(window) => {
                        surfaces.insert(
                            id,
                            Surface {
                                window,
                                target: None,
                                decoder: ListDecoder::new(),
                                buffer: None,
                            },
                        );
                        let _ = sender.send(FromGpu::SurfaceWindow {
                            id,
                            window: window.id(),
                        });
                    }
                    Err(e) => fail(&sender, id, format!("cannot create a window: {e}")),
                }
            }
            ToGpu::SurfaceAttached { id } => {
                let (Some(r), Some(s)) = (renderer.as_mut(), surfaces.get_mut(&id)) else {
                    continue;
                };
                if s.target.is_none() {
                    // The size comes with the first frame.
                    match r.create_surface(s.window, 1, 1) {
                        Ok(t) => {
                            for reason in t.fallback_reasons() {
                                eprintln!("rustomium gpu process: not using {reason}");
                            }
                            let _ = sender.send(FromGpu::Device {
                                backend: r.gpu_backend().map(backend_name),
                                description: t.description(),
                            });
                            s.target = Some(t);
                        }
                        Err(e) => fail(&sender, id, e.to_string()),
                    }
                }
            }
            ToGpu::FrameBuffer { id, buffer } => {
                let shm = SharedMemory::claim(buffer);
                let Some(s) = surfaces.get_mut(&id) else {
                    continue;
                };
                match shm {
                    Ok(shm) if shm.len() <= MAX_FRAME_BUFFER => s.buffer = Some(shm),
                    Ok(_) => fail(&sender, id, "frame buffer too large".into()),
                    Err(e) => fail(&sender, id, format!("cannot map the frame buffer: {e}")),
                }
            }
            ToGpu::Frame { id, data } => {
                let Some(r) = renderer.as_mut() else { continue };
                test_crash(r);
                let frame = surfaces
                    .get(&id)
                    .ok_or_else(|| "unknown surface".to_owned())
                    .and_then(|s| s.read(data))
                    .and_then(|bytes| {
                        rustomium_ipc::wire::decode::<GpuFrame>(&bytes)
                            .map_err(|e| format!("undecodable frame: {e}"))
                    })
                    .and_then(|f| {
                        if f.id == id {
                            Ok(f)
                        } else {
                            Err("frame of another surface".into())
                        }
                    });
                let result = frame.and_then(|f| present(r, &mut surfaces, &mut media, f, &sender));
                if let Err(e) = result {
                    fail(&sender, id, e);
                }
            }
            ToGpu::BeginFrames { on } => clock.set(on),
            ToGpu::DestroySurface { id } => {
                if let Some(s) = surfaces.remove(&id) {
                    drop(s.target);
                    windows.destroy(s.window);
                }
                if surfaces.is_empty() {
                    media = Media::default();
                }
            }
        }
    }
    for (_, s) in surfaces.drain() {
        drop(s.target);
        windows.destroy(s.window);
    }
}

/// Test knob `RUSTOMIUM_TEST_GPU_CRASH`: `gpu` makes the process exit
/// at its first frame unless it renders on the CPU (a driver crash),
/// `always` at its first frame in any case.
fn test_crash(renderer: &WindowRenderer) {
    let crash = match std::env::var("RUSTOMIUM_TEST_GPU_CRASH").as_deref() {
        Ok("always") => true,
        Ok("gpu") => renderer.path() != RenderPath::Cpu,
        _ => false,
    };
    if crash {
        eprintln!("rustomium gpu process: RUSTOMIUM_TEST_GPU_CRASH: exiting");
        std::process::exit(3);
    }
}

fn fail(sender: &Sender<FromGpu>, id: u64, error: String) {
    eprintln!("rustomium gpu process: surface {id}: {error}");
    let _ = sender.send(FromGpu::SurfaceFailed { id, error });
}

/// Decodes and presents one frame, then acknowledges it.
fn present(
    renderer: &mut WindowRenderer,
    surfaces: &mut HashMap<u64, Surface>,
    media: &mut Media,
    frame: GpuFrame,
    sender: &Sender<FromGpu>,
) -> Result<(), String> {
    let GpuFrame {
        id,
        seq,
        width,
        height,
        scale,
        background,
        list,
        fonts,
        players,
        videos,
        gl,
    } = frame;
    let surface = surfaces.get_mut(&id).ok_or("unknown surface")?;
    if !(1..=MAX_SURFACE_SIDE).contains(&width)
        || !(1..=MAX_SURFACE_SIDE).contains(&height)
        || !(scale.is_finite() && (0.1..=16.0).contains(&scale))
    {
        return Err("bad frame size".into());
    }
    for grant in fonts {
        if let Some((file, blob)) = rustomium_renderer::fonts::claim_file(grant) {
            rustomium_text::register_shared_system_font(file, blob);
        }
    }
    for v in videos {
        let key = v.key;
        match v.into_frame() {
            Ok(f) => {
                media.frames.insert(key, Arc::new(f));
            }
            Err(e) => eprintln!("rustomium gpu process: bad video frame: {e}"),
        }
    }
    for image in gl {
        media.take_gl(image);
    }
    for &p in &players {
        surface.decoder.allow_player(p);
    }
    let list = surface.decoder.decode(list).map_err(|e| e.to_string())?;
    if !surface.window.exists() {
        return Err("the window is gone".into());
    }
    let Some(target) = surface.target.as_mut() else {
        return Err("frame before the window was attached".into());
    };
    renderer.resize_surface(target, width, height);
    media.follow_device(renderer);
    if let Err(e) = renderer.render_with_videos(target, &list, scale, background, media) {
        eprintln!("rustomium gpu process: render error: {e}");
    }
    // With one window, what it no longer shows goes (with more, the
    // frames stay until the last window closes).
    if surfaces.len() == 1 {
        media.retain(&players.iter().copied().collect());
    }
    let target = surfaces
        .get(&id)
        .and_then(|s| s.target.as_ref())
        .ok_or("surface gone")?;
    let _ = sender.send(FromGpu::Presented {
        id,
        seq,
        gpu_frames: renderer.gpu_frames(),
        backend: renderer.gpu_backend().map(backend_name),
        description: target.description(),
        damage: target.damage_stats(),
    });
    Ok(())
}
