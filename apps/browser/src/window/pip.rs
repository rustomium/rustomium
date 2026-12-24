//! The Picture-in-Picture window (<https://w3c.github.io/picture-in-picture/>):
//! a small window without a frame that stays on top and shows the frames of
//! one video, with buttons while the pointer is over it: play/pause, back
//! to the tab, close. One at a time in the browser. It is dragged and
//! resized with the pointer, and drawn on the CPU here (never in the GPU
//! process: it is small, and nothing but the video changes).

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use rustomium_bindings::pip::{PipEvent, PipVideo};
use rustomium_gfx::{
    Color, DisplayList, FillRule, ImageSmoothing, Insets, Path, Rect, RenderPath, WindowRenderer,
    WindowSurface,
};
use rustomium_renderer::protocol::PageReply;
use rustomium_ui::icons::{Icon, draw_icon};
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key, NamedKey};
use winit::window::{CursorIcon, ResizeDirection, Window, WindowId, WindowLevel};

use super::{App, VIDEO_POLL};

/// The largest size it opens with, and the smallest it can have (CSS px).
const LARGEST: (f32, f32) = (420.0, 300.0);
const SMALLEST: (f32, f32) = (180.0, 100.0);
/// Its distance from the corner of the screen (the task bar is there).
const MARGIN: f64 = 24.0;
const TASK_BAR: f64 = 48.0;
/// How near to its edge the pointer resizes it.
const EDGE: f32 = 7.0;

/// A page's message, for the event loop.
enum Message {
    /// Show this video; answered under `id`.
    Open {
        tab: u64,
        renderer: u64,
        id: u64,
        video: PipVideo,
    },
    /// The video now, or none any more.
    State {
        renderer: u64,
        video: Option<PipVideo>,
    },
    /// The tab went to another page, or closed.
    Gone { tab: u64 },
}

thread_local! {
    // The UI thread's.
    static MESSAGES: RefCell<Vec<Message>> = const { RefCell::new(Vec::new()) };
}

/// The browser has windows (it is not headless).
static AVAILABLE: AtomicBool = AtomicBool::new(false);

pub(super) fn set_available() {
    AVAILABLE.store(true, Ordering::Relaxed);
}

/// Whether videos can have a window.
pub(crate) fn available() -> bool {
    AVAILABLE.load(Ordering::Relaxed)
}

fn push(m: Message) {
    MESSAGES.with(|q| q.borrow_mut().push(m));
}

/// The document of `renderer` in `tab` wants a window for its video.
pub(crate) fn open(tab: u64, renderer: u64, id: u64, video: PipVideo) {
    push(Message::Open {
        tab,
        renderer,
        id,
        video,
    });
}

/// What `renderer` says about the video in the window (`None`: close it).
pub(crate) fn state(renderer: u64, video: Option<PipVideo>) {
    push(Message::State { renderer, video });
}

/// The document of `tab` is gone.
pub(crate) fn gone(tab: u64) {
    push(Message::Gone { tab });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Button {
    Toggle,
    Back,
    Close,
}

pub(super) struct PipWindow {
    window: Arc<Window>,
    gpu: WindowRenderer,
    surface: WindowSurface,
    tab: u64,
    renderer: u64,
    video: PipVideo,
    /// The pointer, in CSS px, and whether it is still over the window.
    pointer: (f32, f32),
    over: bool,
    pressed: Option<Button>,
    /// Number of the frame drawn last.
    drawn: Option<u64>,
    /// The size the page knows.
    told: (u32, u32),
    shown: bool,
}

/// The size a video of `video`'s proportions opens with.
fn opening_size(video: &PipVideo) -> (f32, f32) {
    let (w, h) = (video.width.max(1) as f32, video.height.max(1) as f32);
    let s = (LARGEST.0 / w).min(LARGEST.1 / h);
    ((w * s).max(SMALLEST.0), (h * s).max(SMALLEST.1))
}

/// Where a `video` is drawn in a window of `size`: whole, centred.
fn fit(video: &PipVideo, size: (f32, f32)) -> Rect {
    let (w, h) = (video.width.max(1) as f32, video.height.max(1) as f32);
    let s = (size.0 / w).min(size.1 / h);
    let (w, h) = (w * s, h * s);
    Rect::from_xywh((size.0 - w) / 2.0, (size.1 - h) / 2.0, w, h)
}

fn button_rect(button: Button, size: (f32, f32)) -> Rect {
    match button {
        Button::Toggle => Rect::from_xywh(size.0 / 2.0 - 24.0, size.1 / 2.0 - 24.0, 48.0, 48.0),
        Button::Back => Rect::from_xywh(10.0, 10.0, 28.0, 28.0),
        Button::Close => Rect::from_xywh(size.0 - 38.0, 10.0, 28.0, 28.0),
    }
}

fn button_at(at: (f32, f32), size: (f32, f32)) -> Option<Button> {
    [Button::Close, Button::Back, Button::Toggle]
        .into_iter()
        .find(|b| {
            let r = button_rect(*b, size);
            at.0 >= r.x0 && at.0 < r.x1 && at.1 >= r.y0 && at.1 < r.y1
        })
}

/// The edge or corner at `at` that resizes the window.
fn edge_at(at: (f32, f32), size: (f32, f32)) -> Option<ResizeDirection> {
    let (west, east) = (at.0 < EDGE, at.0 >= size.0 - EDGE);
    let (north, south) = (at.1 < EDGE, at.1 >= size.1 - EDGE);
    Some(match (north, south, west, east) {
        (true, _, true, _) => ResizeDirection::NorthWest,
        (true, _, _, true) => ResizeDirection::NorthEast,
        (_, true, true, _) => ResizeDirection::SouthWest,
        (_, true, _, true) => ResizeDirection::SouthEast,
        (true, ..) => ResizeDirection::North,
        (_, true, ..) => ResizeDirection::South,
        (_, _, true, _) => ResizeDirection::West,
        (_, _, _, true) => ResizeDirection::East,
        _ => return None,
    })
}

/// What the window shows.
fn paint(video: &PipVideo, size: (f32, f32), pointer: Option<(f32, f32)>) -> DisplayList {
    let mut list = DisplayList::new();
    list.fill_rect(Rect::from_xywh(0.0, 0.0, size.0, size.1), Color::BLACK);
    if video.player != 0 {
        let natural = (video.width.max(1), video.height.max(1));
        list.video(
            video.player,
            fit(video, size),
            Rect::from_xywh(0.0, 0.0, natural.0 as f32, natural.1 as f32),
            natural,
            ImageSmoothing::Smooth,
        );
    }
    let Some(at) = pointer else {
        return list;
    };
    let white = Color::WHITE;
    list.fill_rect(
        Rect::from_xywh(0.0, 0.0, size.0, size.1),
        Color::rgba(0, 0, 0, 90),
    );
    let hot = button_at(at, size);
    for b in [Button::Toggle, Button::Back, Button::Close] {
        let r = button_rect(b, size);
        let shade = if hot == Some(b) { 190 } else { 120 };
        list.fill_rounded_rect(r, r.width() / 2.0, Color::rgba(20, 20, 20, shade));
        let c = r.center();
        match b {
            Button::Close => {
                draw_icon(&mut list, Icon::Close, r.inset(Insets::uniform(5.0)), white)
            }
            Button::Back => draw_icon(
                &mut list,
                Icon::Restore,
                r.inset(Insets::uniform(5.0)),
                white,
            ),
            Button::Toggle if video.paused => {
                let mut p = Path::new();
                p.move_to(c.x - 6.0, c.y - 10.0);
                p.line_to(c.x + 11.0, c.y);
                p.line_to(c.x - 6.0, c.y + 10.0);
                p.close();
                list.fill_path(p, FillRule::NonZero, white);
            }
            Button::Toggle => {
                for x in [c.x - 8.0, c.x + 3.0] {
                    list.fill_rect(Rect::from_xywh(x, c.y - 9.0, 5.0, 18.0), white);
                }
            }
        }
    }
    list
}

impl PipWindow {
    fn open(
        event_loop: &ActiveEventLoop,
        beside: Option<&Window>,
        (tab, renderer): (u64, u64),
        video: PipVideo,
    ) -> Result<PipWindow, String> {
        let (w, h) = opening_size(&video);
        let mut attributes = Window::default_attributes()
            .with_title("Picture-in-Picture")
            .with_inner_size(LogicalSize::new(w, h))
            .with_min_inner_size(LogicalSize::new(SMALLEST.0, SMALLEST.1))
            .with_decorations(false)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_active(false)
            .with_visible(false);
        #[cfg(windows)]
        {
            use winit::platform::windows::WindowAttributesExtWindows;
            attributes = attributes
                .with_undecorated_shadow(true)
                .with_skip_taskbar(true);
        }
        // The corner of the browser window's screen.
        if let Some(m) = beside.and_then(Window::current_monitor) {
            let (at, size, scale) = (m.position(), m.size(), m.scale_factor());
            let x = f64::from(size.width) - (f64::from(w) + MARGIN) * scale;
            let y = f64::from(size.height) - (f64::from(h) + MARGIN + TASK_BAR) * scale;
            attributes = attributes.with_position(PhysicalPosition::new(
                at.x + x.max(0.0) as i32,
                at.y + y.max(0.0) as i32,
            ));
        }
        let window = event_loop
            .create_window(attributes)
            .map_err(|e| format!("cannot create the window: {e}"))?;
        let window = Arc::new(window);
        let mut gpu = WindowRenderer::new(RenderPath::Cpu);
        let size = window.inner_size();
        let surface = gpu
            .create_surface(window.clone(), size.width, size.height)
            .map_err(|e| format!("cannot draw: {e}"))?;
        let mut pip = PipWindow {
            window,
            gpu,
            surface,
            tab,
            renderer,
            video,
            pointer: (-1.0, -1.0),
            over: false,
            pressed: None,
            drawn: None,
            told: (0, 0),
            shown: false,
        };
        pip.told = pip.css_size();
        Ok(pip)
    }

    fn size(&self) -> (f32, f32) {
        let s = self.window.inner_size();
        let scale = self.window.scale_factor();
        (
            (f64::from(s.width) / scale) as f32,
            (f64::from(s.height) / scale) as f32,
        )
    }

    fn css_size(&self) -> (u32, u32) {
        let (w, h) = self.size();
        (w.round() as u32, h.round() as u32)
    }

    fn draw(&mut self) {
        let list = paint(&self.video, self.size(), self.over.then_some(self.pointer));
        let scale = self.window.scale_factor() as f32;
        self.drawn = crate::video::frame_number(self.video.player);
        if let Err(e) = self.gpu.render_with_videos(
            &mut self.surface,
            &list,
            scale,
            Color::BLACK,
            &crate::video::Frames,
        ) {
            eprintln!("rustomium: Picture-in-Picture: {e}");
        }
        if !std::mem::replace(&mut self.shown, true) {
            self.window.set_visible(true);
        }
    }

    /// Handles an event; the button that was clicked.
    fn event(&mut self, event: &WindowEvent) -> Option<Button> {
        match event {
            WindowEvent::CloseRequested => return Some(Button::Close),
            WindowEvent::RedrawRequested => self.draw(),
            WindowEvent::Resized(s) => {
                self.gpu
                    .resize_surface(&mut self.surface, s.width, s.height);
                self.window.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { .. } => self.window.request_redraw(),
            WindowEvent::CursorMoved { position, .. } => {
                let scale = self.window.scale_factor();
                let at = ((position.x / scale) as f32, (position.y / scale) as f32);
                self.pointer = at;
                self.over = true;
                let size = self.size();
                self.window.set_cursor(match edge_at(at, size) {
                    Some(d) => d.into(),
                    None if button_at(at, size).is_some() => CursorIcon::Pointer,
                    None => CursorIcon::Default,
                });
                self.window.request_redraw();
            }
            WindowEvent::CursorLeft { .. } => {
                self.over = false;
                self.window.request_redraw();
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                let at = self.pointer;
                let size = self.size();
                let button = button_at(at, size);
                if *state == ElementState::Released {
                    return self.pressed.take().filter(|b| button == Some(*b));
                }
                self.pressed = button;
                if button.is_none() {
                    let _ = match edge_at(at, size) {
                        Some(d) => self.window.drag_resize_window(d),
                        None => self.window.drag_window(),
                    };
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                return match event.logical_key {
                    Key::Named(NamedKey::Space) => Some(Button::Toggle),
                    Key::Named(NamedKey::Escape) => Some(Button::Close),
                    _ => None,
                };
            }
            _ => {}
        }
        None
    }
}

impl App {
    /// An event of the Picture-in-Picture window; `false`: of another one.
    pub(super) fn pip_event(&mut self, id: WindowId, event: &WindowEvent) -> bool {
        let Some(pip) = self.pip.as_mut().filter(|p| p.window.id() == id) else {
            return false;
        };
        match pip.event(event) {
            Some(Button::Toggle) => {
                let to = (pip.tab, pip.renderer);
                self.pip_tell(to, 0, PipEvent::Toggle);
            }
            Some(Button::Close) => self.close_pip(true),
            Some(Button::Back) => {
                let tab = pip.tab;
                self.close_pip(false);
                crate::devtools::Browser::activate_tab(self, tab);
            }
            None => {}
        }
        true
    }

    fn pip_tell(&mut self, (tab, renderer): (u64, u64), id: u64, event: PipEvent) -> bool {
        self.windows
            .iter_mut()
            .flat_map(|w| w.tabs.iter_mut())
            .find(|t| t.id == tab)
            .is_some_and(|t| t.reply_to_renderer(renderer, id, PageReply::PictureInPicture(event)))
    }

    /// Closes the window, and tells its page.
    fn close_pip(&mut self, pause: bool) {
        if let Some(pip) = self.pip.take() {
            self.pip_tell((pip.tab, pip.renderer), 0, PipEvent::Closed { pause });
        }
    }

    /// Does what the pages asked, and draws the window again when its video
    /// has a new frame. Returns when it wants to be called again.
    pub(super) fn run_pip(&mut self, event_loop: &ActiveEventLoop) -> Option<Instant> {
        for m in MESSAGES.with(|q| std::mem::take(&mut *q.borrow_mut())) {
            match m {
                Message::Open {
                    tab,
                    renderer,
                    id,
                    video,
                } => {
                    let to = (tab, renderer);
                    if !crate::video::owned(renderer, video.player) {
                        self.pip_tell(to, id, PipEvent::Refused);
                        continue;
                    }
                    // (The same page's: its document knows.)
                    let same = self.pip.as_ref().is_some_and(|p| (p.tab, p.renderer) == to);
                    if same {
                        self.pip = None;
                    } else {
                        self.close_pip(false);
                    }
                    let beside = self
                        .windows
                        .iter()
                        .find(|w| w.tabs.iter().any(|t| t.id == tab))
                        .map(|w| &*w.window);
                    match PipWindow::open(event_loop, beside, to, video) {
                        Ok(mut pip) => {
                            let (w, h) = pip.told;
                            // (Hidden until it has a picture.)
                            pip.draw();
                            if self.pip_tell(to, id, PipEvent::Opened(w, h)) {
                                self.pip = Some(pip);
                            }
                        }
                        Err(e) => {
                            eprintln!("rustomium: Picture-in-Picture: {e}");
                            self.pip_tell(to, id, PipEvent::Refused);
                        }
                    }
                }
                Message::State { renderer, video } => {
                    let Some(pip) = self.pip.as_mut().filter(|p| p.renderer == renderer) else {
                        continue;
                    };
                    match video {
                        Some(v) if v.player == 0 || crate::video::owned(renderer, v.player) => {
                            pip.video = v;
                            pip.window.request_redraw();
                        }
                        _ => self.pip = None,
                    }
                }
                Message::Gone { tab } => {
                    if self.pip.as_ref().is_some_and(|p| p.tab == tab) {
                        self.pip = None;
                    }
                }
            }
        }
        let pip = self.pip.as_mut()?;
        // Its renderer ended (a crash, a frame that went away).
        let to = (pip.tab, pip.renderer);
        let size = pip.css_size();
        let alive = self
            .windows
            .iter()
            .flat_map(|w| w.tabs.iter())
            .any(|t| t.id == to.0 && t.owns_renderer(to.1));
        if !alive {
            self.pip = None;
            return None;
        }
        if size != pip.told && size.0 > 0 {
            pip.told = size;
            self.pip_tell(to, 0, PipEvent::Resized(size.0, size.1));
        }
        let pip = self.pip.as_mut()?;
        let player = pip.video.player;
        if crate::video::poll(&[player]) {
            // (The page's own picture of it changes too.)
            for w in &mut self.windows {
                if w.tabs.iter().any(|t| t.video_players.contains(&player)) {
                    w.request_redraw();
                }
            }
        }
        if crate::video::frame_number(player) != pip.drawn {
            pip.window.request_redraw();
        }
        (player != 0 && !pip.video.paused).then(|| Instant::now() + VIDEO_POLL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(width: u32, height: u32) -> PipVideo {
        PipVideo {
            player: 1,
            width,
            height,
            paused: false,
        }
    }

    #[test]
    fn it_opens_with_the_proportions_of_the_video() {
        let (w, h) = opening_size(&video(1920, 1080));
        assert!((w - 420.0).abs() < 0.5 && (h - 236.25).abs() < 0.5);
        let (w, h) = opening_size(&video(1080, 1920));
        assert!(h <= LARGEST.1 && w >= SMALLEST.0);
        let r = fit(&video(200, 100), (400.0, 400.0));
        assert_eq!((r.x0, r.y0, r.x1, r.y1), (0.0, 100.0, 400.0, 300.0));
    }

    #[test]
    fn the_pointer_finds_buttons_and_edges() {
        let size = (400.0, 200.0);
        assert_eq!(button_at((200.0, 100.0), size), Some(Button::Toggle));
        assert_eq!(button_at((380.0, 20.0), size), Some(Button::Close));
        assert_eq!(button_at((20.0, 20.0), size), Some(Button::Back));
        assert_eq!(button_at((100.0, 100.0), size), None);
        assert_eq!(edge_at((2.0, 2.0), size), Some(ResizeDirection::NorthWest));
        assert_eq!(edge_at((399.0, 100.0), size), Some(ResizeDirection::East));
        assert_eq!(edge_at((200.0, 100.0), size), None);
    }

    #[test]
    fn buttons_show_only_under_the_pointer() {
        let still = paint(&video(320, 180), (320.0, 180.0), None).items().len();
        let over = paint(&video(320, 180), (320.0, 180.0), Some((5.0, 5.0)));
        assert_eq!(still, 2);
        assert!(over.items().len() > still + 5);
        assert_eq!(over.video_players(), [1]);
    }
}
