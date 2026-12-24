//! The colour picker of `EyeDropper`
//! (<https://wicg.github.io/eyedropper-api/>): a window over all screens
//! that shows a still of them, with the pixels under the pointer enlarged
//! beside it. A click picks the pixel, Esc or another button gives up. The
//! page gets that one colour and nothing else; the still never leaves this
//! process. Windows only.

use std::cell::RefCell;
use std::sync::Arc;

use rustomium_gfx::{Color, DisplayList, Image, Rect, RenderPath, WindowRenderer, WindowSurface};
use rustomium_renderer::protocol::PageReply;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key, NamedKey};
use winit::window::{CursorIcon, Window, WindowId, WindowLevel};

use super::App;

/// The pixels each way from the pointer that the lens shows, and how large
/// each is.
const REACH: i32 = 7;
const ZOOM: f32 = 12.0;
/// Between the pointer and the lens.
const GAP: f32 = 24.0;

/// The screens as they are: RGBA pixels, from the top left corner `at`.
pub(super) struct Still {
    at: (i32, i32),
    size: (u32, u32),
    pixels: Arc<Vec<u8>>,
}

impl Still {
    fn pixel(&self, x: i32, y: i32) -> Option<[u8; 3]> {
        let (w, h) = (self.size.0 as i32, self.size.1 as i32);
        if !(0..w).contains(&x) || !(0..h).contains(&y) {
            return None;
        }
        let i = (y as usize * w as usize + x as usize) * 4;
        self.pixels.get(i..i + 3)?.try_into().ok()
    }
}

enum Message {
    /// The page of `tab` (its request `id`) wants a colour.
    Open { tab: u64, id: u64 },
    /// It does not any more, or it is gone.
    Stop { tab: u64 },
}

thread_local! {
    // The UI thread's.
    static MESSAGES: RefCell<Vec<Message>> = const { RefCell::new(Vec::new()) };
}

/// Whether colours can be picked.
pub(crate) fn available() -> bool {
    cfg!(windows) && super::pip::available()
}

pub(super) fn open(tab: u64, id: u64) {
    MESSAGES.with(|q| q.borrow_mut().push(Message::Open { tab, id }));
}

pub(super) fn stop(tab: u64) {
    MESSAGES.with(|q| q.borrow_mut().push(Message::Stop { tab }));
}

pub(super) struct Picker {
    window: Arc<Window>,
    gpu: WindowRenderer,
    surface: WindowSurface,
    still: Still,
    image: Image,
    tab: u64,
    id: u64,
    /// In physical pixels of the still.
    pointer: Option<(i32, i32)>,
    focused: bool,
}

/// What the window shows, in physical pixels.
fn paint(still: &Still, image: &Image, pointer: Option<(i32, i32)>) -> DisplayList {
    let mut list = DisplayList::new();
    let (w, h) = (still.size.0 as f32, still.size.1 as f32);
    list.image(image.clone(), Rect::from_xywh(0.0, 0.0, w, h));
    let Some((x, y)) = pointer else {
        return list;
    };
    let side = (2 * REACH + 1) as f32 * ZOOM;
    // (Beside the pointer, on the side with room.)
    let beside = |at: i32, limit: f32| {
        let after = at as f32 + GAP;
        if after + side + 2.0 > limit {
            at as f32 - GAP - side
        } else {
            after
        }
    };
    let (left, top) = (beside(x, w), beside(y, h));
    let lens = Rect::from_xywh(left, top, side, side);
    let frame = |r: Rect, by: f32| {
        Rect::from_xywh(
            r.x0 - by,
            r.y0 - by,
            r.width() + 2.0 * by,
            r.height() + 2.0 * by,
        )
    };
    list.fill_rect(frame(lens, 3.0), Color::rgb(30, 30, 30));
    list.fill_rect(frame(lens, 2.0), Color::WHITE);
    for dy in -REACH..=REACH {
        for dx in -REACH..=REACH {
            let [r, g, b] = still.pixel(x + dx, y + dy).unwrap_or([0; 3]);
            let at = (
                left + (dx + REACH) as f32 * ZOOM,
                top + (dy + REACH) as f32 * ZOOM,
            );
            list.fill_rect(Rect::from_xywh(at.0, at.1, ZOOM, ZOOM), Color::rgb(r, g, b));
        }
    }
    // The pixel a click picks.
    let here = Rect::from_xywh(
        left + REACH as f32 * ZOOM,
        top + REACH as f32 * ZOOM,
        ZOOM,
        ZOOM,
    );
    let [r, g, b] = still.pixel(x, y).unwrap_or([0; 3]);
    list.fill_rect(frame(here, 3.0), Color::rgb(30, 30, 30));
    list.fill_rect(frame(here, 2.0), Color::WHITE);
    list.fill_rect(here, Color::rgb(r, g, b));
    list
}

/// `#rrggbb`.
fn hex([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

impl Picker {
    fn open(event_loop: &ActiveEventLoop, tab: u64, id: u64) -> Result<Picker, String> {
        let still = os::still().ok_or("no picture of the screens")?;
        let size = PhysicalSize::new(still.size.0, still.size.1);
        let mut attributes = Window::default_attributes()
            .with_title("Pick a colour")
            .with_inner_size(size)
            .with_position(PhysicalPosition::new(still.at.0, still.at.1))
            .with_decorations(false)
            .with_resizable(false)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_visible(false);
        #[cfg(windows)]
        {
            use winit::platform::windows::WindowAttributesExtWindows;
            attributes = attributes.with_skip_taskbar(true);
        }
        let window = event_loop
            .create_window(attributes)
            .map_err(|e| format!("cannot create the window: {e}"))?;
        let window = Arc::new(window);
        // (Its screen may have another scale than the one it was made for.)
        let _ = window.request_inner_size(size);
        window.set_cursor(CursorIcon::Crosshair);
        let mut gpu = WindowRenderer::new(RenderPath::Cpu);
        let surface = gpu
            .create_surface(window.clone(), size.width, size.height)
            .map_err(|e| format!("cannot draw: {e}"))?;
        let image = Image::from_shared_rgba(still.pixels.clone(), size.width, size.height);
        let mut picker = Picker {
            window,
            gpu,
            surface,
            still,
            image,
            tab,
            id,
            pointer: None,
            focused: false,
        };
        picker.draw();
        picker.window.set_visible(true);
        picker.window.focus_window();
        Ok(picker)
    }

    fn draw(&mut self) {
        let list = paint(&self.still, &self.image, self.pointer);
        if let Err(e) = self.gpu.render(&mut self.surface, &list, 1.0, Color::BLACK) {
            eprintln!("rustomium: colour picker: {e}");
        }
    }

    /// Handles an event; the outcome, when there is one.
    fn event(&mut self, event: &WindowEvent) -> Option<Option<[u8; 3]>> {
        match event {
            WindowEvent::CloseRequested => return Some(None),
            WindowEvent::RedrawRequested => self.draw(),
            WindowEvent::Resized(s) => {
                self.gpu
                    .resize_surface(&mut self.surface, s.width, s.height);
                self.window.request_redraw();
            }
            WindowEvent::Focused(true) => self.focused = true,
            // (Another window came to the front.)
            WindowEvent::Focused(false) if self.focused => return Some(None),
            WindowEvent::CursorMoved { position, .. } => {
                self.pointer = Some((position.x as i32, position.y as i32));
                self.window.request_redraw();
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button,
                ..
            } => {
                let at = self.pointer.filter(|_| *button == MouseButton::Left);
                return Some(at.and_then(|(x, y)| self.still.pixel(x, y)));
            }
            WindowEvent::KeyboardInput { event, .. }
                if event.logical_key == Key::Named(NamedKey::Escape) =>
            {
                return Some(None);
            }
            _ => {}
        }
        None
    }
}

impl App {
    /// An event of the colour picker; `false`: of another window.
    pub(super) fn picker_event(&mut self, id: WindowId, event: &WindowEvent) -> bool {
        let Some(picker) = self.picker.as_mut().filter(|p| p.window.id() == id) else {
            return false;
        };
        if let Some(color) = picker.event(event) {
            let (tab, id) = (picker.tab, picker.id);
            self.picker = None;
            self.picked(tab, id, color);
        }
        true
    }

    fn picked(&mut self, tab: u64, id: u64, color: Option<[u8; 3]>) {
        let tabs = self.windows.iter_mut().flat_map(|w| w.tabs.iter_mut());
        if let Some(t) = tabs.into_iter().find(|t| t.id == tab) {
            t.page_reply(id, PageReply::EyeDropper(color.map(hex)));
        }
    }

    /// Opens or closes the picker, as the pages asked.
    pub(super) fn run_picker(&mut self, event_loop: &ActiveEventLoop) {
        for m in MESSAGES.with(|q| std::mem::take(&mut *q.borrow_mut())) {
            match m {
                Message::Open { tab, id } => {
                    if self.picker.is_some() {
                        self.picked(tab, id, None);
                        continue;
                    }
                    match Picker::open(event_loop, tab, id) {
                        Ok(p) => self.picker = Some(p),
                        Err(e) => {
                            eprintln!("rustomium: colour picker: {e}");
                            self.picked(tab, id, None);
                        }
                    }
                }
                Message::Stop { tab } => {
                    self.picker.take_if(|p| p.tab == tab);
                }
            }
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod os {
    use std::sync::Arc;

    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleBitmap,
        CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC,
        SRCCOPY, SelectObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };

    use super::Still;

    /// A still of all screens.
    pub(super) fn still() -> Option<Still> {
        // SAFETY: no pointers.
        let metric = |i| unsafe { GetSystemMetrics(i) };
        let at = (metric(SM_XVIRTUALSCREEN), metric(SM_YVIRTUALSCREEN));
        let (w, h) = (metric(SM_CXVIRTUALSCREEN), metric(SM_CYVIRTUALSCREEN));
        if w <= 0 || h <= 0 {
            return None;
        }
        let mut pixels = vec![0u8; w as usize * h as usize * 4];
        let header = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            // (From the top.)
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        };
        let mut info = BITMAPINFO {
            bmiHeader: header,
            ..Default::default()
        };
        // SAFETY: the contexts and the bitmap are made here, used while
        // they live and freed once (null ones make the calls fail);
        // `pixels` has room for `h` rows of `w` 32-bit pixels.
        let rows = unsafe {
            let screen = GetDC(std::ptr::null_mut());
            let memory = CreateCompatibleDC(screen);
            let bitmap = CreateCompatibleBitmap(screen, w, h);
            let old = SelectObject(memory, bitmap);
            let drawn = BitBlt(memory, 0, 0, w, h, screen, at.0, at.1, SRCCOPY | CAPTUREBLT);
            SelectObject(memory, old);
            let rows = GetDIBits(
                memory,
                bitmap,
                0,
                h as u32,
                pixels.as_mut_ptr().cast(),
                &mut info,
                DIB_RGB_COLORS,
            );
            DeleteObject(bitmap);
            DeleteDC(memory);
            ReleaseDC(std::ptr::null_mut(), screen);
            if drawn == 0 { 0 } else { rows }
        };
        if rows != h {
            return None;
        }
        // BGRx to RGBA.
        for p in pixels.as_chunks_mut::<4>().0 {
            p.swap(0, 2);
            p[3] = 255;
        }
        Some(Still {
            at,
            size: (w as u32, h as u32),
            pixels: Arc::new(pixels),
        })
    }
}

#[cfg(not(windows))]
mod os {
    pub(super) fn still() -> Option<super::Still> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixels_have_their_colours() {
        let pixels: Vec<u8> = (0..4u8).flat_map(|i| [i, 0x10 * i, 0xff, 255]).collect();
        let still = Still {
            at: (0, 0),
            size: (2, 2),
            pixels: Arc::new(pixels),
        };
        assert_eq!(still.pixel(1, 1).map(hex).as_deref(), Some("#0330ff"));
        assert_eq!(still.pixel(2, 0), None);
        assert_eq!(still.pixel(0, -1), None);
        let image = Image::from_shared_rgba(still.pixels.clone(), 2, 2);
        assert_eq!(paint(&still, &image, None).items().len(), 1);
        assert!(paint(&still, &image, Some((1, 1))).items().len() > 225);
    }
}
