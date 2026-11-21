//! A minimal browser window: a winit event loop, a wgpu surface, and a
//! `WebView` drawn into it with Vello.
//!
//! ```sh
//! cargo run -p rustomium-webview --example winit_browser -- https://example.com
//! ```
//!
//! Scroll with the wheel or the keyboard, click links, type into forms.
//! Alt+Left / Alt+Right go back / forward, F5 reloads. Set
//! `RUSTOMIUM_EXAMPLE_EXIT_AFTER_MS` to close the window automatically.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rustomium_webview::{
    Cursor, KeyboardEvent, Modifiers, MouseButton, WebView, WebViewEvent, WebViewOptions, wgpu,
};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, Ime, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Window, WindowId};

/// The window's GPU state.
struct Gpu {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
}

struct App {
    url: String,
    /// Wakes the event loop when the web view has news (from its threads).
    proxy: EventLoopProxy<()>,
    window: Option<Arc<Window>>,
    gpu: Option<Gpu>,
    view: Option<WebView>,
    pointer: (f32, f32),
    mods: ModifiersState,
    exit_at: Option<Instant>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "https://example.com/".into());
    let event_loop = EventLoop::<()>::with_user_event().build()?;
    let exit_at = std::env::var("RUSTOMIUM_EXAMPLE_EXIT_AFTER_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(|ms| Instant::now() + Duration::from_millis(ms));
    let mut app = App {
        url,
        proxy: event_loop.create_proxy(),
        window: None,
        gpu: None,
        view: None,
        pointer: (0.0, 0.0),
        mods: ModifiersState::empty(),
        exit_at,
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}

impl App {
    fn create(&mut self, el: &ActiveEventLoop) -> Result<(), Box<dyn std::error::Error>> {
        let attrs = Window::default_attributes().with_title("rustOmium web view");
        let window = Arc::new(el.create_window(attrs)?);
        window.set_ime_allowed(true);
        let size = window.inner_size();
        let scale = window.scale_factor() as f32;

        // A plain wgpu setup; a non-sRGB surface format, as Vello expects.
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            display: None,
            backends: wgpu::Backends::from_env().unwrap_or_default(),
            flags: wgpu::InstanceFlags::from_build_config().with_env(),
            memory_budget_thresholds: Default::default(),
            backend_options: wgpu::BackendOptions::from_env_or_default(),
        });
        let surface = instance.create_surface(window.clone())?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            compatible_surface: Some(&surface),
            ..Default::default()
        }))?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))?;
        let format = surface
            .get_capabilities(&adapter)
            .formats
            .into_iter()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .ok_or("no non-sRGB surface format")?;
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::AutoVsync,
            color_space: wgpu::SurfaceColorSpace::Auto,
            desired_maximum_frame_latency: 2,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
        };
        surface.configure(&device, &config);

        // The web view: CSS px size = physical size / scale factor.
        let proxy = self.proxy.clone();
        let mut view = WebView::new(WebViewOptions {
            size: (size.width as f32 / scale, size.height as f32 / scale),
            device_pixel_ratio: scale,
            waker: Some(Arc::new(move || {
                let _ = proxy.send_event(());
            })),
            ..WebViewOptions::default()
        })?;
        view.load_url(&self.url)?;

        self.window = Some(window);
        self.gpu = Some(Gpu {
            surface,
            device,
            queue,
            config,
        });
        self.view = Some(view);
        Ok(())
    }

    /// Handles the web view's events (title, cursor, redraws).
    fn pump(&mut self) {
        let (Some(view), Some(window)) = (self.view.as_mut(), self.window.as_ref()) else {
            return;
        };
        for event in view.poll_events() {
            match event {
                WebViewEvent::FrameReady => window.request_redraw(),
                WebViewEvent::TitleChanged(t) => window.set_title(&format!("{t} — rustOmium")),
                WebViewEvent::CursorChanged(c) => window.set_cursor(cursor_icon(c)),
                WebViewEvent::NewWindowRequested { url, .. } => {
                    let _ = view.load_url(&url); // single window: open in place
                }
                WebViewEvent::LoadFailed { url } => eprintln!("failed to load {url}"),
                _ => {}
            }
        }
    }

    fn redraw(&mut self) {
        let (Some(view), Some(gpu)) = (self.view.as_mut(), self.gpu.as_mut()) else {
            return;
        };
        let frame = match gpu.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t)
            | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            _ => {
                gpu.surface.configure(&gpu.device, &gpu.config);
                return;
            }
        };
        if let Err(e) = view.render_to_texture(&gpu.device, &gpu.queue, &frame.texture) {
            eprintln!("render error: {e}");
        }
        gpu.queue.present(frame);
    }
}

impl ApplicationHandler<()> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.window.is_none()
            && let Err(e) = self.create(el)
        {
            eprintln!("cannot open the window: {e}");
            el.exit();
        }
    }

    fn user_event(&mut self, _el: &ActiveEventLoop, (): ()) {
        self.pump();
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let scale = self.window.as_ref().map_or(1.0, |w| w.scale_factor()) as f32;
        let mods = modifiers(self.mods);
        let Some(view) = self.view.as_mut() else {
            return;
        };
        match event {
            WindowEvent::CloseRequested => el.exit(),
            WindowEvent::Resized(size) => {
                if let Some(gpu) = self.gpu.as_mut() {
                    gpu.config.width = size.width.max(1);
                    gpu.config.height = size.height.max(1);
                    gpu.surface.configure(&gpu.device, &gpu.config);
                }
                view.resize(size.width as f32 / scale, size.height as f32 / scale);
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                view.set_device_pixel_ratio(scale_factor as f32);
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.pointer = (position.x as f32 / scale, position.y as f32 / scale);
                view.mouse_move(self.pointer.0, self.pointer.1);
            }
            WindowEvent::CursorLeft { .. } => view.mouse_leave(),
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    winit::event::MouseButton::Left => MouseButton::Primary,
                    winit::event::MouseButton::Middle => MouseButton::Middle,
                    winit::event::MouseButton::Right => MouseButton::Secondary,
                    winit::event::MouseButton::Back => return view.go_back(),
                    winit::event::MouseButton::Forward => return view.go_forward(),
                    winit::event::MouseButton::Other(_) => return,
                };
                let (x, y) = self.pointer;
                match state {
                    ElementState::Pressed => view.mouse_down(x, y, button, mods),
                    ElementState::Released => view.mouse_up(x, y, button, mods),
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                // winit: positive y = scroll up; the web view: positive = down.
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (-x * 40.0, -y * 40.0),
                    MouseScrollDelta::PixelDelta(p) => (-p.x as f32 / scale, -p.y as f32 / scale),
                };
                view.mouse_wheel(self.pointer.0, self.pointer.1, dx, dy, mods);
            }
            WindowEvent::ModifiersChanged(m) => self.mods = m.state(),
            WindowEvent::KeyboardInput { event, .. } => {
                let pressed = event.state == ElementState::Pressed;
                match (&event.logical_key, self.mods.alt_key()) {
                    (Key::Named(NamedKey::ArrowLeft), true) if pressed => return view.go_back(),
                    (Key::Named(NamedKey::ArrowRight), true) if pressed => {
                        return view.go_forward();
                    }
                    (Key::Named(NamedKey::F5), _) if pressed => return view.reload(),
                    _ => {}
                }
                let Some(mut key) = keyboard_event(&event.logical_key, event.text.as_deref())
                else {
                    return;
                };
                key.modifiers = mods;
                key.repeat = event.repeat;
                if pressed {
                    view.key_down(key);
                } else {
                    view.key_up(key);
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => view.text_input(&text),
            WindowEvent::Focused(true) => view.focus(),
            WindowEvent::Focused(false) => view.blur(),
            WindowEvent::RedrawRequested => self.redraw(),
            _ => {}
        }
        self.pump();
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        // Pick up anything that arrived without a waker call (cheap).
        self.pump();
        match self.exit_at {
            Some(t) if Instant::now() >= t => el.exit(),
            Some(t) => el.set_control_flow(ControlFlow::WaitUntil(t)),
            None => el.set_control_flow(ControlFlow::Wait),
        }
    }
}

/// The DOM key event for a winit key (`None` for keys pages do not see).
fn keyboard_event(key: &Key, text: Option<&str>) -> Option<KeyboardEvent> {
    let name = match key {
        Key::Character(s) => return Some(KeyboardEvent::new(s.as_str())),
        Key::Named(NamedKey::Space) => return Some(KeyboardEvent::new(" ")),
        Key::Named(n) => match n {
            NamedKey::Enter => "Enter",
            NamedKey::Tab => "Tab",
            NamedKey::Backspace => "Backspace",
            NamedKey::Delete => "Delete",
            NamedKey::Escape => "Escape",
            NamedKey::ArrowLeft => "ArrowLeft",
            NamedKey::ArrowRight => "ArrowRight",
            NamedKey::ArrowUp => "ArrowUp",
            NamedKey::ArrowDown => "ArrowDown",
            NamedKey::Home => "Home",
            NamedKey::End => "End",
            NamedKey::PageUp => "PageUp",
            NamedKey::PageDown => "PageDown",
            _ => return None,
        },
        _ => return None,
    };
    let _ = text; // named keys carry no text for the page
    Some(KeyboardEvent::new(name))
}

fn modifiers(m: ModifiersState) -> Modifiers {
    Modifiers {
        command: if cfg!(target_os = "macos") {
            m.super_key()
        } else {
            m.control_key()
        },
        shift: m.shift_key(),
        ctrl: m.control_key(),
        alt: m.alt_key(),
        meta: m.super_key(),
    }
}

fn cursor_icon(c: Cursor) -> CursorIcon {
    match c {
        Cursor::Pointer => CursorIcon::Pointer,
        Cursor::Text => CursorIcon::Text,
        Cursor::VerticalText => CursorIcon::VerticalText,
        Cursor::Wait => CursorIcon::Wait,
        Cursor::Progress => CursorIcon::Progress,
        Cursor::Crosshair => CursorIcon::Crosshair,
        Cursor::Move => CursorIcon::Move,
        Cursor::NotAllowed => CursorIcon::NotAllowed,
        Cursor::Grab => CursorIcon::Grab,
        Cursor::Grabbing => CursorIcon::Grabbing,
        Cursor::ResizeEw => CursorIcon::EwResize,
        Cursor::ResizeNs => CursorIcon::NsResize,
        Cursor::ResizeNesw => CursorIcon::NeswResize,
        Cursor::ResizeNwse => CursorIcon::NwseResize,
        Cursor::Help => CursorIcon::Help,
        _ => CursorIcon::Default,
    }
}
