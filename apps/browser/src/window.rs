//! The windowed browser: `winit` event loop, GPU surface, input translation,
//! and the glue between the shell (tabs, omnibox, content area) and the
//! tabs' renderers.

use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustomium_gfx::{Point, RenderPath, Size, Vec2, WindowRenderer, WindowSurface};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::protocol::EditCommand;
use rustomium_renderer::{
    ClickModifiers, Disposition, MouseButton as ContentButton, PageCursor, RendererOptions,
    Viewport, Waker,
};
use rustomium_text::FontContext;
use rustomium_ui::{
    BrowserShell, CursorKind, InputEvent, Key, KeyEvent, Modifiers, NamedKey, PageView,
    PointerButton, ResizeEdge, ShellCommand, ShellOptions, TabInfo, Theme, ThemeMode, TouchPhase,
};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{self, ModifiersState};
use winit::window::{CursorIcon, ResizeDirection, Window, WindowId};

use crate::clipboard::SystemClipboard;
use crate::fixup;
use crate::partition::Partition;
use crate::tab::{NavAction, Tab, TabUpdate};

mod accessibility;
mod automation;
mod bookmarks;
mod devtools;
pub(crate) mod eyedropper;
mod features;
mod leaving;
mod manager;
mod page;
pub(crate) mod pip;
pub(crate) use page::secure_origin;
mod pointer_lock;
mod print;

pub(crate) use print::page_html as print_preview_html;
mod screen;
mod session;
mod tasks;
mod touch;

use manager::{NewWindow, TabMove};

/// Pixels scrolled per wheel "line".
const WHEEL_LINE: f32 = 48.0;
/// The new tab page.
const NEW_TAB_URL: &str = "rustomium://newtab/";
/// How often the rings of visible videos are checked for new frames
/// (about the display rate).
const VIDEO_POLL: Duration = Duration::from_millis(8);
/// Shown over a tab whose renderer ran out of memory.
const OUT_OF_MEMORY_NOTICE: &str = "This page ran out of memory. Reload to try again.";

/// Options for [`run`].
#[derive(Debug)]
pub(crate) struct WindowOptions {
    /// Process start time (for the startup measurement).
    pub(crate) start: Instant,
    /// Initial theme.
    pub(crate) theme: Theme,
    /// Draw tabs in the title bar with our own window controls.
    pub(crate) custom_frame: bool,
    /// Close automatically after this many milliseconds.
    pub(crate) exit_after_ms: Option<u64>,
    /// URL (already fixed up) to open in the first tab.
    pub(crate) url: Option<String>,
    /// Search provider template (`%s` is the query).
    pub(crate) search_template: String,
    /// Options for every renderer (JavaScript, logging).
    pub(crate) renderer: RendererOptions,
    /// Allowed presentation paths (`--disable-gpu`, `RUSTOMIUM_GPU`).
    pub(crate) render_path: RenderPath,
    /// Rasterize and present in a GPU process (`--gpu-process`,
    /// docs/design-gpu-process.md).
    pub(crate) gpu_process: bool,
    /// `--remote-debugging-port`: the DevTools server to start.
    pub(crate) devtools: Option<crate::devtools::Options>,
}

/// Wakes the event loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeUp {
    /// A renderer (or another service) sent something.
    Renderers,
    /// The GPU process sent something (presented frames do not make the
    /// renderers be polled, which would draw again).
    Gpu,
    /// The GPU device prepared at start is ready: windows drawn on the CPU
    /// until then move to it at their next frame.
    GpuReady,
}

impl WindowState {
    /// Asks for a redraw; a window whose frame is still with the GPU
    /// process is drawn when that one was presented instead (asking the
    /// OS would only spin: nothing is painted until then).
    fn request_redraw(&mut self) {
        match &mut self.surface {
            Presenter::Remote(r) if !r.ready() => r.set_dirty(),
            _ => self.window.request_redraw(),
        }
    }
}

/// Where a window's frames go.
enum Presenter {
    /// The browser's own window renderer.
    Local(Box<WindowSurface>),
    /// The GPU process (docs/design-gpu-process.md).
    Remote(Box<crate::gpu::RemoteSurface>),
}

struct WindowState {
    id: WindowId,
    window: Arc<Window>,
    surface: Presenter,
    shell: BrowserShell,
    cursor: PhysicalPosition<f64>,
    /// The touch contact working the browser UI like the mouse.
    ui_touch: Option<u64>,
    cursor_icon: CursorKind,
    frames: u64,
    tabs: Vec<Tab>,
    /// The user closes the window: its pages are being asked
    /// (`leaving.rs`).
    closing: bool,
    title: String,
    /// The window has the keyboard focus (clipboard reads need it).
    focused: bool,
    /// The system clipboard (opened lazily).
    clipboard: SystemClipboard,
    /// The window is fully covered or minimized (`WindowEvent::Occluded`).
    occluded: bool,
    /// A developer tools window (F12): the tab it inspects. Its shell is
    /// a panel ([`BrowserShell::set_panel`]) with one tab showing
    /// `rustomium://devtools`.
    devtools_for: Option<u64>,
    /// Accessibility (screen readers): the platform adapter and the
    /// window's tree (`accessibility.rs`).
    access: Option<accessibility::WindowAccess>,
    /// The profile partition of the window's tabs (private windows use the
    /// in-memory one, see `crate::partition`).
    partition: Partition,
    /// The bookmarks version the bar and star show
    /// (`crate::profile::bookmarks_version`; 0: not yet).
    bookmarks_shown: u64,
    /// The print preview (`window/print.rs`).
    preview: Option<Box<print::Preview>>,
}

struct App {
    options: WindowOptions,
    gpu: WindowRenderer,
    /// The GPU process, when windows present through it.
    gpu_host: Option<crate::gpu::GpuHost>,
    /// The GPU process woke the event loop (see [`WakeUp::Gpu`]).
    gpu_wake_pending: Arc<AtomicBool>,
    /// The Picture-in-Picture window.
    pip: Option<pip::PipWindow>,
    picker: Option<eyedropper::Picker>,
    /// The open windows (UI-004: tabs move between them).
    windows: Vec<WindowState>,
    /// Index of the window being handled (events, commands); out of range
    /// after that window closed.
    current: usize,
    /// A tab being dragged between windows.
    tab_move: Option<TabMove>,
    opened_at: Option<Instant>,
    error: Option<String>,
    net: Option<NetClient>,
    waker: Waker,
    wake_pending: Arc<AtomicBool>,
    first_page_frame: bool,
    /// `RUSTOMIUM_AUTOMATION=stdin` (`cargo xtask browse`); off by default.
    automation: Option<automation::Automation>,
    /// The DevTools protocol server (`--remote-debugging-port`).
    devtools: Option<crate::devtools::DevTools>,
    /// A DevTools client called `Browser.close`.
    devtools_quit: bool,
    /// What developer tools pages reported since the hub last ran: a
    /// message (`Some`), or a new document (`None`); see `window/devtools.rs`.
    devtools_inbox: Vec<(u64, Option<String>)>,
    /// Tabs that may close now (`leaving.rs`).
    closable: Vec<u64>,
}

/// Opens the browser window and runs the event loop until it is closed.
pub(crate) fn run(options: WindowOptions) -> ExitCode {
    let event_loop = match EventLoop::<WakeUp>::with_user_event().build() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("rustomium: cannot open a window: {e}");
            return ExitCode::FAILURE;
        }
    };
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy: Mutex<EventLoopProxy<WakeUp>> = Mutex::new(event_loop.create_proxy());
    let wake_pending = Arc::new(AtomicBool::new(false));
    let pending = wake_pending.clone();
    let waker: Waker = Arc::new(move || {
        // Coalesce: one wake-up until the UI thread has drained the renderers.
        if !pending.swap(true, Ordering::AcqRel) {
            let _ = proxy
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .send_event(WakeUp::Renderers);
        }
    });
    let gpu_wake_pending = Arc::new(AtomicBool::new(false));
    let gpu_waker: Waker = {
        let pending = gpu_wake_pending.clone();
        let proxy = Mutex::new(event_loop.create_proxy());
        Arc::new(move || {
            if !pending.swap(true, Ordering::AcqRel) {
                let _ = proxy
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .send_event(WakeUp::Gpu);
            }
        })
    };
    // Download progress wakes the event loop too.
    crate::downloads::manager().set_waker(waker.clone());
    let automation = automation::Automation::from_env(waker.clone());
    let devtools = match &options.devtools {
        Some(o) => match crate::devtools::start(o, waker.clone()) {
            Ok(d) => {
                d.announce();
                Some(d)
            }
            Err(e) => {
                eprintln!("rustomium: {e}");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };
    let gpu_host = if options.gpu_process {
        crate::gpu::GpuHost::start(
            options.render_path,
            crate::crash::process_crash_guard(options.render_path),
            gpu_waker,
        )
    } else {
        None
    };
    let gpu = if gpu_host.is_some() {
        // WebGL keeps a device of its own in the browser (stage 1), and
        // the browser renders only if it gives up on GPU processes: on the
        // CPU, which cannot crash in a driver.
        crate::webgl::use_headless_device();
        WindowRenderer::new(RenderPath::Cpu)
    } else {
        let mut gpu = crate::crash::window_renderer(options.render_path);
        // The GPU device and its shaders are created while the window is:
        // the first frames are drawn on the CPU until it is ready.
        let proxy = Mutex::new(event_loop.create_proxy());
        gpu.prepare_gpu(move |device| {
            crate::webgl::prepared_gpu(device);
            let _ = proxy
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .send_event(WakeUp::GpuReady);
        });
        if gpu.gpu_pending() {
            crate::webgl::expect_gpu();
        }
        trace(&options, "GPU device preparing");
        gpu
    };
    pip::set_available();
    let mut app = App {
        gpu,
        gpu_host,
        gpu_wake_pending,
        options,
        pip: None,
        picker: None,
        windows: Vec::new(),
        current: 0,
        tab_move: None,
        opened_at: None,
        error: None,
        net: None,
        waker,
        wake_pending,
        first_page_frame: false,
        automation,
        devtools,
        devtools_quit: false,
        devtools_inbox: Vec::new(),
        closable: Vec::new(),
    };
    if let Err(e) = event_loop.run_app(&mut app) {
        eprintln!("rustomium: event loop error: {e}");
        return ExitCode::FAILURE;
    }
    // `RUSTOMIUM_TRACE`: collect while the renderers still run.
    crate::tracing::before_exit();
    if let Some(host) = &mut app.gpu_host {
        host.shutdown();
    }
    app.save_session();
    for mut state in app.windows.drain(..) {
        // (The page's tab comes back from the print preview.)
        print::close(&mut state);
        for tab in state.tabs {
            tab.close();
        }
    }
    crate::tab::wait_retired(std::time::Duration::from_secs(3));
    // Private windows' data goes with them.
    crate::partition::end_private_session();
    match app.error {
        Some(e) => {
            eprintln!("rustomium: {e}");
            ExitCode::FAILURE
        }
        None => ExitCode::SUCCESS,
    }
}

/// The window icon on Linux (X11 shows it; Wayland uses the desktop
/// entry's).
#[cfg(target_os = "linux")]
fn linux_window_icon() -> Option<winit::window::Icon> {
    static ICON: &[u8] = include_bytes!("../../../resources/icons/rustomium-64.png");
    let image = rustomium_gfx::RgbaImage::from_png(ICON).ok()?;
    winit::window::Icon::from_rgba(image.data, image.width, image.height).ok()
}

impl App {
    fn create_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        init: NewWindow,
    ) -> Result<WindowState, String> {
        let mut attributes = Window::default_attributes()
            .with_title("rustOmium")
            .with_inner_size(LogicalSize::new(1280.0, 800.0))
            .with_min_inner_size(LogicalSize::new(480.0, 320.0))
            .with_decorations(!self.options.custom_frame || init.devtools_for.is_some())
            .with_visible(false);
        // Without the system frame, a restored window has no edge and blends
        // into what is behind it: ask DWM for the drop shadow it draws around
        // framed windows (none while maximized, as with Chrome).
        #[cfg(windows)]
        {
            use winit::platform::windows::WindowAttributesExtWindows;
            attributes = attributes
                .with_undecorated_shadow(self.options.custom_frame && init.devtools_for.is_none());
        }
        // The Wayland app id and X11 WM_CLASS name the desktop entry
        // (rustomium.desktop), whose icon the shell then shows; X11 also
        // takes the window icon itself (an AppImage run without desktop
        // integration has no installed icon).
        #[cfg(target_os = "linux")]
        {
            use winit::platform::{
                wayland::WindowAttributesExtWayland, x11::WindowAttributesExtX11,
            };
            attributes =
                WindowAttributesExtWayland::with_name(attributes, "rustomium", "rustomium");
            attributes = WindowAttributesExtX11::with_name(attributes, "rustomium", "rustomium");
            attributes = attributes.with_window_icon(linux_window_icon());
        }
        if let Some(size) = init.size {
            attributes = attributes.with_inner_size(size);
        }
        if let Some(position) = init.position {
            attributes = attributes.with_position(position);
        }
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .map_err(|e| format!("cannot create window: {e}"))?,
        );
        window.set_ime_allowed(true);
        // Before the window is first shown (AccessKit's requirement).
        let access = Some(accessibility::WindowAccess::new(
            event_loop,
            &window,
            self.waker.clone(),
        ));
        trace(&self.options, "window created");
        let size = window.inner_size();
        let surface = self.presenter_for(&window)?;
        trace(&self.options, "surface and renderer ready");
        let mut shell = BrowserShell::new(ShellOptions {
            theme: self.options.theme.clone(),
            custom_frame: self.options.custom_frame,
            fonts: FontContext::with_system_fonts(),
        });
        // Private windows look different (dark frame, "Private" label).
        if init.partition.is_private() {
            shell.set_private();
        }
        // The omnibox and the other browser fields use the system clipboard.
        shell
            .ui()
            .set_clipboard(Box::new(SystemClipboard::default()));
        let scale = window.scale_factor();
        shell.set_size(Size::new(
            (f64::from(size.width) / scale) as f32,
            (f64::from(size.height) / scale) as f32,
        ));
        if let Some(inspected) = init.devtools_for {
            shell.set_panel();
            let url = rustomium_features::devtools::devtools_url(inspected);
            shell.set_tabs(vec![TabInfo::with_url("DevTools", &url)], 0);
        } else if init.tabs.is_empty() {
            let first = match &self.options.url {
                Some(url) => TabInfo::with_url(url, url),
                None => TabInfo::new_tab(),
            };
            shell.set_tabs(vec![first], 0);
            if self.options.url.is_none() {
                shell.focus_omnibox();
            }
        } else {
            // A torn-off tab: its renderer moves along (see `manager`).
            shell.replace_tabs(init.tabs, 0);
        }
        trace(&self.options, "shell built");
        eprintln!(
            "rustomium: window {}x{} @{scale}x on {}",
            size.width,
            size.height,
            match &surface {
                Presenter::Local(s) => self.gpu.adapter_info(s),
                Presenter::Remote(_) => "the GPU process".to_owned(),
            }
        );
        Ok(WindowState {
            id: window.id(),
            window,
            surface,
            shell,
            cursor: PhysicalPosition::new(-1.0, -1.0),
            ui_touch: None,
            cursor_icon: CursorKind::Default,
            frames: 0,
            tabs: Vec::new(),
            title: String::new(),
            focused: true,
            clipboard: SystemClipboard::default(),
            occluded: false,
            devtools_for: init.devtools_for,
            access,
            partition: init.partition,
            bookmarks_shown: 0,
            preview: None,
            closing: false,
        })
    }

    /// Where a new window's frames go: the GPU process, or the browser's
    /// own window renderer.
    fn presenter_for(&mut self, window: &Arc<Window>) -> Result<Presenter, String> {
        let size = window.inner_size();
        if let Some(host) = self.gpu_host.as_mut().filter(|h| !h.given_up())
            && let Some(parent) = crate::gpu::native_window(window)
        {
            return Ok(Presenter::Remote(Box::new(host.create_surface(
                parent,
                size.width,
                size.height,
            ))));
        }
        let surface = self
            .gpu
            .create_surface(window.clone(), size.width, size.height)
            .map_err(|e| format!("cannot initialize rendering: {e}"))?;
        if self.gpu_host.is_none() {
            crate::webgl::sync_gpu(&self.gpu);
        }
        for reason in surface.fallback_reasons() {
            eprintln!("rustomium: not using {reason}");
        }
        Ok(Presenter::Local(Box::new(surface)))
    }

    /// Handles what the GPU process reported: windows to attach, frames
    /// presented (the next one is sent), restarts (every window starts
    /// over) and the end of GPU processes (windows render themselves).
    fn poll_gpu(&mut self) {
        use crate::gpu::GpuEvent;
        // Cleared first: a message arriving while this runs wakes the loop
        // again.
        self.gpu_wake_pending.store(false, Ordering::Release);
        let Some(host) = self.gpu_host.as_mut() else {
            return;
        };
        let now = Instant::now();
        if self
            .windows
            .iter()
            .any(|w| matches!(&w.surface, Presenter::Remote(r) if r.hung(now)))
        {
            host.kill_hung();
        }
        let mut redraw: Vec<usize> = Vec::new();
        let mut gave_up = false;
        let remote = |windows: &mut [WindowState], id: u64| {
            windows
                .iter_mut()
                .enumerate()
                .find_map(|(i, w)| match &mut w.surface {
                    Presenter::Remote(r) if r.id() == id => Some(i),
                    _ => None,
                })
        };
        for event in host.poll() {
            match event {
                GpuEvent::Window { id, window } => {
                    if let Some(i) = remote(&mut self.windows, id)
                        && let Presenter::Remote(r) = &mut self.windows[i].surface
                    {
                        host.adopt(r, window);
                        redraw.push(i);
                    }
                }
                GpuEvent::Presented { id, seq, damage } => {
                    if let Some(i) = remote(&mut self.windows, id)
                        && let Presenter::Remote(r) = &mut self.windows[i].surface
                    {
                        r.on_presented(seq, damage);
                        if r.presented() == 1 {
                            if self.windows.len() == 1 {
                                eprintln!(
                                    "rustomium: first frame presented {} ms after start",
                                    self.options.start.elapsed().as_millis()
                                );
                            }
                            self.windows[i].window.set_visible(true);
                            if let Presenter::Remote(r) = &mut self.windows[i].surface {
                                r.set_dirty();
                            }
                            redraw.push(i);
                        } else if r.wants_frame() {
                            redraw.push(i);
                        }
                    }
                }
                GpuEvent::Failed { id } => {
                    if let Some(i) = remote(&mut self.windows, id)
                        && let Presenter::Remote(r) = &mut self.windows[i].surface
                    {
                        r.on_failed();
                        host.reopen(r);
                    }
                }
                GpuEvent::Restarted => {
                    for w in &mut self.windows {
                        if let Presenter::Remote(r) = &mut w.surface {
                            host.reopen(r);
                        }
                    }
                }
                GpuEvent::BeginFrame => {
                    for w in &mut self.windows {
                        if let Presenter::Remote(r) = &mut w.surface {
                            r.on_begin_frame();
                        }
                    }
                }
                GpuEvent::GaveUp => gave_up = true,
            }
        }
        // Frames that waited for a display frame (or for the last one to
        // be presented) go now.
        for (i, w) in self.windows.iter().enumerate() {
            if let Presenter::Remote(r) = &w.surface
                && r.wants_frame()
            {
                redraw.push(i);
            }
        }
        if gave_up {
            for i in 0..self.windows.len() {
                let window = self.windows[i].window.clone();
                let size = window.inner_size();
                match self
                    .gpu
                    .create_surface(window.clone(), size.width, size.height)
                {
                    Ok(s) => self.windows[i].surface = Presenter::Local(Box::new(s)),
                    Err(e) => eprintln!("rustomium: cannot render the window: {e}"),
                }
                window.set_visible(true);
                redraw.push(i);
            }
        }
        redraw.sort_unstable();
        redraw.dedup();
        let current = self.current;
        for i in redraw {
            self.current = i;
            self.redraw();
        }
        self.current = current;
    }

    /// When a frame sent to the GPU process becomes overdue.
    fn gpu_deadline(&self) -> Option<Instant> {
        self.windows
            .iter()
            .filter_map(|w| match &w.surface {
                Presenter::Remote(r) => r.hang_deadline(),
                Presenter::Local(_) => None,
            })
            .min()
    }

    /// The network service of `partition`'s tabs.
    fn net_for(&mut self, partition: Partition) -> Option<NetClient> {
        match partition {
            Partition::Normal => self.net(),
            Partition::Private => crate::partition::private_net(),
        }
    }

    /// The partition of the current window.
    fn current_partition(&self) -> Partition {
        self.windows
            .get(self.current)
            .map_or(Partition::Normal, |w| w.partition)
    }

    fn net(&mut self) -> Option<NetClient> {
        if self.net.is_none() {
            match crate::process::launch_network(NetConfig::default()) {
                Ok(n) => self.net = Some(n),
                Err(e) => eprintln!("rustomium: cannot start the network service: {e}"),
            }
        }
        self.net.clone()
    }

    fn redraw(&mut self) {
        let Some(state) = self.windows.get_mut(self.current) else {
            return;
        };
        // One frame in flight per window: this one is drawn when the GPU
        // process presented the last.
        if let Presenter::Remote(r) = &mut state.surface
            && !r.ready()
        {
            r.set_dirty();
            return;
        }
        state
            .shell
            .set_time(self.options.start.elapsed().as_secs_f64());
        let _span = rustomium_base::trace::span(rustomium_base::trace::Category::Gpu, "Redraw");
        let started = Instant::now();
        let scale = state.window.scale_factor() as f32;
        let paint_span =
            rustomium_base::trace::span(rustomium_base::trace::Category::Paint, "Shell paint");
        state.shell.set_device_scale(scale);
        let list = std::sync::Arc::new(state.shell.paint());
        drop(paint_span);
        let background = state.shell.background();
        // Report the composited scroll offset so scripts see it.
        if let Some(id) = state
            .shell
            .tabs()
            .get(state.shell.active_tab())
            .map(|t| t.id)
        {
            let scroll = state.shell.page_scroll(id);
            // And the offsets of the scrollers it moved.
            let scrollers = state.shell.take_scroller_updates(id);
            if let Some(tab) = state.tabs.iter_mut().find(|t| t.id == id) {
                tab.scrolled(scroll.x, scroll.y);
                if let Some((seq, offsets)) = scrollers {
                    tab.scrollers_scrolled(seq, &offsets);
                }
            }
        }
        let render_started = Instant::now();
        let inner = state.window.inner_size();
        let render_result = match &mut state.surface {
            Presenter::Local(surface) => {
                let r = self.gpu.render_with_videos(
                    surface,
                    &list,
                    scale,
                    background,
                    &crate::video::Frames,
                );
                if self.gpu_host.is_none() {
                    crate::webgl::sync_gpu(&self.gpu);
                }
                r
            }
            Presenter::Remote(r) => {
                if let Some(host) = self.gpu_host.as_mut() {
                    host.send_frame(
                        r,
                        &list,
                        scale,
                        background,
                        (inner.width, inner.height),
                        &crate::video::Frames,
                    );
                }
                Ok(())
            }
        };
        if let Err(e) = render_result {
            eprintln!("rustomium: render error: {e}");
        }
        state.frames += 1;
        if crate::video::tracing() {
            let (encodes, prepare, draw) = match &state.surface {
                Presenter::Local(s) => s.render_stats(),
                Presenter::Remote(_) => (0, 0, 0),
            };
            crate::video::trace_redraw(
                (render_started - started).as_micros() as u64,
                render_started.elapsed().as_micros() as u64,
                encodes,
                prepare,
                draw,
            );
        }
        if std::env::var_os("RUSTOMIUM_TRACE_REDRAW").is_some() {
            eprintln!(
                "rustomium: redraw {} in {} ms, active tab {} at {:?}: {:?}",
                state.frames,
                started.elapsed().as_millis(),
                state.shell.active_tab(),
                self.options.start.elapsed(),
                rustomium_gfx::scene_stats(&list, scale, (inner.width, inner.height)),
            );
        }
        // A window presented by the GPU process appears with its first
        // frame there (see `poll_gpu`).
        let local = matches!(state.surface, Presenter::Local(_));
        if state.frames == 1 && local {
            state.window.set_visible(true);
        }
        if state.frames == 1 && self.windows.len() == 1 && local {
            eprintln!(
                "rustomium: first frame presented {} ms after start",
                self.options.start.elapsed().as_millis()
            );
        }
    }

    /// Tells renderers whether their page shows: only the active tab of a
    /// window that is not minimized or covered does (Page Visibility; hidden
    /// pages render nothing and run throttled).
    fn update_visibility(&mut self) {
        for state in &mut self.windows {
            let minimized = state.window.is_minimized().unwrap_or(false);
            let active = state
                .shell
                .tabs()
                .get(state.shell.active_tab())
                .map(|t| t.id);
            for tab in &mut state.tabs {
                tab.set_hidden(state.occluded || minimized || Some(tab.id) != active);
            }
        }
    }

    /// The viewport for renderers: the content area.
    fn viewport(&mut self) -> Viewport {
        let dark = self.options.theme.mode == ThemeMode::Dark;
        let Some(state) = self.windows.get_mut(self.current) else {
            return Viewport::default();
        };
        let rect = state.shell.content_rect();
        Viewport {
            width: rect.width().max(1.0),
            height: rect.height().max(1.0),
            scale: state.window.scale_factor() as f32,
            dark,
        }
        .sanitized()
    }

    /// Creates tabs for new shell tabs, closes removed ones, and updates
    /// viewports and the toolbar.
    fn sync_tabs(&mut self) {
        let renderer_options = self.options.renderer;
        let viewport = self.viewport();
        let partition = self.current_partition();
        let net = self.net_for(partition);
        let waker = Some(self.waker.clone());
        let initial_url = self.options.url.take();
        let Some(state) = self.windows.get_mut(self.current) else {
            return;
        };
        let Some(net) = net else { return };
        let ids: Vec<u64> = state.shell.tabs().iter().map(|t| t.id).collect();
        // Close tabs that the shell removed.
        let (keep, gone): (Vec<Tab>, Vec<Tab>) = std::mem::take(&mut state.tabs)
            .into_iter()
            .partition(|t| ids.contains(&t.id));
        state.tabs = keep;
        for t in gone {
            crate::passwords::tab_closed(t.id);
            page::tab_closed(t.id);
            crate::media::tab_closed(t.id);
            t.close();
        }
        // Start renderers for new tabs.
        for id in ids {
            if state.tabs.iter().any(|t| t.id == id) {
                continue;
            }
            let mut tab = Tab::new(id, net.clone(), waker.clone(), renderer_options, viewport);
            tab.set_partition(partition);
            if state.devtools_for.is_some() {
                tab.set_devtools_frontend();
            }
            // Tabs restored or opened in the background start hidden.
            let active = state
                .shell
                .tabs()
                .get(state.shell.active_tab())
                .map(|t| t.id);
            tab.set_hidden(active != Some(id));
            let url = state
                .shell
                .tabs()
                .iter()
                .find(|t| t.id == id)
                .map(|t| t.url.clone())
                .filter(|u| !u.is_empty() && u != "rustomium://welcome");
            let url = initial_url
                .clone()
                .filter(|_| state.tabs.is_empty())
                .or(url)
                .unwrap_or_else(|| NEW_TAB_URL.to_owned());
            tab.navigate(&url, NavAction::Push, 0.0);
            state.tabs.push(tab);
        }
        let screen = screen::screen_info(&state.window);
        for tab in &mut state.tabs {
            tab.resize(viewport);
            tab.set_screen(screen);
        }
        Self::update_chrome(state);
    }

    fn update_chrome(state: &mut WindowState) {
        // Prompts, the pop-ups indicator and fullscreen follow the active tab.
        page::sync_chrome(state);
        let active = state.shell.active_tab();
        let Some(id) = state.shell.tabs().get(active).map(|t| t.id) else {
            return;
        };
        let (back, forward, title) = match state.tabs.iter().find(|t| t.id == id) {
            Some(t) => (
                t.history.can_go_back(),
                t.history.can_go_forward(),
                if t.title.is_empty() {
                    t.url.clone()
                } else {
                    t.title.clone()
                },
            ),
            None => (false, false, String::new()),
        };
        state.shell.set_navigation_state(back, forward);
        let url = state
            .tabs
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.url.clone());
        state
            .shell
            .set_bookmarked(url.is_some_and(|u| crate::profile::is_bookmarked(&u)));
        let title = if title.is_empty() || title == NEW_TAB_URL {
            "rustOmium".to_owned()
        } else {
            format!("{title} - rustOmium")
        };
        if title != state.title {
            state.window.set_title(&title);
            state.title = title;
        }
    }

    /// Drains every tab's renderer messages into the shell.
    /// Drains the renderers of every window's tabs.
    fn poll_all(&mut self) {
        self.wake_pending.store(false, Ordering::Release);
        let current = self.current;
        for i in 0..self.windows.len() {
            self.current = i;
            self.poll_renderers();
        }
        self.current = current;
        self.open_print_previews();
        self.poll_page_requests();
        self.save_session();
        self.refresh_downloads(false);
        self.refresh_bookmarks();
    }

    /// Opens the print previews asked for (Ctrl+P, the menu,
    /// `window.print()`): each gets a new tab in place of the page's (see
    /// `window/print.rs`).
    fn open_print_previews(&mut self) {
        let requests = print::take_requests();
        if requests.is_empty() {
            return;
        }
        let renderer_options = self.options.renderer;
        let viewport = self.viewport();
        let waker = Some(self.waker.clone());
        for (tab, reply) in requests {
            let Some(w) = self
                .windows
                .iter()
                .position(|s| s.tabs.iter().any(|t| t.id == tab))
            else {
                continue;
            };
            let partition = self.windows[w].partition;
            let busy = print::is_preview(&self.windows[w], tab);
            let net = if busy { None } else { self.net_for(partition) };
            let Some(net) = net else {
                if let Some(id) = reply
                    && let Some(t) = self.windows[w].tabs.iter_mut().find(|t| t.id == tab)
                {
                    t.page_reply(id, rustomium_renderer::protocol::PageReply::Done);
                }
                continue;
            };
            let preview_tab = Tab::new(tab, net, waker.clone(), renderer_options, viewport);
            let state = &mut self.windows[w];
            print::open(state, tab, reply, preview_tab);
            state.window.request_redraw();
        }
    }

    /// Drains the current window's tabs' renderer messages into its shell.
    fn poll_renderers(&mut self) {
        let _span =
            rustomium_base::trace::span(rustomium_base::trace::Category::Browser, "Poll renderers");
        let renderer_options = self.options.renderer;
        let viewport = self.viewport();
        let partition = self.current_partition();
        let net = self.net_for(partition);
        let waker = Some(self.waker.clone());
        let start = self.options.start;
        let Some(state) = self.windows.get_mut(self.current) else {
            return;
        };
        print::poll(state, &waker);
        let mut opens = Vec::new();
        let mut page_navs: Vec<(u64, Option<String>, bool, i32)> = Vec::new();
        let mut first_frame = false;
        let mut clipboard_reads: Vec<(u64, u64)> = Vec::new();
        let mut clipboard_writes = Vec::new();
        let mut downloads: Vec<(String, Option<String>, Option<String>)> = Vec::new();
        let mut page_requests = Vec::new();
        let mut committed = Vec::new();
        let mut asks_to_stay = Vec::new();
        for tab in &mut state.tabs {
            let id = tab.id;
            for update in tab.poll() {
                match update {
                    TabUpdate::Accessibility { frame, update } => {
                        if let Some(a) = state.access.as_mut()
                            && a.active
                        {
                            a.stitcher.content_update((id, frame), *update);
                        }
                    }
                    TabUpdate::DevTools(data) => self.devtools_inbox.push((id, Some(data))),
                    TabUpdate::Url(url) => {
                        if tab.is_devtools_frontend() {
                            self.devtools_inbox.push((id, None));
                        }
                        committed.push(id);
                        state.shell.hide_autofill_for(id);
                        let shown = if url == NEW_TAB_URL {
                            String::new()
                        } else {
                            url
                        };
                        state.shell.set_tab_url(id, &shown);
                    }
                    TabUpdate::Title(title) => {
                        let title = if title == NEW_TAB_URL {
                            "New Tab".to_owned()
                        } else {
                            title
                        };
                        state.shell.set_tab_title(id, &title);
                    }
                    TabUpdate::ConfirmLeaving { closing } => asks_to_stay.push((id, closing)),
                    TabUpdate::Closable => self.closable.push(id),
                    TabUpdate::AsksBeforeClosing(asks) => state.shell.set_tab_asks(id, asks),
                    TabUpdate::Loading(loading) => state.shell.set_tab_loading(id, loading),
                    TabUpdate::Favicon(icon) => state.shell.set_tab_favicon(id, icon),
                    TabUpdate::Frame(frame) => {
                        first_frame = true;
                        if state.shell.page_notice(id) == Some(OUT_OF_MEMORY_NOTICE) {
                            state.shell.set_page_notice(id, None);
                        }
                        state.shell.set_page(
                            id,
                            Some(PageView {
                                list: frame.list.clone(),
                                document_size: Size::new(
                                    frame.document_width,
                                    frame.document_height,
                                ),
                                background: frame.background,
                                scroll_regions: frame.scroll_regions.clone(),
                                scrollers: frame.scrollers.clone(),
                                scroll_seq: frame.scroll_seq,
                            }),
                        );
                    }
                    TabUpdate::ScrollTo(x, y) => {
                        state.shell.scroll_page_to(id, Vec2::new(x, y), false);
                    }
                    TabUpdate::ScrollBy(dx, dy) => {
                        let at = state.shell.page_scroll(id);
                        state
                            .shell
                            .scroll_page_to(id, Vec2::new(at.x + dx, at.y + dy), true);
                    }
                    TabUpdate::Hover(link) => {
                        if let Some(a) = self.automation.as_mut() {
                            a.hovered(id, link.as_deref());
                        }
                        state.shell.set_link_status(id, link);
                    }
                    TabUpdate::SlowScript(running) => {
                        state.shell.set_page_notice(
                            id,
                            running.then(|| {
                                "This page is slow: a script is still running.                                  Press Esc or Stop to stop it."
                                    .to_owned()
                            }),
                        );
                    }
                    TabUpdate::Unresponsive(stuck) => {
                        state.shell.set_page_notice(
                            id,
                            stuck.then(|| {
                                "This page is not responding. Press Esc or Stop to close it, or wait."
                                    .to_owned()
                            }),
                        );
                    }
                    TabUpdate::Cursor(c) => {
                        state.shell.set_page_cursor(id, page_cursor(c));
                        let cursor = state.shell.cursor();
                        if cursor != state.cursor_icon {
                            state.cursor_icon = cursor;
                            state.window.set_cursor(cursor_icon(cursor));
                        }
                    }
                    TabUpdate::TakesKeys(b) => state.shell.set_page_takes_keys(id, b),
                    TabUpdate::FocusScroller(s) => state.shell.set_page_key_scroller(id, s),
                    TabUpdate::Open(url, disposition) => opens.push((id, url, disposition)),
                    TabUpdate::Navigate(url, replace) => {
                        page_navs.push((id, Some(url), replace, 0))
                    }
                    TabUpdate::Reload => page_navs.push((id, None, false, 0)),
                    TabUpdate::HistoryGo(delta) => page_navs.push((id, None, false, delta)),
                    TabUpdate::Crashed { out_of_memory } => {
                        if let Some(a) = self.automation.as_mut() {
                            a.crashed(id);
                        }
                        state.shell.set_page(id, None);
                        state.shell.set_pdf_state(id, None);
                        state.shell.set_tab_title(id, "Aw, Snap!");
                        if out_of_memory {
                            state
                                .shell
                                .set_page_notice(id, Some(OUT_OF_MEMORY_NOTICE.to_owned()));
                        }
                    }
                    TabUpdate::FindResult(matches, active) => {
                        state.shell.set_find_result(id, matches, active);
                    }
                    TabUpdate::PdfState(pdf) => state.shell.set_pdf_state(id, pdf),
                    TabUpdate::SetClipboard(text, html) => {
                        state.clipboard.write(&text, html.as_deref());
                    }
                    TabUpdate::WriteClipboard(w) => clipboard_writes.push((id, w)),
                    TabUpdate::ReadClipboard(request) => clipboard_reads.push((id, request)),
                    TabUpdate::Download {
                        url,
                        suggested_name,
                        referrer,
                    } => downloads.push((url, suggested_name, referrer)),
                    TabUpdate::Login(event) => features::login_event(&mut state.shell, tab, event),
                    TabUpdate::PageRequest(request, what, url) => {
                        page_requests.push((id, request, what, url));
                    }
                    TabUpdate::PopupBlocked(url) => page::popup_blocked(id, url),
                    // (Print layouts go to the print preview.)
                    TabUpdate::Printed(_) => {}
                    TabUpdate::AuthRequired(url, challenge) => {
                        page::auth_required(id, &url, &challenge);
                    }
                }
            }
        }
        for id in committed {
            page::navigated(state, id);
        }
        for (tab, request, what, url) in page_requests {
            page::request(state, tab, request, what, &url, &self.waker);
        }
        // `navigator.clipboard.read()` / `readText()`: only the focused
        // window's active tab may read (the renderer checked the
        // `clipboard-read` permission).
        let active_id = state
            .shell
            .tabs()
            .get(state.shell.active_tab())
            .map(|t| t.id);
        // `navigator.clipboard.write()`: from the focused page only.
        for (id, w) in clipboard_writes {
            if state.focused && Some(id) == active_id {
                state.clipboard.write_items(w);
            }
        }
        for (id, request) in clipboard_reads {
            // The tab's origin must hold the permission (the renderer asks
            // only then; checked again here).
            let granted = state.tabs.iter().find(|t| t.id == id).is_some_and(|t| {
                page::origin_of(&t.url).is_some_and(|origin| {
                    crate::profile::permission(
                        crate::partition::of_tab(id),
                        &origin,
                        "clipboard-read",
                    )
                    .as_deref()
                        == Some("granted")
                })
            });
            let data = (state.focused && Some(id) == active_id && granted)
                .then(|| state.clipboard.read_contents());
            if let Some(tab) = state.tabs.iter_mut().find(|t| t.id == id) {
                tab.clipboard_data(request, data);
            }
        }
        if first_frame && !self.first_page_frame {
            self.first_page_frame = true;
            if std::env::var_os("RUSTOMIUM_TRACE_STARTUP").is_some() {
                eprintln!(
                    "rustomium: [{:>5} ms] first page frame",
                    start.elapsed().as_millis()
                );
            }
        }
        for (id, closing) in asks_to_stay {
            leaving::confirm(state, id, closing);
        }
        for (from, url, replace, delta) in page_navs {
            if print::is_preview(state, from) {
                // The preview's settings and buttons; anything else leaves
                // the preview.
                match url {
                    Some(url) if url.starts_with(print::PREVIEW_URL) => print::action(state, &url),
                    _ => print::close(state),
                }
                continue;
            }
            let scroll = state.shell.page_scroll(from).y;
            let Some(tab) = state.tabs.iter_mut().find(|t| t.id == from) else {
                continue;
            };
            match url {
                Some(url) => {
                    let action = if replace {
                        NavAction::Replace
                    } else {
                        NavAction::Push
                    };
                    tab.navigate(&url, action, scroll);
                }
                None if delta != 0 => tab.go(delta, scroll),
                None => tab.reload(scroll),
            }
        }
        for (from, url, disposition) in opens {
            let scroll = state.shell.page_scroll(from).y;
            match disposition {
                Disposition::CurrentTab => {
                    if let Some(tab) = state.tabs.iter_mut().find(|t| t.id == from) {
                        tab.navigate(&url, NavAction::Push, scroll);
                    }
                }
                Disposition::NewBackgroundTab | Disposition::NewForegroundTab => {
                    let Some(net) = net.clone() else { continue };
                    let index = state.shell.tab_index(from).map_or(usize::MAX, |i| i + 1);
                    let info = TabInfo::with_url(&url, &url);
                    let activate = disposition == Disposition::NewForegroundTab;
                    let id = state.shell.insert_tab(index, info, activate);
                    // A page-opened tab starts with a copy of the opener's
                    // session storage.
                    crate::profile::clone_session(from, id);
                    let opener = state.tabs.iter_mut().find(|t| t.id == from);
                    let by = opener.and_then(|t| t.take_started_by(&url));
                    let mut tab = Tab::new(id, net, waker.clone(), renderer_options, viewport);
                    tab.set_partition(partition);
                    tab.set_started_by(&url, by);
                    tab.set_hidden(!activate);
                    tab.navigate(&url, NavAction::Push, 0.0);
                    state.tabs.push(tab);
                }
            }
        }
        Self::update_chrome(state);
        if state.shell.needs_redraw() {
            state.request_redraw();
        }
        for (url, name, referrer) in downloads {
            self.page_download(&url, name, referrer);
        }
    }

    fn execute(&mut self, event_loop: &ActiveEventLoop, command: ShellCommand) {
        // Downloads, passwords, the app menu (window/features.rs).
        if self.feature_command(event_loop, &command) {
            return;
        }
        // The profile's choice can change in rustomium://settings.
        let search = crate::profile::search_template(&self.options.search_template);
        let Some(state) = self.windows.get_mut(self.current) else {
            return;
        };
        let window = &state.window;
        let active = state.shell.active_tab();
        let active_id = state.shell.tabs().get(active).map(|t| t.id);
        let scroll = active_id.map_or(0.0, |id| state.shell.page_scroll(id).y);
        let tab = active_id.and_then(|id| state.tabs.iter_mut().find(|t| t.id == id));
        match command {
            ShellCommand::Minimize => window.set_minimized(true),
            ShellCommand::ToggleMaximize => window.set_maximized(!window.is_maximized()),
            ShellCommand::Close => {
                let index = self.current;
                self.ask_to_close_window(event_loop, index);
            }
            ShellCommand::CloseTab(id) => self.ask_to_close_tab(id),
            ShellCommand::NewWindow => {
                self.open_window(event_loop, NewWindow::default(), Vec::new());
            }
            ShellCommand::DetachTab { tab, grab } => self.begin_tab_move(event_loop, tab, grab),
            ShellCommand::TabsReordered => self.save_session(),
            ShellCommand::DragWindow => {
                let _ = window.drag_window();
            }
            ShellCommand::DragResize(edge) => {
                let _ = window.drag_resize_window(match edge {
                    ResizeEdge::North => ResizeDirection::North,
                    ResizeEdge::South => ResizeDirection::South,
                    ResizeEdge::East => ResizeDirection::East,
                    ResizeEdge::West => ResizeDirection::West,
                    ResizeEdge::NorthEast => ResizeDirection::NorthEast,
                    ResizeEdge::NorthWest => ResizeDirection::NorthWest,
                    ResizeEdge::SouthEast => ResizeDirection::SouthEast,
                    ResizeEdge::SouthWest => ResizeDirection::SouthWest,
                });
            }
            ShellCommand::Navigate(text) => {
                let cwd = std::env::current_dir().ok();
                if let (Some(url), Some(tab)) = (fixup::fixup(&text, &search, cwd.as_deref()), tab)
                {
                    let id = tab.id;
                    tab.navigate(&url, NavAction::Push, scroll);
                    state.shell.set_tab_url(id, &url);
                }
            }
            ShellCommand::Reload => {
                if let Some(t) = tab {
                    t.reload(scroll);
                }
            }
            ShellCommand::Stop => {
                if let Some(t) = tab {
                    t.stop();
                }
            }
            ShellCommand::Back => {
                if let Some(t) = tab {
                    t.back(scroll);
                }
            }
            ShellCommand::Forward => {
                if let Some(t) = tab {
                    t.forward(scroll);
                }
            }
            ShellCommand::ContentPointer(pos) => {
                if let Some(t) = tab {
                    t.pointer(pos.map(|p| (p.x, p.y)));
                }
            }
            ShellCommand::ContentTouch {
                phase,
                id,
                pos,
                mods,
            } => {
                let phase = match phase {
                    TouchPhase::Start => rustomium_renderer::TouchPhase::Start,
                    TouchPhase::Move => rustomium_renderer::TouchPhase::Move,
                    TouchPhase::End => rustomium_renderer::TouchPhase::End,
                    TouchPhase::Cancel => rustomium_renderer::TouchPhase::Cancel,
                };
                if let Some(t) = tab {
                    t.touch(phase, id, pos.x, pos.y, content_modifiers(mods));
                }
            }
            ShellCommand::ContentClick { pos, button, mods } => {
                let Some(button) = content_button(button) else {
                    return;
                };
                if let Some(t) = tab {
                    t.click(pos.x, pos.y, button, content_modifiers(mods));
                }
            }
            ShellCommand::ContentPress {
                pos,
                button,
                mods,
                down,
            } => {
                let Some(button) = content_button(button) else {
                    return;
                };
                if let Some(t) = tab {
                    t.mouse_button(down, pos.x, pos.y, button, content_modifiers(mods));
                }
            }
            ShellCommand::ContentKey { key, down } => {
                if let Some(t) = tab {
                    let (dom_key, code) = dom_key(&key);
                    t.key(
                        down,
                        dom_key,
                        code,
                        key.text.clone(),
                        content_modifiers(key.mods),
                        key.repeat,
                    );
                    // Paste: the page gets the system clipboard after the
                    // key event (the renderer has no clipboard access).
                    if down && is_paste_shortcut(&key) {
                        let text = state.clipboard.read_text();
                        let html = state.clipboard.read_html();
                        let png = state.clipboard.read_png();
                        if text.is_some() || html.is_some() || png.is_some() {
                            t.edit(EditCommand::Paste {
                                text: text.unwrap_or_default(),
                                html,
                                png,
                            });
                        }
                    }
                }
            }
            ShellCommand::Find {
                tab: id,
                query,
                forward,
                next,
            } => {
                if let Some(t) = state.tabs.iter_mut().find(|t| t.id == id) {
                    t.find(query, forward, next);
                }
            }
            ShellCommand::StopFind { tab: id } => {
                if let Some(t) = state.tabs.iter_mut().find(|t| t.id == id) {
                    t.stop_find();
                }
            }
            ShellCommand::ContentText(text) => {
                // An input method commit: delivered as a key press of the
                // `Process` key carrying the text.
                if let Some(t) = tab {
                    t.key(
                        true,
                        "Process".into(),
                        String::new(),
                        Some(text),
                        ClickModifiers::default(),
                        false,
                    );
                }
            }
            ShellCommand::ContentWheel {
                pos,
                delta,
                mods,
                scrolled,
            } => {
                if let Some(t) = tab {
                    t.wheel(
                        pos.x,
                        pos.y,
                        delta.x,
                        delta.y,
                        content_modifiers(mods),
                        scrolled,
                    );
                }
            }
            // Until the app menu exists, it opens the settings page (search
            // engine, clear browsing data).
            ShellCommand::OpenMenu => {
                if let Some(t) = tab {
                    t.navigate("rustomium://settings/", NavAction::Push, scroll);
                }
            }
            ShellCommand::ToggleBookmark => {
                if let Some(t) = tab
                    && !t.url.is_empty()
                    && !t.url.starts_with("rustomium:")
                {
                    bookmarks::star(&mut state.shell, &t.url, &t.title);
                }
            }
            // Handled by `feature_command` above.
            ShellCommand::Download(_)
            | ShellCommand::Bookmark(_)
            | ShellCommand::Pdf { .. }
            | ShellCommand::PasswordPrompt(_)
            | ShellCommand::AutofillPick { .. }
            | ShellCommand::Menu(_)
            | ShellCommand::HardReload
            | ShellCommand::PagePrompt(_)
            | ShellCommand::PopupsBlockedClicked => {}
            ShellCommand::ToggleTabMute { tab } => {
                let audio = crate::media::toggle_mute(tab);
                state.shell.set_tab_audio(tab, audio);
            }
            // The tab's camera/microphone indicator: stop its capture (the
            // tracks end at the next poll).
            ShellCommand::StopTabCapture { tab } => crate::capture::stop_tab(tab),
            ShellCommand::StopSharing { tab } => crate::capture::stop_sharing(tab),
            ShellCommand::DeleteHistoryUrl(url) => crate::profile::delete_history_url(&url),
        }
    }

    fn input(&mut self, event_loop: &ActiveEventLoop, event: InputEvent) {
        let _span = rustomium_base::trace::span(
            rustomium_base::trace::Category::Input,
            match &event {
                InputEvent::PointerMove(_) => "Input: pointer move",
                InputEvent::PointerDown { .. } => "Input: pointer down",
                InputEvent::PointerUp { .. } => "Input: pointer up",
                InputEvent::Wheel { .. } => "Input: wheel",
                InputEvent::Key(_) => "Input: key down",
                InputEvent::KeyUp(_) => "Input: key up",
                _ => "Input",
            },
        );
        let Some(state) = self.windows.get_mut(self.current) else {
            return;
        };
        // F11 and Escape in fullscreen belong to the browser.
        if let InputEvent::Key(key) = &event
            && !key.repeat
            && page::fullscreen_key(state, &key.key)
        {
            self.sync_tabs();
            return;
        }
        state
            .shell
            .set_time(self.options.start.elapsed().as_secs_f64());
        state.shell.handle_input(&event);
        let commands = state.shell.take_commands();
        // Tabs may have been opened, closed or activated.
        self.sync_tabs();
        for command in commands {
            self.execute(event_loop, command);
        }
        if let Some(state) = self.windows.get_mut(self.current) {
            Self::update_chrome(state);
            let cursor = state.shell.cursor();
            if cursor != state.cursor_icon {
                state.cursor_icon = cursor;
                state.window.set_cursor(cursor_icon(cursor));
            }
            if state.shell.needs_redraw() {
                state.window.request_redraw();
            }
        }
    }

    /// A touch contact: on the page it goes to the page (touch events,
    /// pointer events, panning); elsewhere the first contact works the
    /// browser UI like the mouse.
    fn touch(&mut self, event_loop: &ActiveEventLoop, t: winit::event::Touch) {
        use winit::event::TouchPhase as P;
        touch::touch_seen();
        let pos = self.logical(t.location);
        let phase = match t.phase {
            P::Started => TouchPhase::Start,
            P::Moved => TouchPhase::Move,
            P::Ended => TouchPhase::End,
            P::Cancelled => TouchPhase::Cancel,
        };
        let Some(state) = self.windows.get_mut(self.current) else {
            return;
        };
        state
            .shell
            .set_time(self.options.start.elapsed().as_secs_f64());
        if state.shell.touch(phase, t.id, pos) {
            let commands = state.shell.take_commands();
            for command in commands {
                self.execute(event_loop, command);
            }
            return;
        }
        // The browser UI: the first contact is the pointer.
        let event = match (phase, state.ui_touch) {
            (TouchPhase::Start, None) => {
                state.ui_touch = Some(t.id);
                self.input(event_loop, InputEvent::PointerMove(pos));
                InputEvent::PointerDown {
                    pos,
                    button: PointerButton::Primary,
                }
            }
            (TouchPhase::Move, Some(id)) if id == t.id => InputEvent::PointerMove(pos),
            (TouchPhase::End | TouchPhase::Cancel, Some(id)) if id == t.id => {
                state.ui_touch = None;
                InputEvent::PointerUp {
                    pos,
                    button: PointerButton::Primary,
                }
            }
            _ => return,
        };
        let up = matches!(event, InputEvent::PointerUp { .. });
        self.input(event_loop, event);
        // A lifted finger does not hover.
        if up {
            self.input(event_loop, InputEvent::PointerLeave);
        }
    }

    fn logical(&self, pos: PhysicalPosition<f64>) -> Point {
        let scale = self
            .windows
            .get(self.current)
            .map_or(1.0, |s| s.window.scale_factor());
        Point::new((pos.x / scale) as f32, (pos.y / scale) as f32)
    }
}

/// Prints a startup phase timestamp when `RUSTOMIUM_TRACE_STARTUP` is set.
fn trace(options: &WindowOptions, what: &str) {
    if std::env::var_os("RUSTOMIUM_TRACE_STARTUP").is_some() {
        eprintln!(
            "rustomium: [{:>5} ms] {what}",
            options.start.elapsed().as_millis()
        );
    }
}

fn cursor_icon(kind: CursorKind) -> CursorIcon {
    match kind {
        CursorKind::Default => CursorIcon::Default,
        CursorKind::Pointer => CursorIcon::Pointer,
        CursorKind::Text => CursorIcon::Text,
        CursorKind::ResizeEw => CursorIcon::EwResize,
        CursorKind::ResizeNs => CursorIcon::NsResize,
        CursorKind::ResizeNwse => CursorIcon::NwseResize,
        CursorKind::ResizeNesw => CursorIcon::NeswResize,
        CursorKind::Crosshair => CursorIcon::Crosshair,
        CursorKind::Move => CursorIcon::Move,
        CursorKind::NotAllowed => CursorIcon::NotAllowed,
        CursorKind::Wait => CursorIcon::Wait,
        CursorKind::Progress => CursorIcon::Progress,
        CursorKind::Help => CursorIcon::Help,
        CursorKind::Grab => CursorIcon::Grab,
        CursorKind::Grabbing => CursorIcon::Grabbing,
        CursorKind::ZoomIn => CursorIcon::ZoomIn,
        CursorKind::ZoomOut => CursorIcon::ZoomOut,
        CursorKind::Cell => CursorIcon::Cell,
        CursorKind::Copy => CursorIcon::Copy,
        CursorKind::Alias => CursorIcon::Alias,
        CursorKind::ContextMenu => CursorIcon::ContextMenu,
        CursorKind::VerticalText => CursorIcon::VerticalText,
    }
}

/// The shell cursor for a page `cursor` (`none` shows the arrow).
fn page_cursor(c: PageCursor) -> CursorKind {
    match c {
        PageCursor::Default | PageCursor::None => CursorKind::Default,
        PageCursor::Pointer => CursorKind::Pointer,
        PageCursor::Text => CursorKind::Text,
        PageCursor::VerticalText => CursorKind::VerticalText,
        PageCursor::ContextMenu => CursorKind::ContextMenu,
        PageCursor::Help => CursorKind::Help,
        PageCursor::Progress => CursorKind::Progress,
        PageCursor::Wait => CursorKind::Wait,
        PageCursor::Cell => CursorKind::Cell,
        PageCursor::Crosshair => CursorKind::Crosshair,
        PageCursor::Alias => CursorKind::Alias,
        PageCursor::Copy => CursorKind::Copy,
        PageCursor::Move => CursorKind::Move,
        PageCursor::NotAllowed => CursorKind::NotAllowed,
        PageCursor::Grab => CursorKind::Grab,
        PageCursor::Grabbing => CursorKind::Grabbing,
        PageCursor::ResizeEw => CursorKind::ResizeEw,
        PageCursor::ResizeNs => CursorKind::ResizeNs,
        PageCursor::ResizeNesw => CursorKind::ResizeNesw,
        PageCursor::ResizeNwse => CursorKind::ResizeNwse,
        PageCursor::ZoomIn => CursorKind::ZoomIn,
        PageCursor::ZoomOut => CursorKind::ZoomOut,
    }
}

fn modifiers(m: ModifiersState) -> Modifiers {
    Modifiers {
        shift: m.shift_key(),
        ctrl: m.control_key(),
        alt: m.alt_key(),
        meta: m.super_key(),
    }
}

fn content_button(button: PointerButton) -> Option<ContentButton> {
    match button {
        PointerButton::Primary => Some(ContentButton::Primary),
        PointerButton::Middle => Some(ContentButton::Middle),
        PointerButton::Secondary => Some(ContentButton::Secondary),
        _ => None,
    }
}

fn content_modifiers(mods: Modifiers) -> ClickModifiers {
    ClickModifiers {
        command: mods.command(),
        shift: mods.shift,
        ctrl: mods.ctrl,
        alt: mods.alt,
        meta: mods.meta,
    }
}

/// Ctrl+V (Cmd+V on macOS).
fn is_paste_shortcut(key: &KeyEvent) -> bool {
    key.mods.command() && !key.mods.alt && key.is_char('v')
}

/// The DOM `key` and `code` values of a key event (US layout for `code`).
fn dom_key(key: &KeyEvent) -> (String, String) {
    match &key.key {
        Key::Named(n) => {
            let k = match n {
                NamedKey::ArrowLeft => "ArrowLeft",
                NamedKey::ArrowRight => "ArrowRight",
                NamedKey::ArrowUp => "ArrowUp",
                NamedKey::ArrowDown => "ArrowDown",
                NamedKey::Home => "Home",
                NamedKey::End => "End",
                NamedKey::Backspace => "Backspace",
                NamedKey::Delete => "Delete",
                NamedKey::Enter => "Enter",
                NamedKey::Escape => "Escape",
                NamedKey::Tab => "Tab",
                NamedKey::Space => " ",
                NamedKey::PageUp => "PageUp",
                NamedKey::PageDown => "PageDown",
                NamedKey::F3 => "F3",
                NamedKey::F5 => "F5",
                NamedKey::F6 => "F6",
                NamedKey::F10 => "F10",
                NamedKey::ContextMenu => "ContextMenu",
                NamedKey::F11 => "F11",
                NamedKey::F12 => "F12",
                NamedKey::Other => "Unidentified",
            };
            let code = if k == " " { "Space" } else { k };
            (k.to_owned(), code.to_owned())
        }
        Key::Character(s) => {
            let mut chars = s.chars();
            let code = match (chars.next(), chars.next()) {
                (Some(c), None) if c.is_ascii_alphabetic() => {
                    format!("Key{}", c.to_ascii_uppercase())
                }
                (Some(c), None) if c.is_ascii_digit() => format!("Digit{c}"),
                _ => String::new(),
            };
            (s.chars().take(16).collect(), code)
        }
    }
}

fn translate_key(event: &winit::event::KeyEvent, mods: Modifiers) -> Option<KeyEvent> {
    use keyboard::NamedKey as W;
    let key = match &event.logical_key {
        keyboard::Key::Named(named) => Key::Named(match named {
            W::ArrowLeft => NamedKey::ArrowLeft,
            W::ArrowRight => NamedKey::ArrowRight,
            W::ArrowUp => NamedKey::ArrowUp,
            W::ArrowDown => NamedKey::ArrowDown,
            W::Home => NamedKey::Home,
            W::End => NamedKey::End,
            W::PageUp => NamedKey::PageUp,
            W::PageDown => NamedKey::PageDown,
            W::Backspace => NamedKey::Backspace,
            W::Delete => NamedKey::Delete,
            W::Enter => NamedKey::Enter,
            W::Escape => NamedKey::Escape,
            W::Tab => NamedKey::Tab,
            W::Space => NamedKey::Space,
            W::F3 => NamedKey::F3,
            W::F5 => NamedKey::F5,
            W::F6 => NamedKey::F6,
            W::F10 => NamedKey::F10,
            W::ContextMenu => NamedKey::ContextMenu,
            W::F11 => NamedKey::F11,
            W::F12 => NamedKey::F12,
            _ => NamedKey::Other,
        }),
        keyboard::Key::Character(s) => Key::Character(s.to_string()),
        _ => return None,
    };
    let text = if mods.ctrl || mods.meta {
        None
    } else {
        event
            .text
            .as_ref()
            .map(|t| t.to_string())
            .filter(|t| !t.chars().any(char::is_control))
    };
    Some(KeyEvent {
        key,
        mods,
        text,
        repeat: event.repeat,
    })
}

impl ApplicationHandler<WakeUp> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if !self.windows.is_empty() {
            return;
        }
        // Reopen the previous session unless a URL was given.
        if self.options.url.is_none()
            && let Some(previous) = crate::profile::take_previous_session()
            && !previous.state.is_empty()
            && self.restore_session(event_loop, previous.state)
        {
            self.opened_at = Some(Instant::now());
            return;
        }
        match self.create_window(event_loop, NewWindow::default()) {
            Ok(state) => {
                state.window.request_redraw();
                self.windows.push(state);
                self.current = 0;
                self.opened_at = Some(Instant::now());
                // Present the first frame right away so the window appears,
                // then start the first tab's renderer.
                self.redraw();
                self.sync_tabs();
                trace(&self.options, "first tab navigating");
            }
            Err(e) => {
                self.error = Some(e);
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: WakeUp) {
        match event {
            WakeUp::Renderers => {
                self.poll_all();
                self.run_automation(event_loop);
            }
            WakeUp::Gpu => self.poll_gpu(),
            WakeUp::GpuReady => {
                for state in &mut self.windows {
                    if matches!(&state.surface, Presenter::Local(s) if s.is_cpu()) {
                        state.request_redraw();
                    }
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if self.pip_event(id, &event) || self.picker_event(id, &event) {
            return;
        }
        // A tab dragged between windows takes the pointer.
        if self.tab_move_event(event_loop, id, &event) {
            return;
        }
        let Some(index) = self.windows.iter().position(|w| w.id == id) else {
            return;
        };
        self.current = index;
        if let Some(state) = self.windows.get_mut(index)
            && let Some(a) = state.access.as_mut()
        {
            a.process_event(&state.window, &event);
        }
        match event {
            WindowEvent::CloseRequested => self.ask_to_close_window(event_loop, index),
            WindowEvent::Resized(size) => {
                if let Some(state) = self.windows.get_mut(self.current) {
                    match &mut state.surface {
                        Presenter::Local(s) => {
                            self.gpu.resize_surface(s, size.width, size.height);
                        }
                        Presenter::Remote(r) => r.resize((size.width, size.height)),
                    }
                    let scale = state.window.scale_factor();
                    state.shell.set_size(Size::new(
                        (f64::from(size.width) / scale) as f32,
                        (f64::from(size.height) / scale) as f32,
                    ));
                    state.shell.set_maximized(state.window.is_maximized());
                    state.window.request_redraw();
                }
                self.sync_tabs();
            }
            // `screenX`/`screenY` follow the window (and `screen` its monitor).
            WindowEvent::Moved(_) => self.sync_tabs(),
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                // A `Resized` event with the new physical size follows; update
                // the logical size now so layout uses the new factor.
                if let Some(state) = self.windows.get_mut(self.current) {
                    let size = state.window.inner_size();
                    state.shell.set_size(Size::new(
                        (f64::from(size.width) / scale_factor) as f32,
                        (f64::from(size.height) / scale_factor) as f32,
                    ));
                    state.window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::Occluded(occluded) => {
                if let Some(state) = self.windows.get_mut(self.current) {
                    state.occluded = occluded;
                }
            }
            // Windows makes up mouse input from touch and pen contacts: the
            // contacts come as `Touch` events.
            WindowEvent::CursorMoved { .. } | WindowEvent::MouseInput { .. }
                if touch::promoted_mouse() => {}
            WindowEvent::Touch(t) => self.touch(event_loop, t),
            // A locked pointer moves by raw deltas (`device_event`).
            WindowEvent::CursorMoved { .. } if pointer_lock::locked_tab(id).is_some() => {}
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(state) = self.windows.get_mut(self.current) {
                    state.cursor = position;
                }
                let pos = self.logical(position);
                self.input(event_loop, InputEvent::PointerMove(pos));
            }
            WindowEvent::CursorLeft { .. } => self.input(event_loop, InputEvent::PointerLeave),
            WindowEvent::MouseInput { state, button, .. } => {
                let Some(ws) = self.windows.get(self.current) else {
                    return;
                };
                let pos = self.logical(ws.cursor);
                let button = match button {
                    MouseButton::Left => PointerButton::Primary,
                    MouseButton::Right => PointerButton::Secondary,
                    MouseButton::Middle => PointerButton::Middle,
                    _ => PointerButton::Other,
                };
                let event = match state {
                    ElementState::Pressed => InputEvent::PointerDown { pos, button },
                    ElementState::Released => InputEvent::PointerUp { pos, button },
                };
                self.input(event_loop, event);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let Some(ws) = self.windows.get(self.current) else {
                    return;
                };
                let pos = self.logical(ws.cursor);
                let scale = ws.window.scale_factor() as f32;
                let (delta, precise) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => {
                        (Vec2::new(-x * WHEEL_LINE, -y * WHEEL_LINE), false)
                    }
                    MouseScrollDelta::PixelDelta(p) => (
                        Vec2::new(-(p.x as f32) / scale, -(p.y as f32) / scale),
                        true,
                    ),
                };
                self.input(
                    event_loop,
                    InputEvent::Wheel {
                        pos,
                        delta,
                        precise,
                    },
                );
            }
            WindowEvent::ModifiersChanged(m) => {
                self.input(event_loop, InputEvent::Modifiers(modifiers(m.state())));
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let mods = self
                    .windows
                    .get_mut(self.current)
                    .map(|s| s.shell.ui().modifiers())
                    .unwrap_or_default();
                if let Some(key) = translate_key(&event, mods) {
                    let input = if event.state == ElementState::Pressed {
                        InputEvent::Key(key)
                    } else {
                        InputEvent::KeyUp(key)
                    };
                    self.input(event_loop, input);
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => self.input(event_loop, InputEvent::Text(text)),
            // Files dragged from the system onto the window (a file input
            // under the pointer selects them).
            WindowEvent::DroppedFile(path) => {
                page::file_dropped(id, path);
                (self.waker)();
            }
            WindowEvent::Focused(focused) => {
                if let Some(state) = self.windows.get_mut(self.current) {
                    state.focused = focused;
                    if !focused {
                        pointer_lock::unlock(state, true);
                    }
                }
                self.input(event_loop, InputEvent::WindowFocus(focused));
            }
            _ => {}
        }
    }

    /// Raw mouse motion: the deltas of a locked pointer (Pointer Lock).
    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) {
        if let winit::event::DeviceEvent::MouseMotion { delta } = event
            && let Some(state) = self.windows.get_mut(self.current)
        {
            pointer_lock::motion(state, delta.0, delta.1);
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Renderers may have sent messages while we were busy.
        if self.wake_pending.load(Ordering::Acquire) {
            self.poll_all();
            self.run_automation(event_loop);
        }
        if self.gpu_wake_pending.load(Ordering::Acquire) {
            self.poll_gpu();
        }
        self.close_closable(event_loop);
        self.sync_accessibility(event_loop);
        self.run_devtools(event_loop);
        if self.windows.is_empty() {
            return;
        }
        let now = self.options.start.elapsed().as_secs_f64();
        let mut wake: Option<Instant> = None;
        if let (Some(ms), Some(opened)) = (self.options.exit_after_ms, self.opened_at) {
            let deadline = opened + Duration::from_millis(ms);
            if Instant::now() >= deadline {
                self.options.exit_after_ms = None;
                let frames: u64 = self.windows.iter().map(|w| w.frames).sum();
                eprintln!("rustomium: --exit-after elapsed, {frames} frames rendered");
                event_loop.exit();
                return;
            }
            wake = Some(deadline);
        }
        // Renderer liveness probes (see `Tab::next_probe`).
        let next_probe = |windows: &[WindowState]| {
            windows
                .iter()
                .flat_map(|w| w.tabs.iter())
                .filter_map(Tab::next_probe)
                .min()
        };
        if next_probe(&self.windows).is_some_and(|at| at <= Instant::now()) {
            self.poll_all();
        }
        if let Some(at) = next_probe(&self.windows) {
            let at = at.max(Instant::now() + Duration::from_millis(50));
            wake = Some(wake.map_or(at, |w| w.min(at)));
        }
        // A GPU process that stops answering is restarted.
        if let Some(at) = self.gpu_deadline() {
            if at <= Instant::now() {
                self.poll_gpu();
            }
            let at = at.max(Instant::now() + Duration::from_millis(50));
            wake = Some(wake.map_or(at, |w| w.min(at)));
        }
        self.update_visibility();
        self.refresh_bookmarks();
        // The pointer lock notice hides after a few seconds.
        if pointer_lock::notice_pending() {
            for state in &mut self.windows {
                let active = state
                    .shell
                    .tabs()
                    .get(state.shell.active_tab())
                    .map(|t| t.id);
                pointer_lock::sync(state, active);
            }
            let at = Instant::now() + Duration::from_millis(250);
            wake = Some(wake.map_or(at, |w| w.min(at)));
        }
        // The task manager samples while it is open (window/tasks.rs).
        if let Some(at) = self.tick_task_manager(event_loop) {
            wake = Some(wake.map_or(at, |w| w.min(at)));
        }
        // Tab audio indicators (UI-002), while there is audio about.
        if crate::media::audio_if_started().is_some() {
            for state in &mut self.windows {
                let ids: Vec<u64> = state.shell.tabs().iter().map(|t| t.id).collect();
                for id in ids {
                    state.shell.set_tab_audio(id, crate::media::tab_audio(id));
                }
            }
            if crate::media::indicators_active() {
                let at = Instant::now() + Duration::from_millis(250);
                wake = Some(wake.map_or(at, |w| w.min(at)));
            }
        }
        // Windows presented by the GPU process draw animations and videos
        // on its display clock (`GpuEvent::BeginFrame`): `ticks` says
        // whether one has something to draw in the next display frame.
        let paced = self.gpu_host.as_ref().is_some_and(|h| !h.given_up());
        let frame = self
            .gpu_host
            .as_ref()
            .filter(|_| paced)
            .map_or(1.0 / 60.0, |h| h.frame_interval().as_secs_f64());
        let mut ticks = false;
        // Video: draw again when a visible player has a new frame.
        for state in &mut self.windows {
            let minimized = state.window.is_minimized().unwrap_or(false);
            let active = state
                .shell
                .tabs()
                .get(state.shell.active_tab())
                .map(|t| t.id);
            let Some(tab) = state.tabs.iter().find(|t| Some(t.id) == active) else {
                continue;
            };
            if state.occluded || minimized || tab.video_players.is_empty() {
                continue;
            }
            if crate::video::poll(&tab.video_players) {
                state.request_redraw();
            }
            // The GPU process's display clock wakes the loop instead.
            if paced && matches!(state.surface, Presenter::Remote(_)) {
                ticks = true;
                continue;
            }
            let at = Instant::now() + VIDEO_POLL;
            wake = Some(wake.map_or(at, |w| w.min(at)));
        }
        self.run_picker(event_loop);
        if let Some(at) = self.run_pip(event_loop) {
            wake = Some(wake.map_or(at, |w| w.min(at)));
        }
        for state in &mut self.windows {
            state.shell.set_time(now);
            // Omnibox suggestions, once the user paused typing.
            crate::omnibox::answer(
                &mut state.shell,
                &self.options.search_template,
                state.partition,
            );
            if state.shell.needs_redraw() {
                state.request_redraw();
            }
            let animating = match &state.surface {
                Presenter::Remote(r) if paced => r.animating(Duration::from_secs_f64(frame)),
                _ => false,
            };
            if let Some(t) = state.shell.next_frame() {
                // Animations ask for "the next frame" relative to now; draw
                // when one is due within about a frame.
                let due = t <= now + frame;
                if due {
                    state.request_redraw();
                }
                // A frame right after another (an animation) follows the
                // GPU process's display clock; a single one (a caret
                // blink) is drawn at once.
                let clocked = animating && due;
                if !clocked {
                    let at = Instant::now() + Duration::from_secs_f64((t - now).max(0.0));
                    wake = Some(wake.map_or(at, |w| w.min(at)));
                }
                ticks |= clocked;
            }
            // Frames that keep coming (an animation in the page, a frame
            // waiting) follow the display clock too.
            if let Presenter::Remote(r) = &state.surface {
                ticks |= animating || r.waiting_for_tick();
            }
        }
        if let Some(host) = self.gpu_host.as_mut() {
            host.want_begin_frames(ticks);
        }
        event_loop.set_control_flow(match wake {
            Some(at) => ControlFlow::WaitUntil(at),
            None => ControlFlow::Wait,
        });
    }
}
