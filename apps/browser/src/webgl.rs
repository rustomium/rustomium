//! WebGL in the browser process (`docs/design-webgl.md`, D-27): one GL
//! service thread per renderer link, on the compositor's wgpu device, and
//! the surfaces it presents for the compositor.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError};

use rustomium_gfx::GlSurface;
use rustomium_renderer::RendererHandle;
use rustomium_renderer::protocol::ToRenderer;
use rustomium_webgl::protocol::{FromGl, ToGl};
use rustomium_webgl_gpu::{Gpu, SurfaceStore};

static GPU: Mutex<Option<Gpu>> = Mutex::new(None);
static SURFACES: OnceLock<SurfaceStore> = OnceLock::new();
/// Last generation the compositor drew per surface.
static SEEN: Mutex<Option<HashMap<u64, u64>>> = Mutex::new(None);

fn surfaces() -> &'static SurfaceStore {
    SURFACES.get_or_init(SurfaceStore::default)
}

static GENERATION: Mutex<Option<u64>> = Mutex::new(None);

/// The window renderer's GPU device is being created on another thread
/// (`WindowRenderer::prepare_gpu`): WebGL connections wait for it.
static PREPARING: Mutex<bool> = Mutex::new(false);
static PREPARED: std::sync::Condvar = std::sync::Condvar::new();

/// The window renderer is preparing its GPU device.
pub(crate) fn expect_gpu() {
    *PREPARING.lock().unwrap_or_else(PoisonError::into_inner) = true;
}

/// The device being prepared is ready (`None`: it failed). Called on the
/// thread that created it, so a WebGL connection waiting on the UI thread
/// does not depend on the UI thread.
pub(crate) fn prepared_gpu(device: Option<rustomium_gfx::SharedDevice>) {
    if let Some((device, queue, lost, generation)) = device {
        *GENERATION.lock().unwrap_or_else(PoisonError::into_inner) = Some(generation);
        *GPU.lock().unwrap_or_else(PoisonError::into_inner) = Some(Gpu {
            device,
            queue,
            lost,
        });
    }
    *PREPARING.lock().unwrap_or_else(PoisonError::into_inner) = false;
    PREPARED.notify_all();
}

/// Waits (a few seconds at most) for a GPU device being prepared.
fn wait_for_prepared_gpu() {
    let preparing = PREPARING.lock().unwrap_or_else(PoisonError::into_inner);
    let _ = PREPARED
        .wait_timeout_while(preparing, std::time::Duration::from_secs(10), |p| *p)
        .unwrap_or_else(PoisonError::into_inner);
}

/// Follows the window renderer's GPU device (`None` on the CPU path:
/// WebGL is then unavailable). Cheap; call after renders.
pub(crate) fn sync_gpu(renderer: &rustomium_gfx::WindowRenderer) {
    // `prepared_gpu` publishes the device being prepared.
    if renderer.gpu_pending() {
        return;
    }
    let dev = renderer.shared_device();
    let generation = dev.as_ref().map(|d| d.3);
    let mut seen = GENERATION.lock().unwrap_or_else(PoisonError::into_inner);
    if *seen == generation && generation.is_some() {
        return;
    }
    *seen = generation;
    *GPU.lock().unwrap_or_else(PoisonError::into_inner) = dev.map(|(device, queue, lost, _)| Gpu {
        device,
        queue,
        lost,
    });
}

/// Whether this browser has no window (headless and screenshot modes):
/// WebGL then draws on a device of its own ([`Gpu::headless`]).
static HEADLESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The headless device was tried (once: a failure is not retried).
static HEADLESS_TRIED: OnceLock<()> = OnceLock::new();

/// Gives WebGL a device of its own, created on first use (browsers
/// without a window: there is no compositor device to share).
pub(crate) fn use_headless_device() {
    HEADLESS.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn ensure_headless_device() {
    if !HEADLESS.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    HEADLESS_TRIED.get_or_init(|| match Gpu::headless() {
        Ok((gpu, info)) => {
            if std::env::var_os("RUSTOMIUM_WEBGL_LOG").is_some() {
                eprintln!("rustomium: WebGL on {info}");
            }
            *GPU.lock().unwrap_or_else(PoisonError::into_inner) = Some(gpu);
        }
        Err(e) => eprintln!("rustomium: no GPU adapter for WebGL: {e}"),
    });
}

/// Answers `FromRenderer::WebGlConnect`: starts the renderer's GL service
/// and hands it the link (`None` when WebGL is unavailable).
pub(crate) fn connect(renderer: &RendererHandle) {
    let reply = start(renderer)
        .map_err(|e| eprintln!("rustomium: WebGL unavailable: {e}"))
        .ok();
    renderer.send(ToRenderer::WebGlLink(reply));
}

fn start(renderer: &RendererHandle) -> Result<rustomium_ipc::os::TransferToken, String> {
    ensure_headless_device();
    wait_for_prepared_gpu();
    let gpu = GPU
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .ok_or("no GPU device")?;
    if gpu.lost.load(std::sync::atomic::Ordering::Acquire) {
        return Err("the GPU device was lost".into());
    }
    let transferer = renderer.transferer().clone();
    let err = |e: std::io::Error| e.to_string();
    let (service_end, renderer_end) = if transferer.is_os() {
        rustomium_ipc::os::os_link().map_err(err)?
    } else {
        rustomium_ipc::os::local_link()
    };
    let endpoint = service_end.into_endpoint::<FromGl, ToGl>().map_err(err)?;
    let token = transferer.link(renderer_end).map_err(err)?;
    let owner = renderer.id();
    let players = renderer.video_players();
    std::thread::Builder::new()
        .name("rustomium-gl".into())
        .spawn(move || {
            let rustomium_ipc::Endpoint { sender, receiver } = endpoint;
            // Surface keys become valid video keys of this renderer's
            // display lists (`ListDecoder` checks them out of process).
            rustomium_webgl_gpu::run_with(
                gpu,
                surfaces().clone(),
                owner,
                receiver,
                sender,
                |key| players.allow(key),
                || {},
            );
        })
        .map_err(|e| e.to_string())?;
    Ok(token)
}

/// Whether `key` is a surface of `renderer` (display-list validation).
pub(crate) fn owned_by(key: u64, renderer: u64) -> bool {
    surfaces().owned_by(key, renderer)
}

/// The compositor's view of surface `key`.
pub(crate) fn surface(key: u64) -> Option<GlSurface> {
    let s = surfaces().get(key)?;
    Some(GlSurface {
        texture: s.texture,
        generation: s.generation,
        width: s.width,
        height: s.height,
    })
}

/// The WebGL surfaces `list` shows, read back from the GPU for a CPU
/// render (screenshots: the CPU renderer cannot sample their textures).
/// Surfaces that are gone or fail to read are left out (they draw
/// nothing, as before).
pub(crate) fn read_back(list: &rustomium_gfx::DisplayList) -> HashMap<u64, rustomium_gfx::Image> {
    let mut out = HashMap::new();
    let keys: Vec<u64> = list
        .video_players()
        .into_iter()
        .filter(|k| k & rustomium_gfx::GL_SURFACE_BIT != 0)
        .collect();
    if keys.is_empty() {
        return out;
    }
    let Some(gpu) = GPU.lock().unwrap_or_else(PoisonError::into_inner).clone() else {
        return out;
    };
    for key in keys {
        let Some(s) = surfaces().get(key) else {
            continue;
        };
        match s.read(&gpu) {
            Ok(data) => {
                let image = rustomium_gfx::RgbaImage {
                    width: s.width,
                    height: s.height,
                    data,
                };
                out.insert(key, rustomium_gfx::Image::from_premultiplied_rgba(image));
            }
            Err(e) => eprintln!("rustomium: cannot read WebGL surface {key}: {e}"),
        }
    }
    out
}

/// The generation of surface `key` (it changes with every present).
pub(crate) fn surface_generation(key: u64) -> Option<u64> {
    surfaces().get(key).map(|s| s.generation)
}

/// Surface `key` read back: its size and premultiplied RGBA pixels (the
/// GPU process draws them while WebGL stays in the browser,
/// docs/design-gpu-process.md §8).
pub(crate) fn read_surface(key: u64) -> Option<(u32, u32, Vec<u8>)> {
    let s = surfaces().get(key)?;
    let gpu = GPU.lock().unwrap_or_else(PoisonError::into_inner).clone()?;
    match s.read(&gpu) {
        Ok(data) => Some((s.width, s.height, data)),
        Err(e) => {
            eprintln!("rustomium: cannot read WebGL surface {key}: {e}");
            None
        }
    }
}

/// Whether surface `key` presented since the compositor last drew it.
pub(crate) fn changed(key: u64) -> bool {
    let Some(s) = surfaces().get(key) else {
        return false;
    };
    let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
    let map = seen.get_or_insert_with(HashMap::new);
    if map.len() > 4096 {
        map.clear();
    }
    map.insert(key, s.generation) != Some(s.generation)
}

/// Drops the surfaces of an exited renderer.
pub(crate) fn renderer_gone(renderer: u64) {
    surfaces().remove_owner(renderer);
}
