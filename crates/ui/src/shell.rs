//! The browser shell ("chrome"): tab strip, toolbar with omnibox, content area.
//!
//! The layout follows the familiar Chrome arrangement (tabs in the title bar,
//! toolbar below) but the look, colours and icons are our own.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use rustomium_gfx::{Color, DisplayList, Insets, Path, Point, Rect, Size, Vec2};
use rustomium_text::{FontContext, FontWeight};

use crate::content::{BarDrag, ContentView, PageView};
use crate::event::{CursorKind, InputEvent, Key, KeyEvent, Modifiers, NamedKey, PointerButton};
use crate::icons::Icon;
use crate::impl_as_any;
use crate::theme::Theme;
use crate::tree::Ui;
use crate::widget::{
    ActionKind, Align, EventCx, Justify, Length, PaintCx, Style, Widget, WidgetEvent, WidgetId,
};
use crate::widgets::{Button, ButtonShape, IconView, Label, Panel, TextField};

mod access;
mod bookmarks;
mod drag;
mod edit_menu;
mod omnibox;
mod overlays;
mod pdf_bar;
mod prompt;
mod share_bar;

pub use access::ShellAccessTree;
pub use bookmarks::{
    BOOKMARKS_BAR_HEIGHT, BookmarkCommand, BookmarkEditorView, BookmarkFolder, BookmarkItem,
};
pub use drag::DetachedTab;
pub use edit_menu::FieldMenuAction;
pub use omnibox::{
    MAX_SUGGESTIONS, OMNIBOX_DEBOUNCE, OmniboxQuery, OmniboxSuggestion, SuggestionKind,
};
pub use overlays::{
    AutofillItem, DownloadCommand, DownloadItemState, DownloadItemView, DownloadsButton,
    MenuCommand, PasswordPromptCommand, PasswordPromptView, TextButton,
};
pub use pdf_bar::{PdfAction, PdfState};
pub use prompt::{PagePromptView, PromptAnswer, PromptButton, PromptField};
pub use share_bar::SharingView;

/// Edge or corner of the window used for interactive resizing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeEdge {
    /// Top edge.
    North,
    /// Bottom edge.
    South,
    /// Right edge.
    East,
    /// Left edge.
    West,
    /// Top-right corner.
    NorthEast,
    /// Top-left corner.
    NorthWest,
    /// Bottom-right corner.
    SouthEast,
    /// Bottom-left corner.
    SouthWest,
}

/// What part of the window a point belongs to (for custom decorations).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowRegion {
    /// Regular client area (widgets, content).
    Client,
    /// Draggable title-bar area.
    Caption,
    /// Resize border.
    Resize(ResizeEdge),
}

/// Requests from the shell to the application.
#[derive(Clone, Debug, PartialEq)]
pub enum ShellCommand {
    /// Minimize the window.
    Minimize,
    /// Maximize or restore the window.
    ToggleMaximize,
    /// Close the window.
    Close,
    /// Close the tab with this id, whose page has to be asked first
    /// ([`BrowserShell::set_tab_asks`]).
    CloseTab(u64),
    /// Start an interactive window move (pointer is down in the caption).
    DragWindow,
    /// Start an interactive resize from the given edge.
    DragResize(ResizeEdge),
    /// Navigate the active tab.
    Navigate(String),
    /// Reload the active tab.
    Reload,
    /// Go back in the active tab.
    Back,
    /// Go forward in the active tab.
    Forward,
    /// Open the app menu.
    OpenMenu,
    /// Find in page (find bar): highlight `query` in tab `tab`'s page and
    /// move to the next (`forward`) or previous match; `next == false`
    /// starts a new search (the query changed or the bar reopened).
    Find {
        /// The tab.
        tab: u64,
        /// The text to find (non-empty).
        query: String,
        /// Direction.
        forward: bool,
        /// Move from the current match.
        next: bool,
    },
    /// The find bar closed (or its query became empty): remove the
    /// highlights in tab `tab`.
    StopFind {
        /// The tab.
        tab: u64,
    },
    /// A PDF toolbar control was used in tab `tab` (docs/design-pdf.md).
    Pdf {
        /// The tab.
        tab: u64,
        /// What to do.
        action: PdfAction,
    },
    /// Stop loading the active tab.
    Stop,
    /// The pointer moved over the page (document coordinates), or left it.
    ContentPointer(Option<Point>),
    /// A click on the page (document coordinates).
    ContentClick {
        /// Position in document coordinates.
        pos: Point,
        /// Button.
        button: PointerButton,
        /// Modifiers held.
        mods: Modifiers,
    },
    /// A mouse button went down or up over the page (document
    /// coordinates); a release follows a press that started in the page.
    ContentPress {
        /// Position in document coordinates.
        pos: Point,
        /// Button.
        button: PointerButton,
        /// Modifiers held.
        mods: Modifiers,
        /// Pressed (`true`) or released.
        down: bool,
    },
    /// A key went down or up while the page had the keyboard focus (no
    /// browser widget focused and not a browser shortcut).
    ContentKey {
        /// The key.
        key: KeyEvent,
        /// Pressed (`true`) or released.
        down: bool,
    },
    /// Text committed by an input method while the page had the keyboard
    /// focus.
    ContentText(String),
    /// Wheel scrolling over the page (the shell scrolls it; this informs
    /// the page).
    ContentWheel {
        /// Position in document coordinates.
        pos: Point,
        /// Scroll delta in px.
        delta: Vec2,
        /// Modifiers held.
        mods: Modifiers,
        /// The shell scrolled the page or one of its scrollers (or a
        /// scroller stopped the wheel): the renderer only informs the
        /// page. Otherwise the renderer scrolls (a frame, or a scroller
        /// left to its main thread).
        scrolled: bool,
    },
    /// A touch contact over the page (document coordinates). A contact
    /// that started on the page sends all its phases here.
    ContentTouch {
        /// The contact's phase.
        phase: TouchPhase,
        /// The contact (stable while it touches).
        id: u64,
        /// Position in document coordinates.
        pos: Point,
        /// Modifiers held.
        mods: Modifiers,
    },
    /// Open a new browser window (Ctrl+N).
    NewWindow,
    /// A tab was dragged out of the strip (or a window's only tab was
    /// dragged): move it into a window of its own that follows the
    /// pointer (UI-004). `grab` is the pointer position relative to the
    /// tab's top-left corner (logical px).
    DetachTab {
        /// The tab.
        tab: u64,
        /// Where the tab is held.
        grab: Vec2,
    },
    /// The tab order changed (drag or Ctrl+Shift+PageUp/PageDown).
    TabsReordered,
    /// The omnibox star (or Ctrl+D): bookmark the active page or remove
    /// its bookmark (FEA-002).
    ToggleBookmark,
    /// Bookmarks bar, star dialog and bookmark menus
    /// (`shell/bookmarks.rs`).
    Bookmark(BookmarkCommand),
    /// An action in the downloads bubble (FEA-004).
    Download(DownloadCommand),
    /// The answer to the "Save password?" bubble (FEA-007).
    PasswordPrompt(PasswordPromptCommand),
    /// Entry `index` of the sign-in dropdown shown for tab `tab` was picked.
    AutofillPick {
        /// The tab.
        tab: u64,
        /// The entry.
        index: usize,
    },
    /// An app menu entry (or its shortcut: Ctrl+H, Ctrl+J, Ctrl+S).
    Menu(MenuCommand),
    /// Reload bypassing the cache (Ctrl+Shift+R, Shift+F5).
    HardReload,
    /// The answer to a page request prompt (permission, sign-in, …).
    PagePrompt(PromptAnswer),
    /// The "pop-ups blocked" toolbar button was clicked.
    PopupsBlockedClicked,
    /// The speaker in tab `tab` was clicked: mute or unmute the tab
    /// (UI-002).
    ToggleTabMute {
        /// The tab.
        tab: u64,
    },
    /// The camera/microphone indicator in tab `tab` was clicked: stop the
    /// tab's capture (WebRTC v3).
    StopTabCapture {
        /// The tab.
        tab: u64,
    },
    /// "Stop sharing" in the sharing bar: end tab `tab`'s screen capture
    /// (`getDisplayMedia()`).
    StopSharing {
        /// The tab.
        tab: u64,
    },
    /// Shift+Delete on a history row of the omnibox dropdown: remove the
    /// URL from the history.
    DeleteHistoryUrl(String),
}

/// What a tab's speaker shows (UI-002).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TabAudio {
    /// Nothing: the tab is silent and not muted.
    #[default]
    None,
    /// The tab plays sound.
    Audible,
    /// The tab is muted.
    Muted,
}

static NEXT_TAB_ID: AtomicU64 = AtomicU64::new(1);

fn next_tab_id() -> u64 {
    NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed)
}

/// Model of one tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabInfo {
    /// Unique id of the tab (stable while it exists).
    pub id: u64,
    /// The page is loading (shows a spinner).
    pub loading: bool,
    /// Title shown in the tab.
    pub title: String,
    /// Committed URL.
    pub url: String,
    /// Text currently in the omnibox for this tab (may be an unsubmitted edit).
    pub omnibox: String,
    /// The speaker indicator.
    pub audio: TabAudio,
    /// The tab uses the camera / the microphone (WebRTC v3; a red camera
    /// or microphone shows in the tab).
    pub capture: (bool, bool),
    /// The page's icon (a globe without one).
    pub favicon: Option<Favicon>,
}

/// A page icon shown in a tab. Equal when they share their pixels.
#[derive(Clone, Debug)]
pub struct Favicon(rustomium_gfx::Image);

impl Favicon {
    /// An icon from non-premultiplied RGBA8 pixels.
    pub fn from_rgba(image: rustomium_gfx::RgbaImage) -> Self {
        Favicon(rustomium_gfx::Image::from_rgba(image))
    }
}

impl PartialEq for Favicon {
    fn eq(&self, other: &Self) -> bool {
        self.0.id() == other.0.id()
    }
}

impl Eq for Favicon {}

/// Paints a page icon, scaled into its box.
#[derive(Debug)]
struct FaviconView(rustomium_gfx::Image);

impl Widget for FaviconView {
    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        cx.list.image(self.0.clone(), cx.rect);
    }

    impl_as_any!();
}

impl TabInfo {
    /// A new, empty tab.
    pub fn new_tab() -> Self {
        Self::with_url("New Tab", "")
    }

    /// A tab showing `url` with `title`.
    pub fn with_url(title: &str, url: &str) -> Self {
        Self {
            id: next_tab_id(),
            loading: false,
            title: title.into(),
            url: url.into(),
            omnibox: url.into(),
            audio: TabAudio::None,
            capture: (false, false),
            favicon: None,
        }
    }
}

/// The phase of a touch contact ([`BrowserShell::touch`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchPhase {
    /// The finger went down.
    Start,
    /// The finger moved.
    Move,
    /// The finger was lifted.
    End,
    /// The system took the contact away.
    Cancel,
}

/// Options for [`BrowserShell::new`].
#[derive(Debug)]
pub struct ShellOptions {
    /// Theme.
    pub theme: Theme,
    /// Draw our own title bar with window controls (UI-001).
    pub custom_frame: bool,
    /// Font context (system fonts for windows, bundled-only for screenshots).
    pub fonts: FontContext,
}

/// The tab strip background (frame), which dims when the window is inactive.
#[derive(Debug)]
struct Frame;

impl Widget for Frame {
    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        let p = &cx.theme.palette;
        let color = if cx.state.window_active {
            p.frame
        } else {
            p.frame_inactive
        };
        cx.list.fill_rect(cx.rect, color);
    }

    impl_as_any!();
}

/// The loading indicator shown instead of a tab's favicon.
#[derive(Debug)]
struct Spinner;

impl Widget for Spinner {
    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        use std::f32::consts::PI;
        let r = cx.rect;
        let c = r.center();
        let radius = r.width().min(r.height()) / 2.0 - 1.5;
        let start =
            (cx.time * 2.0 * std::f64::consts::PI).rem_euclid(2.0 * std::f64::consts::PI) as f32;
        let mut path = Path::new();
        let sweep = PI * 1.4;
        let steps = 16;
        for i in 0..=steps {
            let a = start + sweep * i as f32 / steps as f32;
            let p = Point::new(c.x + radius * a.cos(), c.y + radius * a.sin());
            if i == 0 {
                path.move_to(p.x, p.y);
            } else {
                path.line_to(p.x, p.y);
            }
        }
        cx.list.stroke(
            rustomium_gfx::Shape::Path(path),
            cx.theme.palette.accent,
            rustomium_gfx::StrokeStyle::round(2.0),
        );
    }

    impl_as_any!();
}

/// One tab in the strip: background shape, favicon, title and close button.
#[derive(Debug)]
pub struct TabWidget {
    active: bool,
    separator: bool,
}

/// The outline of an active tab: rounded top corners and concave bottom flares.
pub fn tab_shape(r: Rect, radius: f32) -> Path {
    use std::f32::consts::{FRAC_PI_2, PI};
    let mut p = Path::new();
    p.move_to(r.x0 - radius, r.y1);
    p.arc(
        Point::new(r.x0 - radius, r.y1 - radius),
        radius,
        FRAC_PI_2,
        -FRAC_PI_2,
    );
    p.arc(
        Point::new(r.x0 + radius, r.y0 + radius),
        radius,
        PI,
        FRAC_PI_2,
    );
    p.arc(
        Point::new(r.x1 - radius, r.y0 + radius),
        radius,
        -FRAC_PI_2,
        FRAC_PI_2,
    );
    p.arc(
        Point::new(r.x1 + radius, r.y1 - radius),
        radius,
        PI,
        -FRAC_PI_2,
    );
    p.close();
    p
}

impl Widget for TabWidget {
    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        let p = &cx.theme.palette;
        let r = cx.rect;
        if self.active {
            cx.list.fill(
                rustomium_gfx::Shape::Path(tab_shape(r, cx.theme.metrics.tab_radius)),
                p.toolbar,
            );
        } else if cx.state.hovered {
            let hover = Rect::new(r.x0 + 2.0, r.y0 + 1.0, r.x1 - 2.0, r.y1 - 5.0);
            cx.list.fill_rounded_rect(hover, 9.0, p.tab_hover);
        }
        if self.separator && !cx.state.hovered {
            let x = r.x1.round() - 0.5;
            cx.list.fill_rect(
                Rect::new(x, r.y0 + 9.0, x + 1.0, r.y1 - 13.0),
                p.tab_separator.with_alpha(0.6),
            );
        }
        if cx.state.focus_visible {
            let ring = Rect::new(r.x0 + 1.0, r.y0 + 2.0, r.x1 - 1.0, r.y1 - 4.0);
            cx.list.uniform_border(
                ring,
                rustomium_gfx::CornerRadii::uniform(8.0),
                cx.theme.metrics.focus_ring,
                p.accent,
            );
        }
    }

    fn focusable(&self) -> bool {
        true
    }

    fn focus_on_click(&self) -> bool {
        false
    }

    fn tab_stop(&self) -> bool {
        // One stop for the strip: the active tab (arrow keys move between tabs).
        self.active
    }

    fn semantics(&self) -> Option<crate::widget::Semantics> {
        let mut s = crate::widget::Semantics::new(accesskit::Role::Tab);
        s.selected = Some(self.active);
        Some(s)
    }

    fn event(&mut self, cx: &mut EventCx<'_>, event: &WidgetEvent) -> bool {
        // Tabs activate on press, like in most browsers.
        if let WidgetEvent::PointerDown {
            button: PointerButton::Primary,
            ..
        } = event
        {
            cx.emit(ActionKind::Click);
            return true;
        }
        false
    }

    fn interactive(&self) -> bool {
        true
    }

    impl_as_any!();
}

struct TabNodes {
    tab: WidgetId,
    close: WidgetId,
    /// The speaker button, when the tab has one.
    audio: Option<WidgetId>,
    /// The capture indicator (a button: click stops the capture).
    capture: Option<WidgetId>,
}

/// The browser window UI.
pub struct BrowserShell {
    ui: Ui,
    custom_frame: bool,
    /// A panel window (the developer tools): no tab strip or toolbar,
    /// see [`BrowserShell::set_panel`].
    panel: bool,
    /// A private window ([`BrowserShell::set_private`]).
    private: bool,
    /// The toolbar and the divider under it (hidden in panel windows).
    toolbar: WidgetId,
    divider: WidgetId,
    maximized: bool,
    tabs: Vec<TabInfo>,
    active: usize,
    tab_nodes: Vec<TabNodes>,
    tabs_area: WidgetId,
    new_tab: WidgetId,
    strip: WidgetId,
    minimize: WidgetId,
    maximize: WidgetId,
    close: WidgetId,
    back: WidgetId,
    forward: WidgetId,
    reload: WidgetId,
    omnibox: WidgetId,
    menu: WidgetId,
    /// The profile button.
    profile: Option<WidgetId>,
    content: WidgetId,
    commands: Vec<ShellCommand>,
    /// Tabs whose pages are asked before the user closes them.
    asking_tabs: Vec<u64>,
    last_caption_click: Option<(f64, Point)>,
    /// Navigation state of the active tab.
    can_go_back: bool,
    can_go_forward: bool,
    /// A press on the page that may become a click.
    content_press: Option<(Point, PointerButton)>,
    /// The pointer was over the page at the last move.
    pointer_in_content: bool,
    /// Touch contacts that started on the page.
    content_touches: Vec<u64>,
    /// Scrollbar drag: pointer y and scroll y at its start.
    thumb_drag: Option<(f32, f32)>,
    /// The find bar.
    find: FindBar,
    /// The PDF viewer's toolbar.
    pdf: pdf_bar::PdfBar,
    /// The screen-sharing bar.
    share: share_bar::ShareBar,
    /// Tab dragging (UI-004).
    drag: drag::DragState,
    /// Downloads button and bubble, password bubble, sign-in dropdown,
    /// app menu.
    overlays: overlays::Overlays,
    /// The context menu of the text fields.
    field_menu: edit_menu::FieldMenu,
    /// The omnibox dropdown and inline completion.
    autocomplete: omnibox::Autocomplete,
    /// The bookmarks bar and the star's dialog.
    bookmarks: bookmarks::BookmarksUi,
}

/// Widgets and state of the find bar (UI-046).
struct FindBar {
    row: WidgetId,
    field: WidgetId,
    count: WidgetId,
    prev: WidgetId,
    next: WidgetId,
    close: WidgetId,
    /// The tab the bar searches (`Some` while open).
    tab: Option<u64>,
    query: String,
}

impl fmt::Debug for BrowserShell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrowserShell")
            .field("tabs", &self.tabs)
            .field("active", &self.active)
            .field("custom_frame", &self.custom_frame)
            .finish_non_exhaustive()
    }
}

const RESIZE_BORDER: f32 = 6.0;

impl BrowserShell {
    /// Builds the shell with two initial tabs.
    pub fn new(options: ShellOptions) -> Self {
        let mut ui = Ui::new(options.theme, options.fonts);
        let m = ui.theme().metrics;
        let root = ui.root();

        // Tab strip.
        let strip = ui.add(
            root,
            Frame,
            Style::row()
                .height(Length::Fixed(m.tab_strip_height))
                .align(Align::Start),
        );
        let tabs_area = ui.add(
            strip,
            Panel::new(),
            Style::row()
                .padding(Insets::new(
                    m.tab_strip_height - m.tab_height,
                    0.0,
                    0.0,
                    8.0 + m.tab_radius,
                ))
                .align(Align::End),
        );
        let controls = ui.add(
            strip,
            Panel::new(),
            Style::row()
                .width(Length::Fixed(m.window_control_width * 3.0))
                .align(Align::Start),
        );
        let control =
            |close: bool| Button::new(Icon::Minimize).shape(ButtonShape::WindowControl { close });
        let control_style = Style::fixed(m.window_control_width, m.tab_strip_height - 6.0);
        let minimize = ui.add(controls, control(false), control_style);
        let maximize = ui.add(
            controls,
            Button {
                icon: Icon::Maximize,
                ..control(false)
            },
            control_style,
        );
        let close = ui.add(
            controls,
            Button {
                icon: Icon::WindowClose,
                ..control(true)
            },
            control_style,
        );
        if !options.custom_frame
            && let Some(s) = ui.style_mut(controls)
        {
            s.visible = false;
        }

        // Toolbar.
        let toolbar = ui.add(
            root,
            Panel::filled(|t| t.palette.toolbar),
            Style::row()
                .height(Length::Fixed(m.toolbar_height))
                .padding(Insets::symmetric(0.0, 8.0))
                .gap(2.0),
        );
        let button = Style::fixed(m.button_size, m.button_size);
        let mut back_button = Button::new(Icon::Back);
        back_button.enabled = false;
        let back = ui.add(toolbar, back_button, button);
        let mut forward_button = Button::new(Icon::Forward);
        forward_button.enabled = false;
        let forward = ui.add(toolbar, forward_button, button);
        let reload = ui.add(toolbar, Button::new(Icon::Reload), button);
        let omnibox = ui.add(
            toolbar,
            TextField::new()
                .placeholder("Search or enter address")
                .leading_icon(Icon::Tune)
                .trailing_icon(Icon::Star),
            Style::default()
                .width(Length::Flex(1.0))
                .height(Length::Fixed(m.field_height))
                .margin(Insets::symmetric(0.0, 6.0)),
        );
        let profile = ui.add(toolbar, Button::new(Icon::Profile).icon_size(22.0), button);
        let menu = ui.add(toolbar, Button::new(Icon::Menu), button);

        // The bookmarks bar (hidden until the application shows it).
        let bookmarks_bar = bookmarks::BookmarksUi::add_bar(&mut ui, root);

        // Divider and content.
        let divider = ui.add(
            root,
            Panel::filled(|t| t.palette.divider),
            Style::default()
                .width(Length::Flex(1.0))
                .height(Length::Fixed(1.0)),
        );
        // PDF toolbar (shown while the active tab shows a PDF).
        let pdf = pdf_bar::PdfBar::new(&mut ui, root);
        // Screen-sharing bar (shown while a tab of the window shares).
        let share = share_bar::ShareBar::new(&mut ui, root);
        // Find bar (hidden until Ctrl+F): a panel at the right edge,
        // under the toolbar.
        let find_row = ui.add(
            root,
            Panel::filled(|t| t.palette.toolbar),
            Style::row()
                .height(Length::Fixed(m.button_size + 12.0))
                .padding(Insets::new(0.0, 16.0, 0.0, 16.0))
                .justify(Justify::End),
        );
        let find_panel = ui.add(
            find_row,
            Panel::new(),
            Style::row()
                .width(Length::Fixed(380.0))
                .height(Length::Flex(1.0))
                .gap(2.0),
        );
        let find_field = ui.add(
            find_panel,
            TextField::new()
                .placeholder("Find in page")
                .leading_icon(Icon::Search),
            Style::default()
                .width(Length::Flex(1.0))
                .height(Length::Fixed(m.field_height - 4.0))
                .margin(Insets::new(0.0, 6.0, 0.0, 0.0)),
        );
        let find_count = ui.add(
            find_panel,
            Label::new("")
                .size(m.tab_font_size)
                .color(|t: &Theme| t.palette.text_secondary),
            Style::default()
                .width(Length::Fixed(64.0))
                .height(Length::Flex(1.0)),
        );
        let small = Style::fixed(m.button_size, m.button_size);
        let find_prev = ui.add(find_panel, Button::new(Icon::ChevronUp), small);
        let find_next = ui.add(find_panel, Button::new(Icon::ChevronDown), small);
        let find_close = ui.add(find_panel, Button::new(Icon::Close).icon_size(18.0), small);
        if let Some(st) = ui.style_mut(find_row) {
            st.visible = false;
        }
        let content = ui.add(root, ContentView::default(), Style::column());
        let drag = drag::DragState::new(&mut ui, strip);
        let overlays = overlays::Overlays::new(&mut ui, toolbar, content, m.button_size);
        let autocomplete = omnibox::Autocomplete::new(&mut ui, content);
        let bookmarks = bookmarks::BookmarksUi::new(&mut ui, bookmarks_bar, content);
        let field_menu =
            edit_menu::FieldMenu::new(crate::widgets::ContextMenu::new(&mut ui, content, "Edit"));

        let mut shell = Self {
            ui,
            custom_frame: options.custom_frame,
            panel: false,
            private: false,
            toolbar,
            divider,
            maximized: false,
            tabs: vec![
                TabInfo::with_url("Welcome to rustOmium", "rustomium://welcome"),
                TabInfo::new_tab(),
            ],
            active: 0,
            tab_nodes: Vec::new(),
            tabs_area,
            new_tab: tabs_area,
            strip,
            minimize,
            maximize,
            close,
            back,
            forward,
            reload,
            omnibox,
            menu,
            profile: Some(profile),
            content,
            commands: Vec::new(),
            asking_tabs: Vec::new(),
            last_caption_click: None,
            can_go_back: false,
            can_go_forward: false,
            content_press: None,
            pointer_in_content: false,
            content_touches: Vec::new(),
            thumb_drag: None,
            find: FindBar {
                row: find_row,
                field: find_field,
                count: find_count,
                prev: find_prev,
                next: find_next,
                close: find_close,
                tab: None,
                query: String::new(),
            },
            pdf,
            share,
            drag,
            overlays,
            field_menu,
            autocomplete,
            bookmarks,
        };
        shell.rebuild_tabs();
        shell.sync_omnibox();
        shell
    }

    /// The underlying widget tree.
    pub fn ui(&mut self) -> &mut Ui {
        &mut self.ui
    }

    /// The tabs.
    pub fn tabs(&self) -> &[TabInfo] {
        &self.tabs
    }

    /// Index of the active tab.
    pub fn active_tab(&self) -> usize {
        self.active
    }

    /// The omnibox widget id.
    pub fn omnibox(&self) -> WidgetId {
        self.omnibox
    }

    /// The new-tab button widget id.
    pub fn new_tab_button(&self) -> WidgetId {
        self.new_tab
    }

    /// Widget id of tab `index` (the tab body) and of its close button.
    pub fn tab_widgets(&self, index: usize) -> Option<(WidgetId, WidgetId)> {
        self.tab_nodes.get(index).map(|n| (n.tab, n.close))
    }

    /// Whether we draw our own title bar.
    pub fn custom_frame(&self) -> bool {
        self.custom_frame
    }

    /// Makes this a panel window (the developer tools): one page filling
    /// the window, without the tab strip, toolbar and our title bar (use
    /// the system frame), whose page gets every key except F12,
    /// Ctrl+Shift+I/J ([`MenuCommand::DevTools`]) and Ctrl+W
    /// ([`ShellCommand::Close`]).
    pub fn set_panel(&mut self) {
        self.panel = true;
        self.custom_frame = false;
        for id in [self.strip, self.toolbar, self.divider] {
            if let Some(s) = self.ui.style_mut(id) {
                s.visible = false;
            }
        }
        self.set_bookmarks_bar(false, 0, Vec::new());
        self.ui.invalidate();
    }

    /// Makes this a private window's shell: the private theme (a dark,
    /// violet-tinted frame and toolbar whatever the page colour scheme) and
    /// a "Private" label in place of the profile button.
    pub fn set_private(&mut self) {
        if self.private {
            return;
        }
        self.private = true;
        self.ui.set_theme(Theme::private());
        if let Some(profile) = self.profile {
            let index = self
                .ui
                .children(self.toolbar)
                .iter()
                .position(|c| *c == profile)
                .unwrap_or(0);
            if let Some(s) = self.ui.style_mut(profile) {
                s.visible = false;
            }
            let m = self.ui.theme().metrics;
            self.ui.insert(
                self.toolbar,
                index,
                Label::new("Private")
                    .size(m.tab_font_size)
                    .color(|t: &Theme| t.palette.text_secondary),
                Style::default()
                    .width(Length::Fixed(56.0))
                    .height(Length::Fixed(m.button_size))
                    .margin(Insets::symmetric(0.0, 4.0)),
            );
        }
        self.ui.invalidate();
    }

    /// Whether this is a private window's shell ([`BrowserShell::set_private`]).
    pub fn is_private(&self) -> bool {
        self.private
    }

    /// Whether this is a panel window ([`BrowserShell::set_panel`]).
    pub fn is_panel(&self) -> bool {
        self.panel
    }

    /// Sets the viewport size in logical pixels.
    pub fn set_size(&mut self, size: Size) {
        self.ui.set_size(size);
    }

    /// Tells the shell whether the window is maximized (affects the
    /// maximize/restore icon and resize borders).
    pub fn set_maximized(&mut self, maximized: bool) {
        if self.maximized == maximized {
            return;
        }
        self.maximized = maximized;
        let icon = if maximized {
            Icon::Restore
        } else {
            Icon::Maximize
        };
        if let Some(b) = self.ui.widget_mut::<Button>(self.maximize) {
            b.icon = icon;
        }
    }

    /// Replaces the theme.
    pub fn set_theme(&mut self, theme: Theme) {
        self.ui.set_theme(theme);
    }

    /// Sets the time in seconds (caret blink, double clicks).
    pub fn set_time(&mut self, time: f64) {
        self.ui.set_time(time);
    }

    /// Whether a repaint is needed.
    pub fn needs_redraw(&self) -> bool {
        self.ui.needs_redraw()
    }

    /// When the next animation frame is due (seconds), if any.
    pub fn next_frame(&self) -> Option<f64> {
        let now = self.ui.time();
        let mut next = self.ui.next_frame();
        let mut want = |t: f64| next = Some(next.map_or(t, |n: f64| n.min(t)));
        if self.tabs.iter().any(|t| t.loading) {
            want(now + 1.0 / 30.0);
        }
        if self
            .ui
            .widget::<ContentView>(self.content)
            .and_then(ContentView::state)
            .is_some_and(|s| s.animating(now))
        {
            want(now + 1.0 / 120.0);
        }
        if self.drag_animating(now) {
            want(now + 1.0 / 120.0);
        }
        if let Some(due) = self.omnibox_due() {
            want(due);
        }
        next
    }

    /// Colour to clear the window with.
    pub fn background(&self) -> Color {
        self.ui.theme().palette.frame
    }

    /// Sets the device scale the shell is drawn at (device pixels per
    /// logical px): the page is placed at whole device pixels.
    pub fn set_device_scale(&mut self, scale: f32) {
        self.content_view().device_scale = scale;
    }

    /// Paints the shell.
    pub fn paint(&mut self) -> DisplayList {
        self.apply_drag_offsets();
        self.position_overlays();
        self.position_bookmarks();
        self.position_dropdown();
        self.field_menu.menu.position(&mut self.ui);
        self.ui.paint()
    }

    /// Takes pending commands for the application.
    pub fn take_commands(&mut self) -> Vec<ShellCommand> {
        std::mem::take(&mut self.commands)
    }

    /// The window region at `pos` (logical px).
    pub fn window_region(&mut self, pos: Point) -> WindowRegion {
        if !self.custom_frame {
            return WindowRegion::Client;
        }
        let size = self.ui.size();
        if !self.maximized {
            let left = pos.x < RESIZE_BORDER;
            let right = pos.x >= size.width - RESIZE_BORDER;
            let top = pos.y < RESIZE_BORDER - 2.0;
            let bottom = pos.y >= size.height - RESIZE_BORDER;
            let edge = match (top, bottom, left, right) {
                (true, _, true, _) => Some(ResizeEdge::NorthWest),
                (true, _, _, true) => Some(ResizeEdge::NorthEast),
                (_, true, true, _) => Some(ResizeEdge::SouthWest),
                (_, true, _, true) => Some(ResizeEdge::SouthEast),
                (true, ..) => Some(ResizeEdge::North),
                (_, true, ..) => Some(ResizeEdge::South),
                (_, _, true, _) => Some(ResizeEdge::West),
                (_, _, _, true) => Some(ResizeEdge::East),
                _ => None,
            };
            if let Some(edge) = edge {
                return WindowRegion::Resize(edge);
            }
        }
        let strip = self.ui.rect(self.strip);
        if strip.contains(pos) && self.ui.hit_test(pos).is_none() {
            return WindowRegion::Caption;
        }
        WindowRegion::Client
    }

    /// The cursor to show at the last pointer position.
    pub fn cursor(&mut self) -> CursorKind {
        if let Some(pos) = self.ui.pointer()
            && let WindowRegion::Resize(edge) = self.window_region(pos)
        {
            return match edge {
                ResizeEdge::North | ResizeEdge::South => CursorKind::ResizeNs,
                ResizeEdge::East | ResizeEdge::West => CursorKind::ResizeEw,
                ResizeEdge::NorthWest | ResizeEdge::SouthEast => CursorKind::ResizeNwse,
                ResizeEdge::NorthEast | ResizeEdge::SouthWest => CursorKind::ResizeNesw,
            };
        }
        self.ui.cursor()
    }

    /// Handles an input event.
    /// A touch contact at window position `pos`. A contact that starts on
    /// the page (not under a browser widget or popup) goes to the page
    /// with all its phases, as [`ShellCommand::ContentTouch`]; returns
    /// `false` for others, which the caller turns into pointer input for
    /// the browser UI.
    pub fn touch(&mut self, phase: TouchPhase, id: u64, pos: Point) -> bool {
        let known = self.content_touches.contains(&id);
        if phase == TouchPhase::Start && !known {
            if !self.content_rect().contains(pos) || self.ui.hit_test(pos) != Some(self.content) {
                return false;
            }
            self.content_touches.push(id);
        } else if !known {
            return false;
        }
        if matches!(phase, TouchPhase::End | TouchPhase::Cancel) {
            self.content_touches.retain(|&t| t != id);
        }
        let doc = self.document_point(pos);
        let mods = self.ui.modifiers();
        self.commands.push(ShellCommand::ContentTouch {
            phase,
            id,
            pos: doc,
            mods,
        });
        true
    }

    pub fn handle_input(&mut self, event: &InputEvent) {
        if self.drag_input(event) {
            self.ui.request_redraw();
            return;
        }
        if self.field_menu_input(event) {
            self.ui.request_redraw();
            return;
        }
        if self.bookmark_input(event) {
            self.ui.request_redraw();
            return;
        }
        let dropdown = match event {
            InputEvent::Key(key) => self.omnibox_key(key),
            _ => self.omnibox_pointer(event),
        };
        if dropdown {
            self.ui.request_redraw();
            self.sync_dropdown();
            return;
        }
        self.dispatch_input(event);
        self.sync_field_menu();
        self.sync_dropdown();
    }

    fn dispatch_input(&mut self, event: &InputEvent) {
        match event {
            InputEvent::PointerDown {
                pos,
                button: PointerButton::Primary,
            } => match self.window_region(*pos) {
                WindowRegion::Resize(edge) => {
                    self.commands.push(ShellCommand::DragResize(edge));
                    return;
                }
                WindowRegion::Caption => {
                    let now = self.ui.time();
                    let double = self.last_caption_click.is_some_and(|(t, p)| {
                        now - t < 0.5 && (p.x - pos.x).abs() < 4.0 && (p.y - pos.y).abs() < 4.0
                    });
                    if double {
                        self.last_caption_click = None;
                        self.commands.push(ShellCommand::ToggleMaximize);
                    } else {
                        self.last_caption_click = Some((now, *pos));
                        self.commands.push(ShellCommand::DragWindow);
                    }
                    self.ui.blur();
                    return;
                }
                WindowRegion::Client => {}
            },
            InputEvent::Key(key) if self.focus_key(key) => {
                self.ui.request_redraw();
                return;
            }
            InputEvent::Key(key) if self.bookmark_key(key) => {
                self.ui.request_redraw();
                return;
            }
            InputEvent::Key(key) if self.overlay_key(key) => {
                self.ui.request_redraw();
                return;
            }
            InputEvent::Key(key) if self.pdf_key(key) => {
                self.ui.request_redraw();
                return;
            }
            InputEvent::Key(key) if self.find_key(key) => {
                self.ui.request_redraw();
                return;
            }
            InputEvent::Key(key) if self.shortcut(key) => {
                self.ui.request_redraw();
                return;
            }
            InputEvent::Key(key) if self.ui.focused().is_none() => {
                self.commands.push(ShellCommand::ContentKey {
                    key: key.clone(),
                    down: true,
                });
                if self.content_key(key) {
                    self.ui.request_redraw();
                    return;
                }
            }
            InputEvent::Text(text) if self.ui.focused().is_none() => {
                self.commands.push(ShellCommand::ContentText(text.clone()));
                return;
            }
            InputEvent::KeyUp(key) => {
                if self.ui.focused().is_none() {
                    self.commands.push(ShellCommand::ContentKey {
                        key: key.clone(),
                        down: false,
                    });
                }
                return;
            }
            InputEvent::Wheel {
                pos,
                delta,
                precise,
            } => {
                if self.content_rect().contains(*pos) {
                    let doc = self.document_point(*pos);
                    let mods = self.ui.modifiers();
                    let scrolled = self.content_wheel(doc, *delta, !precise);
                    self.commands.push(ShellCommand::ContentWheel {
                        pos: doc,
                        delta: *delta,
                        mods,
                        scrolled,
                    });
                }
                return;
            }
            _ => {}
        }
        self.overlay_pointer_down(event);
        self.bookmark_pointer_down(event);
        if self.content_pointer(event) {
            return;
        }
        self.ui.handle(event);
        self.process_actions();
        if let InputEvent::PointerDown { pos, button } = event
            && self.content_rect().contains(*pos)
            && self.ui.hovered() == Some(self.content)
        {
            self.content_press = Some((*pos, *button));
            let doc = self.document_point(*pos);
            self.note_key_scroller(doc);
            let mods = self.ui.modifiers();
            self.commands.push(ShellCommand::ContentPress {
                pos: doc,
                button: *button,
                mods,
                down: true,
            });
        }
    }

    /// The content area rectangle (logical px).
    pub fn content_rect(&mut self) -> Rect {
        self.ui.rect(self.content)
    }

    fn content_view(&mut self) -> &mut ContentView {
        self.ui
            .widget_mut::<ContentView>(self.content)
            .expect("content view")
    }

    /// Where the active page's scroll animation ends.
    fn page_target(&mut self) -> Vec2 {
        self.content_view().state_mut().target()
    }

    fn scroll_active_to(&mut self, to: Vec2, animate: bool) {
        let size = self.content_rect().size();
        let time = self.ui.time();
        self.content_view()
            .state_mut()
            .scroll_to(to, size, time, animate);
        self.ui.request_redraw();
    }

    /// Wheel input over the active page at document point `doc`: scrolls
    /// the innermost `overflow` scroller there that can move (the
    /// compositor's, see `rustomium_gfx::scroll`), or the page. Returns
    /// `false` if the renderer must handle it (a frame, or a scroller left
    /// to its main thread).
    fn content_wheel(&mut self, doc: Point, delta: Vec2, animate: bool) -> bool {
        use rustomium_gfx::WheelOutcome;
        let time = self.ui.time();
        let state = self.content_view().state_mut();
        let Some(page) = &state.page else {
            return true;
        };
        // Over a scrollable frame the renderer scrolls the frame.
        if page.scroll_regions.iter().any(|r| r.contains(doc)) {
            return false;
        }
        let outcome = if state.scrollers.is_empty() {
            WheelOutcome::Document
        } else {
            let chain = rustomium_gfx::scroller_chain_at(
                &page.list,
                doc,
                state.scroll(time),
                &state.scrollers.offsets(time),
            );
            state
                .scrollers
                .wheel(&chain, delta.x, delta.y, time, animate)
        };
        match outcome {
            WheelOutcome::MainThread => false,
            WheelOutcome::Scrolled(_) | WheelOutcome::Contained => {
                self.ui.request_redraw();
                true
            }
            WheelOutcome::Document => {
                let target = self.page_target();
                self.scroll_active_to(Vec2::new(target.x + delta.x, target.y + delta.y), animate);
                true
            }
        }
    }

    /// Converts a window position to document coordinates of the active page.
    fn document_point(&mut self, pos: Point) -> Point {
        let rect = self.content_rect();
        let time = self.ui.time();
        let scroll = self.content_view().state_mut().scroll(time);
        Point::new(pos.x - rect.x0 + scroll.x, pos.y - rect.y0 + scroll.y)
    }

    /// Scrolling keys while no widget has focus.
    fn content_key(&mut self, key: &KeyEvent) -> bool {
        if key.mods.ctrl || key.mods.alt || key.mods.meta {
            return false;
        }
        if self.content_view().state_mut().takes_keys {
            return false;
        }
        if self.key_scroll_scroller(key) {
            self.ui.request_redraw();
            return true;
        }
        let view = self.content_rect().size();
        let page = (view.height * 0.875).max(40.0);
        let t = self.page_target();
        let to = match key.key {
            Key::Named(NamedKey::ArrowDown) => Vec2::new(t.x, t.y + 40.0),
            Key::Named(NamedKey::ArrowUp) => Vec2::new(t.x, t.y - 40.0),
            Key::Named(NamedKey::ArrowRight) => Vec2::new(t.x + 40.0, t.y),
            Key::Named(NamedKey::ArrowLeft) => Vec2::new(t.x - 40.0, t.y),
            Key::Named(NamedKey::PageDown) => Vec2::new(t.x, t.y + page),
            Key::Named(NamedKey::PageUp) => Vec2::new(t.x, t.y - page),
            Key::Named(NamedKey::Space) if key.mods.shift => Vec2::new(t.x, t.y - page),
            Key::Named(NamedKey::Space) => Vec2::new(t.x, t.y + page),
            Key::Named(NamedKey::Home) => Vec2::new(t.x, 0.0),
            Key::Named(NamedKey::End) => Vec2::new(t.x, f32::MAX),
            _ => return false,
        };
        self.scroll_active_to(to, true);
        true
    }

    /// The scroller a press at document point `doc` was in becomes the one
    /// scrolling keys scroll (until the renderer reports a focus change).
    fn note_key_scroller(&mut self, doc: Point) {
        let time = self.ui.time();
        let state = self.content_view().state_mut();
        let Some(page) = &state.page else { return };
        state.key_scroller = if state.scrollers.is_empty() {
            None
        } else {
            let chain = rustomium_gfx::scroller_chain_at(
                &page.list,
                doc,
                state.scroll(time),
                &state.scrollers.offsets(time),
            );
            chain
                .last()
                .copied()
                .filter(|&id| id != rustomium_gfx::scroll::FOREIGN_SCROLLER)
        };
    }

    /// Scrolling keys for the key scroller (see `note_key_scroller`):
    /// returns whether it (or an enclosing scroller) took the key; if not,
    /// the document scrolls.
    fn key_scroll_scroller(&mut self, key: &KeyEvent) -> bool {
        use rustomium_gfx::{KeyScroll, WheelOutcome};
        let k = match key.key {
            Key::Named(NamedKey::ArrowDown) => KeyScroll::Line(0.0, 1.0),
            Key::Named(NamedKey::ArrowUp) => KeyScroll::Line(0.0, -1.0),
            Key::Named(NamedKey::ArrowRight) => KeyScroll::Line(1.0, 0.0),
            Key::Named(NamedKey::ArrowLeft) => KeyScroll::Line(-1.0, 0.0),
            Key::Named(NamedKey::PageDown) => KeyScroll::Page(1.0),
            Key::Named(NamedKey::PageUp) => KeyScroll::Page(-1.0),
            Key::Named(NamedKey::Space) if key.mods.shift => KeyScroll::Page(-1.0),
            Key::Named(NamedKey::Space) => KeyScroll::Page(1.0),
            Key::Named(NamedKey::Home) => KeyScroll::Start,
            Key::Named(NamedKey::End) => KeyScroll::End,
            _ => return false,
        };
        let time = self.ui.time();
        let state = self.content_view().state_mut();
        let Some(id) = state.key_scroller else {
            return false;
        };
        let chain = state.scrollers.chain_of(id);
        if chain.is_empty() {
            return false;
        }
        matches!(
            state.scrollers.key(&chain, k, time, true),
            WheelOutcome::Scrolled(_) | WheelOutcome::Contained
        )
    }

    /// Pointer handling for the scrollbars of the page's `overflow`
    /// scrollers: hover, thumb drags and track clicks, which scroll them
    /// on the compositor. Returns `true` if the event was consumed.
    fn scroller_bar_pointer(&mut self, event: &InputEvent) -> bool {
        use rustomium_gfx::scrollbar::{Axis, ScrollbarPart};
        let time = self.ui.time();
        match event {
            InputEvent::PointerMove(pos) => {
                if let Some(drag) = self.content_view().bar_drag {
                    let moved = match drag.bar.axis {
                        Axis::Vertical => pos.y - drag.start.y,
                        Axis::Horizontal => pos.x - drag.start.x,
                    };
                    let to = drag.bar.dragged(drag.from, moved);
                    let state = self.content_view().state_mut();
                    state.scrollers.scroll_to(drag.bar.id, to, time, false);
                    self.ui.request_redraw();
                    return true;
                }
                let over = if self.pointer_over_overlay(*pos) {
                    None
                } else {
                    self.content_view()
                        .state()
                        .and_then(|s| s.bar_at(*pos))
                        .map(|b| (b.id, b.axis))
                };
                if self.content_view().bar_hover != over {
                    self.content_view().bar_hover = over;
                    self.ui.request_redraw();
                }
                false
            }
            InputEvent::PointerDown {
                pos,
                button: PointerButton::Primary,
            } => {
                if self.pointer_over_overlay(*pos) {
                    return false;
                }
                let Some(bar) = self.content_view().state().and_then(|s| s.bar_at(*pos)) else {
                    return false;
                };
                // Something drawn over the scrollport takes the press.
                let doc = self.document_point(*pos);
                let state = self.content_view().state_mut();
                let Some(page) = &state.page else {
                    return false;
                };
                let chain = rustomium_gfx::scroller_chain_at(
                    &page.list,
                    doc,
                    state.scroll(time),
                    &state.scrollers.offsets(time),
                );
                if !chain.contains(&bar.id) {
                    return false;
                }
                let Some(part) = bar.part_at(*pos) else {
                    return false;
                };
                let from = state.scrollers.target(bar.id).unwrap_or(Vec2::ZERO);
                state.key_scroller = Some(bar.id);
                match part {
                    ScrollbarPart::Thumb => {
                        self.content_view().bar_drag = Some(BarDrag {
                            bar,
                            start: *pos,
                            from,
                        });
                    }
                    ScrollbarPart::Before | ScrollbarPart::After => {
                        let page = state.scrollers.node(bar.id).map_or(Size::ZERO, |n| n.port);
                        let sign = if part == ScrollbarPart::Before {
                            -1.0
                        } else {
                            1.0
                        };
                        let page_of =
                            |len: f32| sign * (len * rustomium_gfx::scroll::PAGE_SCROLL).max(40.0);
                        let to = match bar.axis {
                            Axis::Vertical => Vec2::new(from.x, from.y + page_of(page.height)),
                            Axis::Horizontal => Vec2::new(from.x + page_of(page.width), from.y),
                        };
                        state.scrollers.scroll_to(bar.id, to, time, true);
                    }
                }
                self.ui.blur();
                self.ui.request_redraw();
                true
            }
            InputEvent::PointerUp { .. } => {
                if self.content_view().bar_drag.take().is_some() {
                    self.ui.request_redraw();
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    /// Pointer handling for the page: scrollbar, hover and clicks. Returns
    /// `true` if the event was consumed.
    fn content_pointer(&mut self, event: &InputEvent) -> bool {
        if self.scroller_bar_pointer(event) {
            return true;
        }
        let rect = self.content_rect();
        let time = self.ui.time();
        match event {
            InputEvent::PointerMove(pos) => {
                if let Some((y0, scroll0)) = self.thumb_drag {
                    let ratio = self
                        .content_view()
                        .state()
                        .map_or(0.0, |s| s.drag_ratio(rect));
                    let x = self.page_target().x;
                    self.scroll_active_to(Vec2::new(x, scroll0 + (pos.y - y0) * ratio), false);
                    return true;
                }
                let inside = rect.contains(*pos) && !self.pointer_over_overlay(*pos);
                let over_bar = inside
                    && pos.x >= rect.x1 - 14.0
                    && self
                        .content_view()
                        .state()
                        .and_then(|s| s.thumb(rect, time, true))
                        .is_some();
                if self.content_view().thumb_hover != over_bar {
                    self.content_view().thumb_hover = over_bar;
                    self.ui.request_redraw();
                }
                if inside {
                    let doc = self.document_point(*pos);
                    self.commands.push(ShellCommand::ContentPointer(Some(doc)));
                    self.pointer_in_content = true;
                } else if self.pointer_in_content {
                    self.pointer_in_content = false;
                    self.commands.push(ShellCommand::ContentPointer(None));
                }
                false
            }
            InputEvent::PointerLeave => {
                if self.pointer_in_content {
                    self.pointer_in_content = false;
                    self.commands.push(ShellCommand::ContentPointer(None));
                }
                false
            }
            InputEvent::PointerDown {
                pos,
                button: PointerButton::Primary,
            } if rect.contains(*pos) && pos.x >= rect.x1 - 14.0 => {
                let Some(thumb) = self
                    .content_view()
                    .state()
                    .and_then(|s| s.thumb(rect, time, true))
                else {
                    return false;
                };
                self.ui.blur();
                let target = self.page_target();
                if pos.y >= thumb.y0 && pos.y <= thumb.y1 {
                    self.thumb_drag = Some((pos.y, target.y));
                    self.content_view().dragging = true;
                } else {
                    let page = rect.height() * 0.875;
                    let dy = if pos.y < thumb.y0 { -page } else { page };
                    self.scroll_active_to(Vec2::new(target.x, target.y + dy), true);
                }
                true
            }
            InputEvent::PointerUp { pos, button } => {
                if self.thumb_drag.take().is_some() {
                    self.content_view().dragging = false;
                    self.ui.request_redraw();
                    return true;
                }
                if let Some((start, b)) = self.content_press.take()
                    && b == *button
                {
                    let doc = self.document_point(*pos);
                    let mods = self.ui.modifiers();
                    self.commands.push(ShellCommand::ContentPress {
                        pos: doc,
                        button: *button,
                        mods,
                        down: false,
                    });
                    if rect.contains(*pos)
                        && (start.x - pos.x).abs() <= 5.0
                        && (start.y - pos.y).abs() <= 5.0
                    {
                        self.commands.push(ShellCommand::ContentClick {
                            pos: doc,
                            button: *button,
                            mods,
                        });
                    }
                }
                false
            }
            _ => false,
        }
    }

    /// Replaces all tabs (e.g. with the tabs restored at startup).
    pub fn set_tabs(&mut self, tabs: Vec<TabInfo>, active: usize) {
        if tabs.is_empty() {
            return;
        }
        self.active = active.min(tabs.len() - 1);
        self.tabs = tabs;
        self.rebuild_tabs();
        self.sync_omnibox();
        self.update_toolbar();
    }

    /// Inserts a tab at `index` (clamped); activates it if `activate`.
    /// Returns the tab's id.
    pub fn insert_tab(&mut self, index: usize, info: TabInfo, activate: bool) -> u64 {
        let index = index.min(self.tabs.len());
        let id = info.id;
        self.tabs.insert(index, info);
        if activate {
            self.active = index;
        } else if self.active >= index {
            self.active += 1;
        }
        self.rebuild_tabs();
        self.sync_omnibox();
        if activate {
            self.ui.blur();
        }
        self.update_toolbar();
        id
    }

    /// Index of the tab with `id`.
    pub fn tab_index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    /// Sets a tab's title.
    pub fn set_tab_title(&mut self, id: u64, title: &str) {
        if let Some(i) = self.tab_index(id)
            && self.tabs[i].title != title
        {
            self.tabs[i].title = title.to_owned();
            self.rebuild_tabs();
        }
    }

    /// Sets a tab's URL (and its omnibox text unless the user is editing it).
    pub fn set_tab_url(&mut self, id: u64, url: &str) {
        let Some(i) = self.tab_index(id) else { return };
        let editing = i == self.active && self.ui.focused() == Some(self.omnibox);
        let tab = &mut self.tabs[i];
        tab.url = url.to_owned();
        if !editing {
            tab.omnibox = url.to_owned();
            if i == self.active {
                self.sync_omnibox();
            }
        }
    }

    /// Sets a tab's icon (`None`: the globe).
    pub fn set_tab_favicon(&mut self, id: u64, favicon: Option<Favicon>) {
        if let Some(i) = self.tab_index(id)
            && self.tabs[i].favicon != favicon
        {
            self.tabs[i].favicon = favicon;
            self.rebuild_tabs();
        }
    }

    /// Sets a tab's speaker indicator (UI-002).
    pub fn set_tab_audio(&mut self, id: u64, audio: TabAudio) {
        if let Some(i) = self.tab_index(id)
            && self.tabs[i].audio != audio
        {
            self.tabs[i].audio = audio;
            self.rebuild_tabs();
        }
    }

    /// Sets a tab's capture indicator (camera, microphone); returns
    /// whether it changed.
    pub fn set_tab_capture(&mut self, id: u64, capture: (bool, bool)) -> bool {
        if let Some(i) = self.tab_index(id)
            && self.tabs[i].capture != capture
        {
            self.tabs[i].capture = capture;
            self.rebuild_tabs();
            return true;
        }
        false
    }

    /// A tab's capture indicator (camera, microphone).
    pub fn tab_capture(&self, id: u64) -> (bool, bool) {
        self.tab_index(id)
            .map_or((false, false), |i| self.tabs[i].capture)
    }

    /// A tab's speaker indicator.
    pub fn tab_audio(&self, id: u64) -> TabAudio {
        self.tab_index(id)
            .map_or(TabAudio::None, |i| self.tabs[i].audio)
    }

    /// Where tab `index`'s speaker button is (window coordinates), if it
    /// shows one.
    pub fn tab_audio_rect(&mut self, index: usize) -> Option<Rect> {
        let id = self.tab_nodes.get(index)?.audio?;
        Some(self.ui.rect(id))
    }

    /// Sets whether a tab is loading.
    pub fn set_tab_loading(&mut self, id: u64, loading: bool) {
        if let Some(i) = self.tab_index(id)
            && self.tabs[i].loading != loading
        {
            self.tabs[i].loading = loading;
            self.rebuild_tabs();
            self.update_toolbar();
        }
    }

    /// Sets the active tab's back/forward availability.
    pub fn set_navigation_state(&mut self, can_go_back: bool, can_go_forward: bool) {
        if (self.can_go_back, self.can_go_forward) != (can_go_back, can_go_forward) {
            self.can_go_back = can_go_back;
            self.can_go_forward = can_go_forward;
            self.update_toolbar();
        }
    }

    fn update_toolbar(&mut self) {
        let loading = self.tabs.get(self.active).is_some_and(|t| t.loading);
        let (back, forward) = (self.can_go_back, self.can_go_forward);
        if let Some(b) = self.ui.widget_mut::<Button>(self.back) {
            b.enabled = back;
        }
        if let Some(b) = self.ui.widget_mut::<Button>(self.forward) {
            b.enabled = forward;
        }
        if let Some(b) = self.ui.widget_mut::<Button>(self.reload) {
            b.icon = if loading { Icon::Close } else { Icon::Reload };
        }
        self.ui.request_redraw();
    }

    /// Sets the page shown for tab `id` (keeps its scroll offset, clamped).
    pub fn set_page(&mut self, id: u64, page: Option<PageView>) {
        let size = self.content_rect().size();
        let time = self.ui.time();
        // A background tab's page does not show: no repaint.
        let Some(view) = self.ui.widget_mut_quiet::<ContentView>(self.content) else {
            return;
        };
        let shown = view.active == id;
        let state = view.states.entry(id).or_default();
        match &page {
            Some(p) => state
                .scrollers
                .update_tree(&p.scrollers, p.scroll_seq, time),
            None => state.scrollers.clear(),
        }
        state.page = page;
        state.clamp(size, time);
        if shown {
            self.ui.invalidate();
        }
    }

    /// Scrolls tab `id`'s page to `offset` (document coordinates).
    pub fn scroll_page_to(&mut self, id: u64, offset: Vec2, animate: bool) {
        let size = self.content_rect().size();
        let time = self.ui.time();
        let state = self.content_view().states.entry(id).or_default();
        state.scroll_to(offset, size, time, animate);
        self.ui.request_redraw();
    }

    /// The offsets of tab `id`'s `overflow` scrollers that the compositor
    /// changed since the last call, numbered, for its renderer (see
    /// `rustomium_gfx::CompositorScrollers::take_updates`).
    pub fn take_scroller_updates(&mut self, id: u64) -> Option<(u64, Vec<(u64, Vec2)>)> {
        let time = self.ui.time();
        // Read-only for the widget tree (no repaint), as `page_scroll`.
        self.ui
            .widget_mut_quiet::<ContentView>(self.content)?
            .states
            .get_mut(&id)?
            .scrollers
            .take_updates(time)
    }

    /// Current scroll offset of tab `id`'s page.
    pub fn page_scroll(&mut self, id: u64) -> Vec2 {
        let time = self.ui.time();
        // Read-only: `content_view()` would invalidate the tree, and the
        // browser calls this after every paint (an idle window would then
        // repaint continuously).
        self.ui
            .widget::<ContentView>(self.content)
            .and_then(|v| v.states.get(&id))
            .map_or(Vec2::ZERO, |s| s.scroll(time))
    }

    /// Sets the cursor requested by the page of tab `id` (CSS `cursor`).
    pub fn set_page_cursor(&mut self, id: u64, cursor: CursorKind) {
        let state = self.content_view().states.entry(id).or_default();
        state.cursor = cursor;
    }

    /// The `overflow` scroller holding the focused element of tab `id`'s
    /// page (`None`: the document): scrolling keys scroll it (see
    /// `rustomium_gfx::CompositorScrollers::key`).
    pub fn set_page_key_scroller(&mut self, id: u64, scroller: Option<u64>) {
        let state = self.content_view().states.entry(id).or_default();
        state.key_scroller = scroller;
    }

    /// Whether the focused element of tab `id`'s page uses the arrow keys
    /// and Space itself (a form control), so they do not scroll the page.
    pub fn set_page_takes_keys(&mut self, id: u64, takes_keys: bool) {
        let state = self.content_view().states.entry(id).or_default();
        state.takes_keys = takes_keys;
    }

    /// Shows `link` in the status bubble of tab `id` and the hand cursor
    /// over the page while it is set.
    pub fn set_link_status(&mut self, id: u64, link: Option<String>) {
        let state = self.content_view().states.entry(id).or_default();
        if state.status != link {
            state.link = link.is_some();
            state.status = link;
            self.ui.request_redraw();
        }
    }

    /// Shows a non-blocking notice over the bottom of tab `id`'s page
    /// (such as "this page is slow"), or hides it (`None`).
    pub fn set_page_notice(&mut self, id: u64, notice: Option<String>) {
        let state = self.content_view().states.entry(id).or_default();
        if state.notice != notice {
            state.notice = notice;
            self.ui.request_redraw();
        }
    }

    /// The notice shown over tab `id`'s page, if any.
    pub fn page_notice(&self, id: u64) -> Option<&str> {
        self.ui
            .widget::<ContentView>(self.content)?
            .states
            .get(&id)?
            .notice
            .as_deref()
    }

    fn shortcut(&mut self, key: &KeyEvent) -> bool {
        let mods = key.mods;
        // F12, Ctrl+Shift+I and Ctrl+Shift+J: the developer tools (as in
        // Chrome), also from the tools' own window.
        let devtools = matches!(key.key, Key::Named(NamedKey::F12)) && !mods.command()
            || mods.ctrl && mods.shift && !mods.alt && (key.is_char('i') || key.is_char('j'));
        if devtools {
            if !key.repeat {
                self.close_popups();
                self.commands
                    .push(ShellCommand::Menu(MenuCommand::DevTools));
            }
            return true;
        }
        if self.panel {
            // A panel window's page gets every other key; Ctrl+W closes it.
            if mods.command() && !mods.shift && !mods.alt && key.is_char('w') {
                self.commands.push(ShellCommand::Close);
                return true;
            }
            return false;
        }
        // Shift+Esc: the task manager (as in Chrome).
        if let Key::Named(NamedKey::Escape) = key.key
            && mods.shift
            && !mods.command()
            && !mods.alt
        {
            self.close_popups();
            self.commands
                .push(ShellCommand::Menu(MenuCommand::TaskManager));
            return true;
        }
        // Esc stops a slow script while its notice is shown.
        if let Key::Named(NamedKey::Escape) = key.key
            && !mods.command()
            && !mods.shift
            && !mods.alt
            && let Some(id) = self.tabs.get(self.active).map(|t| t.id)
            && self
                .content_view()
                .states
                .get(&id)
                .is_some_and(|s| s.notice.is_some())
        {
            self.commands.push(ShellCommand::Stop);
            return true;
        }
        if mods.command() && key.is_char('f') && !mods.shift && !mods.alt {
            self.open_find();
            return true;
        }
        if let Key::Named(NamedKey::F3) = key.key {
            if self.find.tab.is_some() {
                self.find_step(!mods.shift);
            } else {
                self.open_find();
            }
            return true;
        }
        if mods.ctrl && mods.shift && mods.alt && key.is_char('t') {
            self.commands
                .push(ShellCommand::Menu(MenuCommand::ToggleTracing));
            return true;
        }
        if mods.ctrl && mods.shift && !mods.alt {
            match key.key {
                Key::Named(NamedKey::PageUp) => {
                    self.move_active_tab(-1);
                    return true;
                }
                Key::Named(NamedKey::PageDown) => {
                    self.move_active_tab(1);
                    return true;
                }
                _ => {}
            }
        }
        if mods.command() && !mods.alt {
            let menu = if key.is_char('j') && !mods.shift {
                Some(MenuCommand::Downloads)
            } else if key.is_char('h') && !mods.shift {
                Some(MenuCommand::History)
            } else if key.is_char('s') && !mods.shift {
                Some(MenuCommand::SavePage)
            } else if key.is_char('p') && !mods.shift {
                Some(MenuCommand::Print)
            } else {
                None
            };
            if let Some(m) = menu {
                self.close_popups();
                self.commands.push(ShellCommand::Menu(m));
                return true;
            }
            if key.is_char('r') && mods.shift {
                self.commands.push(ShellCommand::HardReload);
                return true;
            }
            if key.is_char('b') && mods.shift {
                self.commands
                    .push(ShellCommand::Bookmark(BookmarkCommand::ToggleBar));
                return true;
            }
        }
        if mods.command() {
            if key.is_char('t') && !mods.shift {
                self.add_tab();
                return true;
            }
            if key.is_char('n') && !mods.shift {
                self.commands.push(ShellCommand::NewWindow);
                return true;
            }
            if key.is_char('n') && mods.shift {
                self.close_popups();
                self.commands
                    .push(ShellCommand::Menu(MenuCommand::NewPrivateWindow));
                return true;
            }
            if key.is_char('d') && !mods.shift {
                self.commands.push(ShellCommand::ToggleBookmark);
                return true;
            }
            if key.is_char('w') {
                self.user_closes_tab(self.active);
                return true;
            }
            if key.is_char('l') {
                self.focus_omnibox();
                return true;
            }
            if key.is_char('r') {
                self.commands.push(ShellCommand::Reload);
                return true;
            }
            if let Key::Named(NamedKey::Tab) = key.key {
                let n = self.tabs.len();
                let next = if mods.shift {
                    (self.active + n - 1) % n
                } else {
                    (self.active + 1) % n
                };
                self.activate_tab(next);
                return true;
            }
            if let Key::Character(s) = &key.key
                && let Some(d) = s.chars().next().and_then(|c| c.to_digit(10))
                && (1..=9).contains(&d)
            {
                let index = if d == 9 {
                    self.tabs.len() - 1
                } else {
                    d as usize - 1
                };
                if index < self.tabs.len() {
                    self.activate_tab(index);
                }
                return true;
            }
        }
        match key.key {
            Key::Named(NamedKey::F6) => {
                self.focus_omnibox();
                true
            }
            Key::Named(NamedKey::F5) if mods.shift || mods.ctrl => {
                self.commands.push(ShellCommand::HardReload);
                true
            }
            Key::Named(NamedKey::F5) => {
                self.commands.push(ShellCommand::Reload);
                true
            }
            Key::Named(NamedKey::ArrowLeft) if mods.alt && !mods.ctrl => {
                self.commands.push(ShellCommand::Back);
                true
            }
            Key::Named(NamedKey::ArrowRight) if mods.alt && !mods.ctrl => {
                self.commands.push(ShellCommand::Forward);
                true
            }
            _ if mods.alt && !mods.ctrl && key.is_char('d') => {
                self.focus_omnibox();
                true
            }
            _ => false,
        }
    }

    fn process_actions(&mut self) {
        for action in self.ui.take_actions() {
            let source = action.source;
            match action.kind {
                ActionKind::Click if self.field_menu_click(source) => {}
                ActionKind::Click if self.overlay_click(source) => {}
                ActionKind::Click if self.bookmark_click(source) => {}
                ActionKind::MiddleClick if self.bookmark_middle_click(source) => {}
                ActionKind::Submit(_) if self.bookmark_submit(source) => {}
                ActionKind::Click if self.pdf_click(source) => {}
                ActionKind::Click if self.share_click(source) => {}
                ActionKind::Submit(ref text) if self.pdf_submit(source, text) => {}
                ActionKind::Submit(_) if self.prompt_submit(source) => {}
                ActionKind::Click => {
                    if source == self.new_tab {
                        self.add_tab();
                    } else if source == self.minimize {
                        self.commands.push(ShellCommand::Minimize);
                    } else if source == self.maximize {
                        self.commands.push(ShellCommand::ToggleMaximize);
                    } else if source == self.close {
                        self.commands.push(ShellCommand::Close);
                    } else if source == self.back {
                        self.commands.push(ShellCommand::Back);
                    } else if source == self.forward {
                        self.commands.push(ShellCommand::Forward);
                    } else if source == self.reload {
                        if self.tabs.get(self.active).is_some_and(|t| t.loading) {
                            self.commands.push(ShellCommand::Stop);
                        } else {
                            self.commands.push(ShellCommand::Reload);
                        }
                    } else if source == self.find.prev {
                        self.find_step(false);
                    } else if source == self.find.next {
                        self.find_step(true);
                    } else if source == self.find.close {
                        self.close_find();
                    } else if source == self.menu {
                        self.commands.push(ShellCommand::OpenMenu);
                    } else if source == self.omnibox {
                        // The star (not a click into the text): opens its
                        // dialog, or closes it.
                        let star = self
                            .ui
                            .widget_mut::<TextField>(self.omnibox)
                            .is_some_and(|f| f.take_trailing_click());
                        if !star {
                        } else if self.bookmark_editor_open() {
                            self.close_bookmark_editor(true);
                        } else {
                            self.commands.push(ShellCommand::ToggleBookmark);
                        }
                    } else if let Some(i) = self.tab_nodes.iter().position(|n| n.close == source) {
                        self.user_closes_tab(i);
                    } else if let Some(i) =
                        self.tab_nodes.iter().position(|n| n.audio == Some(source))
                    {
                        if let Some(t) = self.tabs.get(i) {
                            self.commands
                                .push(ShellCommand::ToggleTabMute { tab: t.id });
                        }
                    } else if let Some(i) = self
                        .tab_nodes
                        .iter()
                        .position(|n| n.capture == Some(source))
                    {
                        if let Some(t) = self.tabs.get(i) {
                            self.commands
                                .push(ShellCommand::StopTabCapture { tab: t.id });
                        }
                    } else if let Some(i) = self.tab_nodes.iter().position(|n| n.tab == source) {
                        self.activate_tab(i);
                    }
                }
                ActionKind::MiddleClick => {
                    if let Some(i) = self
                        .tab_nodes
                        .iter()
                        .position(|n| n.tab == source || n.close == source)
                    {
                        self.user_closes_tab(i);
                    }
                }
                ActionKind::TextChanged(text) if source == self.find.field => {
                    self.find_query_changed(text);
                }
                ActionKind::TextChanged(text) if source == self.omnibox => {
                    self.omnibox_edited(&text);
                    if let Some(tab) = self.tabs.get_mut(self.active) {
                        tab.omnibox = text;
                    }
                }
                ActionKind::Submit(text) if source == self.omnibox => self.submit_omnibox(text),
                _ => {}
            }
        }
    }

    /// Navigates the active tab to the omnibox text (a URL or a search).
    fn submit_omnibox(&mut self, text: String) {
        let url = text.trim().to_owned();
        if url.is_empty() {
            return;
        }
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.url = url.clone();
            tab.omnibox = url.clone();
            tab.title = url.clone();
        }
        if let Some(field) = self.ui.widget_mut::<TextField>(self.omnibox) {
            field.set_text(url.clone());
        }
        self.rebuild_tabs();
        self.commands.push(ShellCommand::Navigate(url));
        self.ui.blur();
    }

    /// Whether the find bar is open.
    pub fn find_open(&self) -> bool {
        self.find.tab.is_some()
    }

    /// The find bar's widgets: (text field, match count label).
    pub fn find_widgets(&self) -> (WidgetId, WidgetId) {
        (self.find.field, self.find.count)
    }

    /// Opens the find bar for the active tab (or refocuses it), selecting
    /// its text; an existing query is searched again when the bar opens.
    pub fn open_find(&mut self) {
        let Some(tab) = self.tabs.get(self.active).map(|t| t.id) else {
            return;
        };
        let reopened = self.find.tab != Some(tab);
        self.find.tab = Some(tab);
        if let Some(st) = self.ui.style_mut(self.find.row) {
            st.visible = true;
        }
        self.ui.focus(self.find.field);
        if let Some(field) = self.ui.widget_mut::<TextField>(self.find.field) {
            field.select_all();
        }
        if reopened && !self.find.query.is_empty() {
            self.commands.push(ShellCommand::Find {
                tab,
                query: self.find.query.clone(),
                forward: true,
                next: false,
            });
        }
        self.ui.invalidate();
    }

    /// Closes the find bar (the page's highlights are removed).
    pub fn close_find(&mut self) {
        let Some(tab) = self.find.tab.take() else {
            return;
        };
        if self.ui.focused() == Some(self.find.field) {
            self.ui.blur();
        }
        if let Some(st) = self.ui.style_mut(self.find.row) {
            st.visible = false;
        }
        self.set_find_count(String::new());
        self.commands.push(ShellCommand::StopFind { tab });
        self.ui.invalidate();
    }

    /// Shows the find results of tab `id`: match `active` (1-based, 0 for
    /// none) of `matches`.
    pub fn set_find_result(&mut self, id: u64, matches: u32, active: u32) {
        if self.find.tab != Some(id) || self.find.query.is_empty() {
            return;
        }
        self.set_find_count(format!("{active}/{matches}"));
    }

    fn set_find_count(&mut self, text: String) {
        if let Some(l) = self.ui.widget_mut::<Label>(self.find.count)
            && l.text() != text
        {
            l.set_text(text);
            self.ui.invalidate();
        }
    }

    fn find_query_changed(&mut self, text: String) {
        let Some(tab) = self.find.tab else { return };
        if text == self.find.query {
            return;
        }
        self.find.query.clone_from(&text);
        if text.is_empty() {
            self.set_find_count(String::new());
            self.commands.push(ShellCommand::StopFind { tab });
        } else {
            self.commands.push(ShellCommand::Find {
                tab,
                query: text,
                forward: true,
                next: false,
            });
        }
    }

    fn find_step(&mut self, forward: bool) {
        let Some(tab) = self.find.tab else { return };
        if self.find.query.is_empty() {
            return;
        }
        self.commands.push(ShellCommand::Find {
            tab,
            query: self.find.query.clone(),
            forward,
            next: true,
        });
    }

    /// Keys for the focused find field: Enter / Shift+Enter step through
    /// the matches, Escape closes the bar.
    fn find_key(&mut self, key: &KeyEvent) -> bool {
        if self.find.tab.is_none() || self.ui.focused() != Some(self.find.field) {
            return false;
        }
        match key.key {
            Key::Named(NamedKey::Enter) => {
                self.find_step(!key.mods.shift);
                true
            }
            Key::Named(NamedKey::Escape) => {
                self.close_find();
                true
            }
            _ => false,
        }
    }

    /// Shows whether the active page is bookmarked (the omnibox star).
    pub fn set_bookmarked(&mut self, on: bool) {
        // Checked first: `widget_mut` repaints the window, and this runs
        // whenever a renderer message arrives (an idle page's ping).
        let changed = self
            .ui
            .widget::<TextField>(self.omnibox)
            .is_some_and(|f| f.trailing_active != on);
        if changed && let Some(field) = self.ui.widget_mut::<TextField>(self.omnibox) {
            field.trailing_active = on;
        }
    }

    /// Navigates the active tab to `text` (a URL or a search) as typing it
    /// in the omnibox and pressing Enter would: the omnibox shows it and
    /// gives up the focus, so scrolling keys go to the page afterwards.
    /// Queues a [`ShellCommand::Navigate`] (see [`Self::take_commands`]).
    pub fn open_in_active_tab(&mut self, text: &str) {
        self.submit_omnibox(text.to_owned());
    }

    /// Focuses the omnibox and selects its text.
    pub fn focus_omnibox(&mut self) {
        self.ui.focus(self.omnibox);
        if let Some(field) = self.ui.widget_mut::<TextField>(self.omnibox) {
            field.select_all();
        }
    }

    /// Opens a new tab after the others, activates it and focuses the omnibox.
    pub fn add_tab(&mut self) {
        self.close_find();
        self.tabs.push(TabInfo::new_tab());
        self.active = self.tabs.len() - 1;
        self.rebuild_tabs();
        self.sync_omnibox();
        self.focus_omnibox();
    }

    /// Whether the page of tab `id` has to be asked before the user closes
    /// the tab.
    pub fn set_tab_asks(&mut self, id: u64, asks: bool) {
        self.asking_tabs.retain(|t| *t != id);
        if asks {
            self.asking_tabs.push(id);
        }
    }

    /// The user closes tab `index`.
    fn user_closes_tab(&mut self, index: usize) {
        match self.tabs.get(index) {
            Some(t) if self.tabs.len() > 1 && self.asking_tabs.contains(&t.id) => {
                self.commands.push(ShellCommand::CloseTab(t.id));
            }
            _ => self.close_tab(index),
        }
    }

    /// Closes tab `index`; closing the last tab asks to close the window.
    pub fn close_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        if self.tabs.len() == 1 {
            self.commands.push(ShellCommand::Close);
            return;
        }
        if index == self.active {
            self.close_find();
        }
        self.tabs.remove(index);
        if self.active > index || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        self.rebuild_tabs();
        self.sync_omnibox();
    }

    /// Activates tab `index`.
    pub fn activate_tab(&mut self, index: usize) {
        if index >= self.tabs.len() || index == self.active {
            return;
        }
        self.close_find();
        self.hide_autofill();
        // The prompt belongs to the page it came from.
        self.show_password_prompt(None);
        // Activated from the keyboard (focus on a tab): focus stays in the
        // strip; otherwise the page gets it.
        let keyboard = self
            .ui
            .focused()
            .is_some_and(|f| self.tab_nodes.iter().any(|n| n.tab == f));
        self.active = index;
        self.rebuild_tabs();
        self.sync_omnibox();
        if keyboard {
            if let Some(n) = self.tab_nodes.get(index) {
                let tab = n.tab;
                self.ui.focus_with_keyboard(tab);
            }
        } else {
            self.ui.blur();
        }
    }

    fn sync_omnibox(&mut self) {
        self.close_field_menu();
        self.close_omnibox_dropdown();
        let Some(text) = self.tabs.get(self.active).map(|t| t.omnibox.clone()) else {
            return;
        };
        if let Some(field) = self.ui.widget_mut::<TextField>(self.omnibox) {
            field.set_text(text);
        }
    }

    fn rebuild_tabs(&mut self) {
        // Keyboard focus on a tab survives the rebuild (same index).
        let focused_tab = self
            .ui
            .focused()
            .and_then(|f| self.tab_nodes.iter().position(|n| n.tab == f));
        self.rebuild_tab_widgets();
        if let Some(i) = focused_tab {
            let i = i.min(self.tab_nodes.len().saturating_sub(1));
            if let Some(n) = self.tab_nodes.get(i) {
                let tab = n.tab;
                self.ui.focus_with_keyboard(tab);
            }
        }
        self.sync_pdf_bar();
    }

    fn rebuild_tab_widgets(&mut self) {
        let m = self.ui.theme().metrics;
        self.ui.clear_children(self.tabs_area);
        self.tab_nodes.clear();
        let count = self.tabs.len();
        for (i, info) in self.tabs.clone().into_iter().enumerate() {
            let active = i == self.active;
            let separator = !active && i + 1 != self.active && i + 1 < count;
            let tab = self.ui.add(
                self.tabs_area,
                TabWidget { active, separator },
                Style::row()
                    .height(Length::Fixed(m.tab_height))
                    .main_range(m.tab_min_width, m.tab_max_width)
                    .padding(Insets::new(0.0, 8.0, 4.0, 14.0))
                    .gap(8.0),
            );
            if info.loading {
                self.ui.add(tab, Spinner, Style::fixed(16.0, 16.0));
            } else if let Some(Favicon(image)) = &info.favicon {
                self.ui
                    .add(tab, FaviconView(image.clone()), Style::fixed(16.0, 16.0));
            } else {
                self.ui
                    .add(tab, IconView::new(Icon::Globe), Style::fixed(16.0, 16.0));
            }
            let label = Label::new(info.title)
                .size(m.tab_font_size)
                .weight(if active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .color(if active {
                    |t: &Theme| t.palette.text
                } else {
                    |t: &Theme| t.palette.text_secondary
                });
            self.ui.add(
                tab,
                label,
                Style::default()
                    .width(Length::Flex(1.0))
                    .height(Length::Flex(1.0)),
            );
            // The capture indicator (WebRTC v3): the camera, else the
            // microphone, while the page captures.
            let capture = match info.capture {
                (true, _) => Some(Icon::Camera),
                (false, true) => Some(Icon::Microphone),
                (false, false) => None,
            };
            let capture = capture.map(|icon| {
                self.ui.add(
                    tab,
                    Button {
                        tab_stop: false,
                        ..Button::new(icon).icon_size(16.0)
                    },
                    Style::fixed(20.0, 20.0),
                )
            });
            // The speaker (UI-002): click to mute or unmute the tab.
            let audio = match info.audio {
                TabAudio::None => None,
                TabAudio::Audible => Some(Icon::Speaker),
                TabAudio::Muted => Some(Icon::SpeakerMuted),
            }
            .map(|icon| {
                self.ui.add(
                    tab,
                    Button {
                        tab_stop: false,
                        ..Button::new(icon).icon_size(16.0)
                    },
                    Style::fixed(20.0, 20.0),
                )
            });
            let close = self.ui.add(
                tab,
                Button {
                    tab_stop: false,
                    ..Button::new(Icon::Close).icon_size(16.0)
                },
                Style::fixed(20.0, 20.0),
            );
            self.tab_nodes.push(TabNodes {
                tab,
                close,
                audio,
                capture,
            });
        }
        self.new_tab = self.ui.add(
            self.tabs_area,
            Button::new(Icon::Plus).icon_size(18.0),
            Style::fixed(28.0, 28.0)
                .margin(Insets::new(0.0, 0.0, 0.0, m.tab_radius))
                .align_self(Align::Center),
        );
        // Remaining space is the draggable caption area.
        self.ui.add(
            self.tabs_area,
            Panel::new(),
            Style::default()
                .width(Length::Flex(0.0001))
                .main_range(40.0, f32::INFINITY),
        );
        let active_id = self.tabs.get(self.active).map_or(0, |t| t.id);
        let ids: Vec<u64> = self.tabs.iter().map(|t| t.id).collect();
        let content = self.content_view();
        content.active = active_id;
        content.states.retain(|id, _| ids.contains(id));
        self.ui.refresh_hover();
        self.ui.invalidate();
    }
}

/// Parameters for [`render_screenshot`].
#[derive(Clone, Debug, PartialEq)]
pub struct ScreenshotOptions {
    /// Width in logical pixels.
    pub width: u32,
    /// Height in logical pixels.
    pub height: u32,
    /// Device scale factor.
    pub scale: f32,
    /// Theme.
    pub theme: Theme,
    /// Draw the custom title bar with window controls.
    pub custom_frame: bool,
}

impl Default for ScreenshotOptions {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 800,
            scale: 1.0,
            theme: Theme::light(),
            custom_frame: true,
        }
    }
}

/// Renders a freshly built shell headlessly with the CPU renderer, using only
/// the bundled font so the result is identical on every OS.
pub fn render_screenshot(options: &ScreenshotOptions) -> rustomium_gfx::RgbaImage {
    let mut shell = BrowserShell::new(ShellOptions {
        theme: options.theme.clone(),
        custom_frame: options.custom_frame,
        fonts: FontContext::bundled_only(),
    });
    render_shell(&mut shell, options)
}

/// Renders an existing shell headlessly (after setting its size).
pub fn render_shell(
    shell: &mut BrowserShell,
    options: &ScreenshotOptions,
) -> rustomium_gfx::RgbaImage {
    render_shell_with_videos(shell, options, &rustomium_gfx::NoVideo)
}

/// [`render_shell`], drawing the page's `Video` items (videos, WebGL
/// canvases) from `videos`.
pub fn render_shell_with_videos(
    shell: &mut BrowserShell,
    options: &ScreenshotOptions,
    videos: &dyn rustomium_gfx::VideoFrames,
) -> rustomium_gfx::RgbaImage {
    shell.set_size(Size::new(options.width as f32, options.height as f32));
    let scale = options.scale.max(0.1);
    shell.set_device_scale(scale);
    let list = shell.paint();
    let width = (options.width as f32 * scale).round() as u32;
    let height = (options.height as f32 * scale).round() as u32;
    rustomium_gfx::CpuRenderer::deterministic().render_with_videos(
        &list,
        width,
        height,
        scale,
        shell.background(),
        videos,
    )
}
