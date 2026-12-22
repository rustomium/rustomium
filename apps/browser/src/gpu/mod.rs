//! The GPU process (docs/design-gpu-process.md, stages 1 and 2): the browser's
//! side ([`GpuHost`], one per browser; [`RemoteSurface`], one per window)
//! and the process itself (`service`, Windows only).
//!
//! Off by default: `--gpu-process` or `RUSTOMIUM_GPU_PROCESS=1` turns it
//! on (Windows, multi-process mode), `--in-process-gpu` or
//! `RUSTOMIUM_GPU_PROCESS=0` keeps the window renderer in the browser.
//!
//! The browser paints each window's composited display list as before
//! (`BrowserShell::paint`: UI, page, compositor scroll offsets) and sends
//! it, encoded like renderer frames, to the GPU process, which presents it
//! into a child window of its own that the browser re-parents into the
//! browser window. Frames go through a shared buffer per window, one at a
//! time; while windows animate or play video the GPU process paces them
//! with its display clock ([`GpuEvent::BeginFrame`]: one frame per
//! display frame). A GPU process that
//! dies is started again and every window gets a new child window and a
//! full frame; the browser-side crash guard ([`ProcessCrashGuard`]) steps
//! down after repeated crashes, and after [`MAX_RESTARTS`] the browser
//! gives up and presents on the CPU itself.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustomium_gfx::transfer::ListEncoder;
use rustomium_gfx::{
    Color, DisplayList, GL_SURFACE_BIT, ProcessCrashGuard, RenderPath, VideoFrames,
};
use rustomium_ipc::os::{SharedMemory, Transferer};
use rustomium_ipc::{Killer, Sender};
use rustomium_renderer::Waker;

pub(crate) mod protocol;
#[cfg(windows)]
mod service;
#[cfg(windows)]
mod win;

#[cfg(windows)]
pub(crate) use service::gpu_process_main;
#[cfg(windows)]
pub(crate) use win::window_of;

use protocol::{
    FrameData, FromGpu, GpuFrame, MAX_FRAME_BUFFER, MIN_FRAME_BUFFER, ToGpu, WireGlImage,
    WireVideoFrame, backend_of,
};

/// GPU process restarts allowed within [`RESTART_WINDOW`] before the
/// browser presents on the CPU itself.
pub(crate) const MAX_RESTARTS: usize = 6;
/// See [`MAX_RESTARTS`].
const RESTART_WINDOW: Duration = Duration::from_secs(120);
/// A frame unacknowledged for this long means the GPU process hangs: it
/// is killed and started again.
pub(crate) const HANG_TIMEOUT: Duration = Duration::from_secs(10);

/// A window that sent a frame while the GPU process paces frames waits
/// for the next [`FromGpu::BeginFrame`] before it sends another, but not
/// longer than this (a clock that stopped does not freeze windows).
const TICK_TIMEOUT: Duration = Duration::from_millis(100);
/// [`FromGpu::BeginFrame`]s without work before the browser turns them
/// off.
const IDLE_TICKS: u32 = 4;

/// The environment variable that turns the GPU process on (`1`) or off
/// (`0`).
pub(crate) const ENV: &str = "RUSTOMIUM_GPU_PROCESS";

/// Whether windows are drawn in a GPU process when nothing says
/// otherwise.
pub(crate) const DEFAULT: bool = false;

/// Whether to use a GPU process: `flag` from the command line
/// (`--gpu-process` / `--in-process-gpu`), else [`ENV`], else the
/// profile's preference `pref` (Settings → Graphics), else [`DEFAULT`].
pub(crate) fn wanted(flag: Option<bool>, pref: Option<bool>) -> bool {
    flag.or(env_choice()).or(pref).unwrap_or(DEFAULT)
}

/// [`ENV`]'s choice, if it makes one.
fn env_choice() -> Option<bool> {
    std::env::var(ENV).ok().and_then(|v| match v.trim() {
        "1" | "on" | "true" | "yes" => Some(true),
        "0" | "off" | "false" | "no" => Some(false),
        _ => None,
    })
}

/// Whether this run started with a GPU process, and whether the command
/// line or [`ENV`] chose that rather than the preference.
static STARTED: Mutex<(bool, bool)> = Mutex::new((false, false));

/// Records how this run draws its windows (at startup); `flag` is the
/// command line's choice.
pub(crate) fn set_started(in_use: bool, flag: Option<bool>) {
    *STARTED.lock().unwrap_or_else(PoisonError::into_inner) =
        (in_use, flag.or(env_choice()).is_some());
}

/// Whether this run started with a GPU process (Settings → Graphics
/// shows a restart note while the preference says otherwise).
pub(crate) fn in_use() -> bool {
    STARTED.lock().unwrap_or_else(PoisonError::into_inner).0
}

/// What this run does, for Settings → Graphics.
static STATUS: Mutex<String> = Mutex::new(String::new());

/// One sentence on how windows are drawn in this run (Settings shows
/// it after "Currently: ").
pub(crate) fn status() -> String {
    let mut s = STATUS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if s.is_empty() {
        s = "the browser draws its windows itself.".to_owned();
    }
    if STARTED.lock().unwrap_or_else(PoisonError::into_inner).1 {
        s.push_str(" The command line chose this for this run.");
    }
    s
}

fn set_status(s: String) {
    *STATUS.lock().unwrap_or_else(PoisonError::into_inner) = s;
}

/// Whether this platform can present from a GPU process (Windows only in
/// stage 1, docs/design-gpu-process.md §5).
pub(crate) fn supported() -> bool {
    cfg!(windows)
}

/// The value of `RUSTOMIUM_GPU` that means `path`.
fn path_name(path: RenderPath) -> &'static str {
    match path {
        RenderPath::Auto => "auto",
        RenderPath::Hardware => "gpu",
        RenderPath::Software => "warp",
        RenderPath::Cpu => "cpu",
    }
}

/// The running GPU process.
struct Child {
    sender: Sender<ToGpu>,
    transferer: Transferer,
    killer: Killer,
    pid: Option<u32>,
    inbox: Arc<Mutex<VecDeque<FromGpu>>>,
    dead: Arc<AtomicBool>,
    /// Increments with every process: surfaces of an older one start over.
    generation: u64,
    /// GPU frames it reported.
    gpu_frames: u64,
    backend: Option<String>,
    description: String,
    /// Keeps the process handle (the endpoint's receiver moved to the
    /// pump thread).
    _process: rustomium_ipc::ChildProcess<ToGpu, FromGpu>,
}

impl Child {
    /// The process renders with `backend` (`description`).
    fn device(
        &mut self,
        guard: &mut Option<ProcessCrashGuard>,
        backend: Option<String>,
        description: String,
    ) {
        if backend != self.backend {
            if let (Some(g), Some(b)) = (guard, backend.as_deref().and_then(backend_of)) {
                g.using(b);
            }
            self.backend = backend;
        }
        if self.description != description {
            eprintln!("rustomium: GPU process presents with {description}");
            self.description = description;
        }
    }
}

/// What [`GpuHost::poll`] reports to the windows.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum GpuEvent {
    /// The GPU process made a window for surface `id`.
    Window { id: u64, window: u64 },
    /// Frame `seq` of surface `id` was presented; what the surface's
    /// frames changed and drew so far.
    Presented {
        id: u64,
        seq: u64,
        damage: rustomium_gfx::DamageStats,
    },
    /// Surface `id` failed (its window gets a new surface).
    Failed { id: u64 },
    /// The display starts a new frame (see [`FromGpu::BeginFrame`]).
    BeginFrame,
    /// A new GPU process runs: every surface starts over.
    Restarted,
    /// No more GPU processes: windows present on the CPU themselves.
    GaveUp,
}

/// The browser's side of the GPU process.
pub(crate) struct GpuHost {
    child: Option<Child>,
    guard: Option<ProcessCrashGuard>,
    /// The path asked for, when there is no crash guard.
    path: RenderPath,
    waker: Waker,
    restarts: VecDeque<Instant>,
    /// Restarts so far (for `state`).
    pub(crate) restart_count: u64,
    /// Frames sent through frame buffers and in messages (for `state`).
    pub(crate) shared_frames: u64,
    pub(crate) inline_frames: u64,
    /// The GPU process sends [`FromGpu::BeginFrame`]s.
    ticks_on: bool,
    /// The windows want them (animations, videos, frames waiting).
    ticks_wanted: bool,
    /// Ticks received since the windows last wanted them.
    idle_ticks: u32,
    /// Ticks received (for `state`).
    pub(crate) begin_frames: u64,
    /// The display's frame interval (from the ticks; 60 Hz until then).
    interval: Duration,
    given_up: bool,
    generation: u64,
    next_surface: u64,
    /// Surfaces of the current process (ids), for validation.
    live: HashSet<u64>,
    /// The current process's sender, shared with surfaces (which send
    /// `DestroySurface` when their window closes).
    sender_cell: Arc<Mutex<Option<Sender<ToGpu>>>>,
}

impl std::fmt::Debug for GpuHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuHost")
            .field("pid", &self.pid())
            .field("restarts", &self.restart_count)
            .field("given_up", &self.given_up)
            .finish_non_exhaustive()
    }
}

impl GpuHost {
    /// Starts the GPU process (`None` if it cannot start: the caller
    /// presents in-process). `guard` is the crash guard (see
    /// [`ProcessCrashGuard`]), `path` the path asked for.
    pub(crate) fn start(
        path: RenderPath,
        guard: Option<ProcessCrashGuard>,
        waker: Waker,
    ) -> Option<GpuHost> {
        let mut host = GpuHost {
            child: None,
            guard,
            path,
            waker,
            restarts: VecDeque::new(),
            restart_count: 0,
            shared_frames: 0,
            inline_frames: 0,
            ticks_on: false,
            ticks_wanted: false,
            idle_ticks: 0,
            begin_frames: 0,
            interval: Duration::from_micros(16_667),
            given_up: false,
            generation: 0,
            next_surface: 0,
            live: HashSet::new(),
            sender_cell: Arc::default(),
        };
        match host.launch() {
            Ok(()) => {
                host.publish();
                Some(host)
            }
            Err(e) => {
                eprintln!(
                    "rustomium: cannot start the GPU process ({e}); rendering in the browser"
                );
                None
            }
        }
    }

    /// The path the GPU process uses.
    fn current_path(&self) -> RenderPath {
        self.guard
            .as_ref()
            .map_or(self.path, ProcessCrashGuard::path)
    }

    fn launch(&mut self) -> Result<(), String> {
        let path = self.current_path();
        let d3d12_only = self
            .guard
            .as_ref()
            .and_then(ProcessCrashGuard::backends)
            .is_some_and(|b| b == rustomium_gfx::wgpu::Backends::DX12);
        if let Some(g) = &mut self.guard {
            g.begin();
        }
        let mut process = crate::process::launch_gpu().map_err(|e| e.to_string())?;
        let (_, dummy) = rustomium_ipc::channel(rustomium_ipc::Transport::InProcess);
        let receiver = std::mem::replace(&mut process.endpoint.receiver, dummy);
        let inbox: Arc<Mutex<VecDeque<FromGpu>>> = Arc::default();
        let dead = Arc::new(AtomicBool::new(false));
        {
            let (inbox, dead, waker) = (inbox.clone(), dead.clone(), self.waker.clone());
            std::thread::Builder::new()
                .name("rustomium-gpu-host".into())
                .spawn(move || {
                    while let Ok(msg) = receiver.recv() {
                        inbox
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push_back(msg);
                        waker();
                    }
                    dead.store(true, Ordering::Release);
                    waker();
                })
                .map_err(|e| e.to_string())?;
        }
        let sender = process.endpoint.sender.clone();
        sender
            .send(ToGpu::Init {
                path: path_name(path).to_owned(),
                d3d12_only,
            })
            .map_err(|e| e.to_string())?;
        self.generation += 1;
        self.live.clear();
        self.ticks_on = false;
        *self
            .sender_cell
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(sender.clone());
        eprintln!(
            "rustomium: GPU process {} started ({})",
            process
                .pid()
                .map_or_else(|| "?".to_owned(), |p| p.to_string()),
            path_name(path)
        );
        self.child = Some(Child {
            sender,
            transferer: process.transferer().clone(),
            killer: process.killer(),
            pid: process.pid(),
            inbox,
            dead,
            generation: self.generation,
            gpu_frames: 0,
            backend: None,
            description: String::new(),
            _process: process,
        });
        Ok(())
    }

    /// Updates [`status`].
    fn publish(&self) {
        let restarts = match self.restart_count {
            0 => String::new(),
            1 => " It was restarted once.".to_owned(),
            n => format!(" It was restarted {n} times."),
        };
        set_status(if self.given_up {
            format!(
                "the browser draws its windows itself on the CPU, because the GPU \
                 process kept exiting.{restarts}"
            )
        } else {
            match &self.child {
                Some(c) if !c.description.is_empty() => format!(
                    "a GPU process{} draws the windows ({}).{restarts}",
                    c.pid.map(|p| format!(" (pid {p})")).unwrap_or_default(),
                    c.description
                ),
                _ => format!("a GPU process draws the windows.{restarts}"),
            }
        });
    }

    /// The GPU process's pid (`None` while there is none).
    pub(crate) fn pid(&self) -> Option<u32> {
        self.child.as_ref().and_then(|c| c.pid)
    }

    /// Whether the browser gave up on GPU processes.
    pub(crate) fn given_up(&self) -> bool {
        self.given_up
    }

    /// The current presentation path's description (for `state`).
    pub(crate) fn description(&self) -> &str {
        self.child.as_ref().map_or("", |c| c.description.as_str())
    }

    /// The display's frame interval.
    pub(crate) fn frame_interval(&self) -> Duration {
        self.interval
    }

    /// Whether frames are paced by the GPU process's display clock.
    pub(crate) fn pacing(&self) -> bool {
        self.ticks_on
    }

    /// Whether some window has work for the next display frame
    /// (animations, videos, a frame waiting): the GPU process sends
    /// [`FromGpu::BeginFrame`]s while one has, and a few more after.
    pub(crate) fn want_begin_frames(&mut self, want: bool) {
        self.ticks_wanted = want;
        if !want {
            return;
        }
        self.idle_ticks = 0;
        if !self.ticks_on
            && let Some(c) = &self.child
            && c.sender.send(ToGpu::BeginFrames { on: true }).is_ok()
        {
            self.ticks_on = true;
        }
    }

    /// A tick arrived: after [`IDLE_TICKS`] unwanted ones they stop.
    fn ticked(&mut self, interval_us: u64) {
        self.begin_frames += 1;
        self.interval = Duration::from_micros(interval_us.clamp(2_000, 100_000));
        if self.ticks_wanted {
            return;
        }
        self.idle_ticks += 1;
        if self.ticks_on && self.idle_ticks >= IDLE_TICKS {
            if let Some(c) = &self.child {
                let _ = c.sender.send(ToGpu::BeginFrames { on: false });
            }
            self.ticks_on = false;
        }
    }

    /// Kills a GPU process that stopped answering (see [`HANG_TIMEOUT`]).
    pub(crate) fn kill_hung(&mut self) {
        if let Some(c) = &self.child {
            eprintln!("rustomium: the GPU process does not answer; restarting it");
            c.killer.kill();
        }
    }

    /// A surface for a new window (`parent`: its native handle; size in
    /// device pixels).
    pub(crate) fn create_surface(
        &mut self,
        parent: isize,
        width: u32,
        height: u32,
    ) -> RemoteSurface {
        self.next_surface += 1;
        let mut s = RemoteSurface {
            id: self.next_surface,
            parent,
            size: (width.max(1), height.max(1)),
            window: None,
            attached: false,
            generation: 0,
            encoder: ListEncoder::new(),
            seq: 0,
            in_flight: None,
            dirty: true,
            videos: HashMap::new(),
            gl: HashMap::new(),
            buffer: None,
            paced: None,
            last_sent: None,
            cell: self.sender_cell.clone(),
            presented: 0,
            damage: Default::default(),
        };
        self.open(&mut s);
        s
    }

    /// Asks the current process for `surface`'s window.
    fn open(&mut self, s: &mut RemoteSurface) {
        let Some(child) = &self.child else { return };
        s.window = None;
        s.attached = false;
        s.generation = child.generation;
        s.encoder = ListEncoder::new();
        s.in_flight = None;
        s.dirty = true;
        s.videos.clear();
        s.gl.clear();
        s.buffer = None;
        s.paced = None;
        self.live.insert(s.id);
        let _ = child.sender.send(ToGpu::CreateSurface {
            id: s.id,
            width: s.size.0,
            height: s.size.1,
        });
    }

    /// Gives `surface` a window in the current process if it has none
    /// there (after a restart or a failure).
    pub(crate) fn reopen(&mut self, s: &mut RemoteSurface) {
        let current = self.child.as_ref().map(|c| c.generation);
        if current.is_some() && (current != Some(s.generation) || s.window.is_none()) {
            self.open(s);
        }
    }

    /// Handles what the GPU process sent, restarts a dead one; returns
    /// the events for the windows.
    pub(crate) fn poll(&mut self) -> Vec<GpuEvent> {
        let mut out = Vec::new();
        let Some(child) = &mut self.child else {
            return out;
        };
        let messages: Vec<FromGpu> = child
            .inbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect();
        let mut violation = false;
        let mut tick = None;
        for msg in messages {
            if !msg.valid(|id| self.live.contains(&id)) {
                violation = true;
                break;
            }
            match msg {
                FromGpu::SurfaceWindow { id, window } => out.push(GpuEvent::Window { id, window }),
                // Ticks that queued up while the browser was busy count once.
                FromGpu::BeginFrame { interval_us } => tick = Some(interval_us),
                FromGpu::SurfaceFailed { id, error } => {
                    eprintln!("rustomium: GPU process: surface {id}: {error}");
                    self.live.remove(&id);
                    out.push(GpuEvent::Failed { id });
                }
                FromGpu::Device {
                    backend,
                    description,
                } => child.device(&mut self.guard, backend, description),
                FromGpu::Presented {
                    id,
                    seq,
                    gpu_frames,
                    backend,
                    description,
                    damage,
                } => {
                    child.gpu_frames = gpu_frames;
                    child.device(&mut self.guard, backend, description);
                    if let Some(g) = &mut self.guard
                        && g.due(gpu_frames)
                    {
                        g.confirm();
                    }
                    out.push(GpuEvent::Presented { id, seq, damage });
                }
            }
        }
        if violation {
            eprintln!("rustomium: the GPU process sent an invalid message; restarting it");
            child.killer.kill();
            child.dead.store(true, Ordering::Release);
        }
        if child.dead.load(Ordering::Acquire) {
            out.retain(|e| !matches!(e, GpuEvent::Presented { .. } | GpuEvent::Window { .. }));
            out.push(self.restart());
        } else if let Some(interval_us) = tick {
            self.ticked(interval_us);
            out.push(GpuEvent::BeginFrame);
        }
        if out.iter().any(|e| !matches!(e, GpuEvent::BeginFrame)) {
            self.publish();
        }
        out
    }

    /// The GPU process died: start another one, or give up.
    fn restart(&mut self) -> GpuEvent {
        let old = self.child.take();
        *self
            .sender_cell
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        let pid = old.as_ref().and_then(|c| c.pid);
        if let Some(c) = &old {
            c.killer.kill();
        }
        if let Some(g) = &mut self.guard {
            // Confirmed processes leave `ok`: this changes nothing then.
            g.crashed();
        }
        let now = Instant::now();
        while self
            .restarts
            .front()
            .is_some_and(|t| now.duration_since(*t) > RESTART_WINDOW)
        {
            self.restarts.pop_front();
        }
        if self.restarts.len() >= MAX_RESTARTS {
            eprintln!(
                "rustomium: the GPU process exited {MAX_RESTARTS} times in {} s; rendering on the CPU in the browser",
                RESTART_WINDOW.as_secs()
            );
            self.given_up = true;
            return GpuEvent::GaveUp;
        }
        self.restarts.push_back(now);
        self.restart_count += 1;
        eprintln!(
            "rustomium: the GPU process{} exited; starting another one ({})",
            pid.map(|p| format!(" {p}")).unwrap_or_default(),
            path_name(self.current_path())
        );
        match self.launch() {
            Ok(()) => GpuEvent::Restarted,
            Err(e) => {
                eprintln!(
                    "rustomium: cannot start the GPU process ({e}); rendering on the CPU in the browser"
                );
                self.given_up = true;
                GpuEvent::GaveUp
            }
        }
    }

    /// Sends `list` as the next frame of `surface` if it can take one
    /// (else it stays dirty and is drawn when the GPU process caught up).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn send_frame(
        &mut self,
        surface: &mut RemoteSurface,
        list: &std::sync::Arc<DisplayList>,
        scale: f32,
        background: Color,
        size: (u32, u32),
        videos: &dyn VideoFrames,
    ) {
        let Some(child) = &self.child else { return };
        if !surface.ready() || surface.generation != child.generation {
            surface.dirty = true;
            return;
        }
        surface.resize(size);
        let span = rustomium_base::trace::span(
            rustomium_base::trace::Category::Gpu,
            "Encode for GPU process",
        );
        let wire = surface.encoder.encode_shared(list);
        let fonts = wire
            .system_files
            .iter()
            .filter_map(|f| rustomium_renderer::fonts::grant_file(f.file, &child.transferer))
            .collect();
        let players = list.video_players();
        let mut new_videos = Vec::new();
        let mut gl = Vec::new();
        for &key in &players {
            if key & GL_SURFACE_BIT != 0 {
                let Some(generation) = crate::webgl::surface_generation(key) else {
                    continue;
                };
                if surface.gl.get(&key) != Some(&generation)
                    && let Some((width, height, rgba)) = crate::webgl::read_surface(key)
                {
                    surface.gl.insert(key, generation);
                    gl.push(WireGlImage {
                        key,
                        generation,
                        width,
                        height,
                        rgba,
                    });
                }
            } else if let Some(frame) = videos.frame(key)
                && surface.videos.get(&key) != Some(&frame.id())
            {
                surface.videos.insert(key, frame.id());
                new_videos.push(WireVideoFrame::new(key, &frame));
            }
        }
        surface.videos.retain(|k, _| players.contains(k));
        surface.gl.retain(|k, _| players.contains(k));
        drop(span);
        surface.seq += 1;
        let frame = GpuFrame {
            id: surface.id,
            seq: surface.seq,
            width: surface.size.0,
            height: surface.size.1,
            scale,
            background,
            list: wire,
            fonts,
            players,
            videos: new_videos,
            gl,
        };
        let bytes = match rustomium_ipc::wire::encode_sized(
            &frame,
            frame.list.resource_bytes() + 64 * 1024,
        ) {
            Ok(b) => b,
            Err(e) => {
                // Too large for any buffer: the resources start over.
                eprintln!("rustomium: cannot send a frame to the GPU process: {e}");
                surface.encoder = ListEncoder::new();
                surface.videos.clear();
                surface.gl.clear();
                return;
            }
        };
        let data = match surface.buffer_for(bytes.len(), child) {
            Some(buffer) if buffer.write(0, &bytes).is_ok() => FrameData::Shared {
                len: bytes.len() as u64,
            },
            _ => FrameData::Inline(bytes),
        };
        let shared = matches!(data, FrameData::Shared { .. });
        let message = ToGpu::Frame {
            id: surface.id,
            data,
        };
        if child.sender.send(message).is_ok() {
            surface.paced = self.ticks_on.then(|| Instant::now() + TICK_TIMEOUT);
            let now = Instant::now();
            surface.last_sent = Some((surface.last_sent.map(|(_, last)| last), now));
            if shared {
                self.shared_frames += 1;
            } else {
                self.inline_frames += 1;
            }
            surface.in_flight = Some((surface.seq, Instant::now()));
            surface.dirty = false;
        }
    }

    /// Tells the GPU process that the browser attached `surface`'s window.
    fn attached(&self, surface: &RemoteSurface) {
        if let Some(c) = &self.child {
            let _ = c.sender.send(ToGpu::SurfaceAttached { id: surface.id });
        }
    }

    /// The GPU process's window for `surface` arrived: re-parent it into
    /// the browser window (`pid` checks it belongs to the GPU process).
    pub(crate) fn adopt(&mut self, surface: &mut RemoteSurface, window: u64) {
        let Some(pid) = self.pid() else { return };
        #[cfg(windows)]
        let result = win::adopt(window, pid, surface.parent, surface.size.0, surface.size.1);
        #[cfg(not(windows))]
        let result: std::io::Result<()> = {
            let _ = (pid, window);
            Err(std::io::Error::other("unsupported"))
        };
        match result {
            Ok(()) => {
                surface.window = Some(window);
                surface.attached = true;
                surface.dirty = true;
                self.attached(surface);
            }
            Err(e) => {
                eprintln!("rustomium: cannot attach the GPU process's window: {e}; restarting it");
                self.kill_hung();
            }
        }
    }

    /// The browser is closing normally: a GPU process that is still
    /// running worked.
    pub(crate) fn shutdown(&mut self) {
        if let (Some(g), Some(c)) = (&mut self.guard, &self.child)
            && !c.dead.load(Ordering::Acquire)
        {
            g.confirm();
        }
    }
}

/// A window's surface in the GPU process.
pub(crate) struct RemoteSurface {
    id: u64,
    /// The browser window's native handle (read where the child window is
    /// re-parented, on Windows).
    #[cfg_attr(not(windows), allow(dead_code))]
    parent: isize,
    /// Device pixels.
    size: (u32, u32),
    /// The GPU process's child window, once it sent it.
    window: Option<u64>,
    attached: bool,
    /// The GPU process generation the window belongs to.
    generation: u64,
    encoder: ListEncoder,
    seq: u64,
    /// The frame sent and not yet presented, and when it was sent.
    in_flight: Option<(u64, Instant)>,
    /// A frame should be sent when possible.
    dirty: bool,
    /// Video frame ids sent, by key.
    videos: HashMap<u64, u64>,
    /// WebGL surface generations sent, by key.
    gl: HashMap<u64, u64>,
    /// The frame buffer the GPU process has (see [`ToGpu::FrameBuffer`]).
    buffer: Option<SharedMemory>,
    /// A frame went out in this display frame: the next waits for the
    /// next [`GpuEvent::BeginFrame`] or this deadline.
    paced: Option<Instant>,
    /// When the frame before the last and the last went out.
    last_sent: Option<(Option<Instant>, Instant)>,
    cell: Arc<Mutex<Option<Sender<ToGpu>>>>,
    /// Frames presented.
    presented: u64,
    /// See [`RemoteSurface::damage`].
    damage: rustomium_gfx::DamageStats,
}

impl std::fmt::Debug for RemoteSurface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteSurface")
            .field("id", &self.id)
            .field("size", &self.size)
            .field("window", &self.window)
            .field("presented", &self.presented)
            .finish_non_exhaustive()
    }
}

impl RemoteSurface {
    /// The frame buffer for a frame of `len` bytes: the current one, or a
    /// new, larger one given to `child` first (`None`: the frame goes in
    /// the message).
    fn buffer_for(&mut self, len: usize, child: &Child) -> Option<&SharedMemory> {
        if self.buffer.as_ref().is_none_or(|b| b.len() < len) {
            self.buffer = None;
            let size = len.max(MIN_FRAME_BUFFER).checked_next_power_of_two()?;
            if size > MAX_FRAME_BUFFER {
                return None;
            }
            let shm = SharedMemory::create(size).ok()?;
            let buffer = child.transferer.shared_memory(&shm).ok()?;
            child
                .sender
                .send(ToGpu::FrameBuffer {
                    id: self.id,
                    buffer,
                })
                .ok()?;
            self.buffer = Some(shm);
        }
        self.buffer.as_ref()
    }

    /// The surface id.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// Frames presented so far.
    pub(crate) fn presented(&self) -> u64 {
        self.presented
    }

    /// What the frames changed and drew in the GPU process (as of the
    /// last frame presented).
    pub(crate) fn damage(&self) -> rustomium_gfx::DamageStats {
        self.damage
    }

    /// Whether a frame can be sent now: attached, the last one presented,
    /// and none sent yet in this display frame.
    pub(crate) fn ready(&self) -> bool {
        self.attached
            && self.in_flight.is_none()
            && self.paced.is_none_or(|at| Instant::now() >= at)
    }

    /// The display starts a new frame.
    pub(crate) fn on_begin_frame(&mut self) {
        self.paced = None;
    }

    /// Whether a frame waits for the next display frame.
    pub(crate) fn waiting_for_tick(&self) -> bool {
        self.dirty && self.in_flight.is_none() && self.paced.is_some()
    }

    /// Whether the last two frames went out within two display frames
    /// (`interval`) of each other and of now: the next one continues an
    /// animation (a single frame, such as a caret blink, does not).
    pub(crate) fn animating(&self, interval: Duration) -> bool {
        match self.last_sent {
            Some((Some(prev), last)) => {
                last.elapsed() <= interval * 2 && last.duration_since(prev) <= interval * 2
            }
            _ => false,
        }
    }

    /// Asks for a frame as soon as the surface is ready.
    pub(crate) fn set_dirty(&mut self) {
        self.dirty = true;
    }

    /// Whether a frame waits to be drawn and the surface can take it.
    pub(crate) fn wants_frame(&self) -> bool {
        self.dirty && self.ready()
    }

    /// Whether the frame in flight is overdue (the GPU process hangs).
    pub(crate) fn hung(&self, now: Instant) -> bool {
        self.in_flight
            .is_some_and(|(_, at)| now.duration_since(at) > HANG_TIMEOUT)
    }

    /// When the frame in flight becomes overdue, or a frame that waits
    /// for a display frame may go anyway.
    pub(crate) fn hang_deadline(&self) -> Option<Instant> {
        let hang = self.in_flight.map(|(_, at)| at + HANG_TIMEOUT);
        let tick = self
            .paced
            .filter(|_| self.dirty && self.in_flight.is_none());
        hang.into_iter().chain(tick).min()
    }

    /// Frame `seq` was presented.
    pub(crate) fn on_presented(&mut self, seq: u64, damage: rustomium_gfx::DamageStats) {
        self.damage = damage;
        if self.in_flight.is_some_and(|(s, _)| s == seq) {
            self.in_flight = None;
            self.presented += 1;
        }
    }

    /// The surface failed in the GPU process: it gets a new one.
    pub(crate) fn on_failed(&mut self) {
        self.window = None;
        self.attached = false;
        self.in_flight = None;
        self.dirty = true;
    }

    /// The window was resized (device pixels): the child window follows
    /// at once, the swap chain with the next frame.
    pub(crate) fn resize(&mut self, (width, height): (u32, u32)) {
        let size = (width.max(1), height.max(1));
        if size == self.size {
            return;
        }
        self.size = size;
        #[cfg(windows)]
        if let Some(w) = self.window {
            win::resize(w, size.0, size.1);
        }
        self.dirty = true;
    }
}

impl Drop for RemoteSurface {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(w) = self.window {
            win::release(w);
        }
        if let Some(s) = self
            .cell
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            let _ = s.send(ToGpu::DestroySurface { id: self.id });
        }
    }
}

/// The native handle of a browser window (`None` where the GPU process
/// cannot present).
pub(crate) fn native_window(window: &winit::window::Window) -> Option<isize> {
    #[cfg(windows)]
    {
        win::window_of(window)
    }
    #[cfg(not(windows))]
    {
        let _ = window;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knob() {
        assert!(wanted(Some(true), Some(false)));
        assert!(!wanted(Some(false), Some(true)));
        if std::env::var_os(ENV).is_none() {
            assert!(wanted(None, Some(true)));
            assert!(!wanted(None, Some(false)));
            assert_eq!(wanted(None, None), DEFAULT);
        }
        for p in [
            RenderPath::Auto,
            RenderPath::Hardware,
            RenderPath::Software,
            RenderPath::Cpu,
        ] {
            assert_eq!(RenderPath::parse(path_name(p)), Some(p));
        }
    }

    #[test]
    fn surfaces_take_one_frame_at_a_time() {
        let mut s = RemoteSurface {
            id: 1,
            parent: 0,
            size: (10, 10),
            window: None,
            attached: false,
            generation: 1,
            encoder: ListEncoder::new(),
            seq: 0,
            in_flight: None,
            dirty: true,
            videos: HashMap::new(),
            gl: HashMap::new(),
            buffer: None,
            paced: None,
            last_sent: None,
            cell: Arc::default(),
            presented: 0,
            damage: Default::default(),
        };
        assert!(!s.ready(), "not attached yet");
        s.attached = true;
        assert!(s.wants_frame());
        let sent = Instant::now();
        s.in_flight = Some((1, sent));
        s.dirty = false;
        assert!(!s.ready());
        s.set_dirty();
        assert!(!s.wants_frame(), "one frame in flight");
        s.on_presented(2, Default::default());
        assert!(!s.ready(), "another frame's ack");
        assert!(!s.hung(sent + Duration::from_secs(1)));
        assert!(s.hung(sent + HANG_TIMEOUT + Duration::from_secs(1)));
        s.on_presented(1, Default::default());
        assert!(s.wants_frame());
        assert_eq!(s.presented(), 1);
        // Paced by the display clock: one frame per display frame.
        s.paced = Some(Instant::now() + TICK_TIMEOUT);
        s.dirty = true;
        assert!(!s.ready(), "a frame went out in this display frame");
        assert!(s.hang_deadline().is_some(), "the loop wakes for it");
        s.on_begin_frame();
        assert!(s.wants_frame());
        s.paced = Some(Instant::now() - Duration::from_millis(1));
        assert!(s.ready(), "a clock that stopped does not hold frames");
        s.on_failed();
        assert!(!s.ready());
    }
}
