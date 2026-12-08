//! Browser UI drawn over the page: the downloads button (with its
//! progress ring) and bubble (FEA-004), the "Save password?" bubble
//! anchored to the omnibox and the sign-in dropdown (FEA-007), and the app
//! menu. All of it is browser UI: pages cannot draw or click it.
//!
//! Pop-ups live in zero-size anchors that are children of the content
//! view, so they paint over the page and take pointer events before it;
//! their position is set with [`Style::offset`] from the anchor widgets'
//! rectangles at paint time.

use rustomium_gfx::{BoxShadow, Color, CornerRadii, Insets, Path, Point, Rect, Shape, Size, Vec2};
use rustomium_text::FontWeight;

use super::{BrowserShell, ShellCommand};
use crate::event::{CursorKind, InputEvent, Key, KeyEvent, NamedKey};
use crate::icons::{Icon, draw_icon};
use crate::impl_as_any;
use crate::theme::Theme;
use crate::tree::Ui;
use crate::widget::{
    Align, Justify, LayoutCx, Length, PaintCx, Semantics, Style, Widget, WidgetId,
};
use crate::widgets::{Button, IconView, Label, baseline_in};

/// State of a download shown in the bubble.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadItemState {
    /// Receiving data.
    InProgress,
    /// Paused or interrupted (resumable).
    Paused,
    /// Finished.
    Complete,
    /// Failed or cancelled (retryable).
    Failed,
    /// A dangerous file waiting for the user's decision.
    Dangerous,
}

/// A download as the shell shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct DownloadItemView {
    /// The download's id.
    pub id: i64,
    /// The file name.
    pub name: String,
    /// Status line (`1.2 MB of 5 MB`, `Done`, …).
    pub status: String,
    /// Progress in 0..=1 when known.
    pub progress: Option<f32>,
    /// State.
    pub state: DownloadItemState,
}

/// What the user asked for in the downloads bubble.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadCommand {
    /// Open the file.
    Open(i64),
    /// Keep a dangerous file.
    Keep(i64),
    /// Delete a dangerous file.
    Discard(i64),
    /// Cancel a running download.
    Cancel(i64),
    /// Pause a running download.
    Pause(i64),
    /// Resume a paused download.
    Resume(i64),
    /// Restart a failed download.
    Retry(i64),
    /// Open `rustomium://downloads`.
    ShowAll,
}

/// The "Save password?" prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasswordPromptView {
    /// The username (may be empty).
    pub username: String,
    /// An existing sign-in gets a new password ("Update password?").
    pub update: bool,
    /// The site (shown under the title).
    pub origin: String,
}

/// The user's answer to the "Save password?" prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasswordPromptCommand {
    /// Save (or update) the password.
    Save,
    /// Never save for this site.
    Never,
    /// Not now.
    Dismiss,
}

/// An entry of the sign-in dropdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutofillItem {
    /// Main line (username, "Use suggested password").
    pub title: String,
    /// Second line (the other site's origin, the password preview).
    pub subtitle: Option<String>,
}

/// An app menu entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuCommand {
    /// New tab (Ctrl+T).
    NewTab,
    /// New window (Ctrl+N).
    NewWindow,
    /// New private window (Ctrl+Shift+N): its tabs keep cookies and site
    /// data in memory until the last private window closes.
    NewPrivateWindow,
    /// History (Ctrl+H).
    History,
    /// Downloads (Ctrl+J).
    Downloads,
    /// Bookmarks.
    Bookmarks,
    /// Passwords.
    Passwords,
    /// Save page as (Ctrl+S).
    SavePage,
    /// Print to PDF (Ctrl+P).
    Print,
    /// Settings.
    Settings,
    /// The task manager (Shift+Esc, UI-051).
    TaskManager,
    /// The developer tools of the active tab (F12, Ctrl+Shift+I; opens
    /// them or closes them).
    DevTools,
    /// Start a performance trace, or stop and save it (Ctrl+Shift+Alt+T; not
    /// in the menu).
    ToggleTracing,
}

const MENU: &[(MenuCommand, &str, &str)] = &[
    (MenuCommand::NewTab, "New tab", "Ctrl+T"),
    (MenuCommand::NewWindow, "New window", "Ctrl+N"),
    (
        MenuCommand::NewPrivateWindow,
        "New private window",
        "Ctrl+Shift+N",
    ),
    (MenuCommand::History, "History", "Ctrl+H"),
    (MenuCommand::Downloads, "Downloads", "Ctrl+J"),
    (MenuCommand::Bookmarks, "Bookmarks", ""),
    (MenuCommand::Passwords, "Passwords", ""),
    (MenuCommand::SavePage, "Save page as…", "Ctrl+S"),
    (MenuCommand::Print, "Print to PDF…", "Ctrl+P"),
    (MenuCommand::TaskManager, "Task manager", "Shift+Esc"),
    (MenuCommand::DevTools, "Developer tools", "F12"),
    (MenuCommand::Settings, "Settings", ""),
];

const BUBBLE_WIDTH: f32 = 360.0;
const PASSWORD_WIDTH: f32 = 330.0;
const MENU_WIDTH: f32 = 260.0;
const ROW_HEIGHT: f32 = 52.0;
/// Most downloads listed in the bubble.
const BUBBLE_ITEMS: usize = 5;

/// The pop-up background: rounded, bordered, with a soft shadow. Takes
/// the clicks that land on it (they never reach the page).
#[derive(Debug, Default)]
struct Bubble;

impl Widget for Bubble {
    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        let p = &cx.theme.palette;
        let radii = CornerRadii::uniform(10.0);
        cx.list.box_shadow(BoxShadow {
            rect: cx.rect,
            radii,
            offset: Vec2::new(0.0, 2.0),
            blur: 12.0,
            spread: 0.0,
            color: Color::rgba(0, 0, 0, 60),
            inset: false,
        });
        cx.list.fill(Shape::RoundedRect(cx.rect, radii), p.toolbar);
        cx.list.uniform_border(cx.rect, radii, 1.0, p.divider);
    }

    fn interactive(&self) -> bool {
        true
    }

    impl_as_any!();
}

/// A text button: filled with the accent (primary) or outlined.
#[derive(Debug)]
pub struct TextButton {
    text: String,
    primary: bool,
}

impl TextButton {
    pub(super) fn new(text: &str, primary: bool) -> Self {
        Self {
            text: text.to_owned(),
            primary,
        }
    }
}

impl Widget for TextButton {
    fn measure(&mut self, cx: &mut LayoutCx<'_>) -> Size {
        let style = cx.theme.text_style(13.0, FontWeight::MEDIUM);
        let shaped = cx.fonts.shape(&self.text, &style);
        Size::new((shaped.width + 28.0).ceil(), 30.0)
    }

    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        let p = &cx.theme.palette;
        let r = cx.rect;
        let radius = r.height() / 2.0;
        let fg = if self.primary {
            let bg = if cx.state.pressed {
                p.accent.mix(Color::BLACK, 0.2)
            } else if cx.state.hot {
                p.accent.mix(Color::BLACK, 0.1)
            } else {
                p.accent
            };
            cx.list.fill_rounded_rect(r, radius, bg);
            Color::WHITE
        } else {
            cx.list.uniform_border(
                r.inflate(-0.5, -0.5),
                CornerRadii::uniform(radius),
                1.0,
                p.divider,
            );
            if cx.state.hot || cx.state.pressed {
                cx.list.fill_rounded_rect(r, radius, p.hover_overlay);
            }
            p.accent
        };
        let style = cx.theme.text_style(13.0, FontWeight::MEDIUM);
        let shaped = cx.fonts.shape_truncated(&self.text, &style, r.width());
        let x = r.x0 + (r.width() - shaped.width) / 2.0;
        cx.list
            .text(&shaped, Point::new(x, baseline_in(r, &shaped)), fg);
        if cx.state.focus_visible {
            focus_ring(cx, r, radius + 2.0);
        }
    }

    fn interactive(&self) -> bool {
        true
    }

    fn focusable(&self) -> bool {
        true
    }

    fn focus_on_click(&self) -> bool {
        false
    }

    fn semantics(&self) -> Option<Semantics> {
        Some(Semantics::new(accesskit::Role::Button).label(self.text.clone()))
    }

    fn cursor(&self) -> CursorKind {
        CursorKind::Pointer
    }

    impl_as_any!();
}

/// The keyboard focus ring: a 2 px accent outline just outside `r`.
pub(crate) fn focus_ring(cx: &mut PaintCx<'_>, r: Rect, radius: f32) {
    cx.list.uniform_border(
        r.inflate(2.0, 2.0),
        CornerRadii::uniform(radius),
        cx.theme.metrics.focus_ring,
        cx.theme.palette.accent,
    );
}

/// A clickable list row: a title, an optional second line and an
/// optional trailing text (menu shortcuts).
#[derive(Debug)]
struct ListRow {
    title: String,
    subtitle: Option<String>,
    trailing: String,
    icon: Option<Icon>,
}

impl Widget for ListRow {
    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        let p = &cx.theme.palette;
        let r = cx.rect;
        if cx.state.hot || cx.state.pressed {
            cx.list.fill_rect(r, p.hover_overlay);
        }
        let mut x = r.x0 + 16.0;
        if let Some(icon) = self.icon {
            let c = r.center();
            draw_icon(
                cx.list,
                icon,
                Rect::new(x, c.y - 9.0, x + 18.0, c.y + 9.0),
                p.icon,
            );
            x += 30.0;
        }
        let trailing_w = if self.trailing.is_empty() {
            0.0
        } else {
            let style = cx.theme.text_style(12.0, FontWeight::NORMAL);
            let shaped = cx.fonts.shape(&self.trailing, &style);
            let tx = r.x1 - 16.0 - shaped.width;
            cx.list.text(
                &shaped,
                Point::new(tx, baseline_in(r, &shaped)),
                p.text_secondary,
            );
            shaped.width + 16.0
        };
        let width = (r.x1 - 16.0 - trailing_w - x).max(0.0);
        let title_style = cx.theme.text_style(14.0, FontWeight::NORMAL);
        let title = cx.fonts.shape_truncated(&self.title, &title_style, width);
        match &self.subtitle {
            None => {
                cx.list
                    .text(&title, Point::new(x, baseline_in(r, &title)), p.text);
            }
            Some(sub) => {
                let top = Rect::new(r.x0, r.y0 + 4.0, r.x1, r.center().y + 1.0);
                let bottom = Rect::new(r.x0, r.center().y - 1.0, r.x1, r.y1 - 4.0);
                cx.list
                    .text(&title, Point::new(x, baseline_in(top, &title)), p.text);
                let sub_style = cx.theme.text_style(12.0, FontWeight::NORMAL);
                let sub = cx.fonts.shape_truncated(sub, &sub_style, width);
                cx.list.text(
                    &sub,
                    Point::new(x, baseline_in(bottom, &sub)),
                    p.text_secondary,
                );
            }
        }
        if cx.state.focus_visible {
            cx.list.uniform_border(
                r.inflate(-2.0, -2.0),
                CornerRadii::uniform(4.0),
                cx.theme.metrics.focus_ring,
                cx.theme.palette.accent,
            );
        }
    }

    fn interactive(&self) -> bool {
        true
    }

    fn focusable(&self) -> bool {
        true
    }

    fn focus_on_click(&self) -> bool {
        false
    }

    fn semantics(&self) -> Option<Semantics> {
        let mut s = Semantics::new(accesskit::Role::MenuItem).label(self.title.clone());
        s.description = self.subtitle.clone();
        if !self.trailing.is_empty() {
            s.shortcut = Some(self.trailing.clone());
        }
        Some(s)
    }

    fn cursor(&self) -> CursorKind {
        CursorKind::Pointer
    }

    impl_as_any!();
}

/// The toolbar's downloads button: a download icon with a progress ring
/// while downloads run.
#[derive(Debug, Default)]
pub struct DownloadsButton {
    /// Overall progress (0..=1) of running downloads, `None` when idle.
    pub progress: Option<f32>,
    /// A dangerous download waits for a decision (red dot).
    pub attention: bool,
}

impl Widget for DownloadsButton {
    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        let p = &cx.theme.palette;
        let r = cx.rect;
        if cx.state.pressed {
            cx.list.fill(Shape::Ellipse(r), p.pressed_overlay);
        } else if cx.state.hot {
            cx.list.fill(Shape::Ellipse(r), p.hover_overlay);
        }
        let c = r.center();
        if let Some(progress) = self.progress {
            let radius = r.width().min(r.height()) / 2.0 - 3.0;
            cx.list.stroke(
                Shape::Path(Path::circle(c, radius)),
                p.divider,
                rustomium_gfx::StrokeStyle::new(2.5),
            );
            let sweep = std::f32::consts::TAU * progress.clamp(0.02, 1.0);
            let mut arc = Path::new();
            arc.arc(c, radius, -std::f32::consts::FRAC_PI_2, sweep);
            cx.list.stroke(
                Shape::Path(arc),
                p.accent,
                rustomium_gfx::StrokeStyle::round(2.5),
            );
        }
        let size = if self.progress.is_some() { 14.0 } else { 20.0 };
        let half = size / 2.0;
        draw_icon(
            cx.list,
            Icon::Download,
            Rect::new(c.x - half, c.y - half, c.x + half, c.y + half),
            p.icon,
        );
        if self.attention {
            let dot = Point::new(r.x1 - 7.0, r.y0 + 7.0);
            cx.list
                .fill(Shape::Path(Path::circle(dot, 4.0)), Color::rgb(217, 48, 37));
        }
        if cx.state.focus_visible {
            cx.list.uniform_border(
                r.inflate(-1.0, -1.0),
                CornerRadii::uniform(r.height() / 2.0),
                cx.theme.metrics.focus_ring,
                p.accent,
            );
        }
    }

    fn interactive(&self) -> bool {
        true
    }

    fn focusable(&self) -> bool {
        true
    }

    fn focus_on_click(&self) -> bool {
        false
    }

    fn semantics(&self) -> Option<Semantics> {
        let mut s = Semantics::new(accesskit::Role::Button).label("Downloads");
        s.has_popup = true;
        if let Some(p) = self.progress {
            s.description = Some(format!("{:.0}% downloaded", p * 100.0));
        }
        Some(s)
    }

    impl_as_any!();
}

/// Which pop-up is open (one at a time; the password prompt is separate).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Popup {
    Downloads,
    Menu,
    Autofill,
}

/// Widgets and state of the overlays.
#[derive(Debug)]
pub(super) struct Overlays {
    downloads_button: WidgetId,
    downloads_bubble: WidgetId,
    download_actions: Vec<(WidgetId, DownloadCommand)>,
    show_all: Option<WidgetId>,
    downloads: Vec<DownloadItemView>,
    password_bubble: WidgetId,
    password_save: Option<WidgetId>,
    password_never: Option<WidgetId>,
    password_close: Option<WidgetId>,
    password: Option<PasswordPromptView>,
    autofill_bubble: WidgetId,
    autofill_rows: Vec<WidgetId>,
    /// Tab and anchor (document rect of the field) of the dropdown.
    autofill: Option<(u64, Rect)>,
    menu_bubble: WidgetId,
    menu_rows: Vec<(WidgetId, MenuCommand)>,
    open: Option<Popup>,
    /// The widget that had keyboard focus when the open pop-up opened.
    opener: Option<WidgetId>,
    /// The page request prompt and the pop-ups blocked button
    /// (prompt.rs).
    pub(super) prompt: super::prompt::PromptState,
}

fn anchor(ui: &mut Ui, content: WidgetId) -> WidgetId {
    ui.add(
        content,
        crate::widgets::Panel::new(),
        Style::fixed(0.0, 0.0)
            .align(Align::Start)
            .align_self(Align::Start),
    )
}

pub(super) fn hidden_bubble(ui: &mut Ui, parent: WidgetId, width: f32) -> WidgetId {
    let id = ui.add(
        parent,
        Bubble,
        Style::column()
            .width(Length::Fixed(width))
            .height(Length::Fixed(10.0))
            .padding(Insets::new(8.0, 0.0, 8.0, 0.0))
            .align(Align::Start),
    );
    if let Some(s) = ui.style_mut(id) {
        s.visible = false;
    }
    id
}

impl Overlays {
    /// Adds the downloads button to `toolbar` (before its last `before_last`
    /// children) and the pop-up anchors to `content`.
    pub(super) fn new(ui: &mut Ui, toolbar: WidgetId, content: WidgetId, button_size: f32) -> Self {
        let index = ui.children(toolbar).len().saturating_sub(2);
        let downloads_button = ui.insert(
            toolbar,
            index,
            DownloadsButton::default(),
            Style::fixed(button_size, button_size),
        );
        if let Some(s) = ui.style_mut(downloads_button) {
            s.visible = false;
        }
        let a = anchor(ui, content);
        let downloads_bubble = hidden_bubble(ui, a, BUBBLE_WIDTH);
        let a = anchor(ui, content);
        let password_bubble = hidden_bubble(ui, a, PASSWORD_WIDTH);
        let a = anchor(ui, content);
        let autofill_bubble = hidden_bubble(ui, a, 280.0);
        let a = anchor(ui, content);
        let menu_bubble = hidden_bubble(ui, a, MENU_WIDTH);
        let a = anchor(ui, content);
        let prompt = super::prompt::PromptState::new(ui, toolbar, a, button_size);
        Overlays {
            downloads_button,
            downloads_bubble,
            download_actions: Vec::new(),
            show_all: None,
            downloads: Vec::new(),
            password_bubble,
            password_save: None,
            password_never: None,
            password_close: None,
            password: None,
            autofill_bubble,
            autofill_rows: Vec::new(),
            autofill: None,
            menu_bubble,
            menu_rows: Vec::new(),
            open: None,
            opener: None,
            prompt,
        }
    }

    fn bubble_of(&self, popup: Popup) -> WidgetId {
        match popup {
            Popup::Downloads => self.downloads_bubble,
            Popup::Menu => self.menu_bubble,
            Popup::Autofill => self.autofill_bubble,
        }
    }
}

pub(super) fn set_visible(ui: &mut Ui, id: WidgetId, visible: bool) {
    // Checked first: `style_mut` repaints the window (this runs whenever a
    // renderer message arrives).
    if ui.style(id).is_some_and(|s| s.visible != visible)
        && let Some(s) = ui.style_mut(id)
    {
        s.visible = visible;
    }
}

pub(super) fn set_height(ui: &mut Ui, id: WidgetId, height: f32) {
    if let Some(s) = ui.style_mut(id) {
        s.height = Length::Fixed(height);
    }
}

fn label(text: &str, size: f32, weight: FontWeight, secondary: bool) -> Label {
    let l = Label::new(text).size(size).weight(weight);
    if secondary {
        l.color(|t: &Theme| t.palette.text_secondary)
    } else {
        l
    }
}

impl BrowserShell {
    /// The downloads button in the toolbar.
    pub fn downloads_button(&self) -> WidgetId {
        self.overlays.downloads_button
    }

    /// Whether the downloads bubble is open.
    pub fn downloads_bubble_open(&self) -> bool {
        self.overlays.open == Some(Popup::Downloads)
    }

    /// Whether the app menu is open.
    pub fn menu_open(&self) -> bool {
        self.overlays.open == Some(Popup::Menu)
    }

    /// Whether the "Save password?" bubble is shown.
    pub fn password_prompt_open(&self) -> bool {
        self.overlays.password.is_some()
    }

    /// The "Save password?" bubble.
    pub(super) fn password_bubble(&self) -> WidgetId {
        self.overlays.password_bubble
    }

    /// Whether the sign-in dropdown is shown.
    pub fn autofill_open(&self) -> bool {
        self.overlays.open == Some(Popup::Autofill)
    }

    /// The downloads bubble's action buttons (tests).
    pub fn download_action_widgets(&self) -> Vec<(WidgetId, DownloadCommand)> {
        self.overlays.download_actions.clone()
    }

    /// The password prompt's (Save, Never) buttons (tests).
    pub fn password_prompt_widgets(&self) -> Option<(WidgetId, WidgetId)> {
        Some((self.overlays.password_save?, self.overlays.password_never?))
    }

    /// The sign-in dropdown's rows (tests).
    pub fn autofill_rows(&self) -> Vec<WidgetId> {
        self.overlays.autofill_rows.clone()
    }

    /// The app menu's rows (tests).
    pub fn menu_rows(&self) -> Vec<(WidgetId, MenuCommand)> {
        self.overlays.menu_rows.clone()
    }

    /// Shows this window's recent downloads (newest first): the toolbar
    /// button appears with the first download and shows a progress ring
    /// while some run.
    pub fn set_downloads(&mut self, items: Vec<DownloadItemView>) {
        self.set_downloads_with(items, true);
    }

    /// [`BrowserShell::set_downloads`]; `open_new`: open the bubble for a
    /// new download (only in the window that started it).
    pub fn set_downloads_with(&mut self, items: Vec<DownloadItemView>, open_new: bool) {
        if items == self.overlays.downloads {
            return;
        }
        let running: Vec<&DownloadItemView> = items
            .iter()
            .filter(|d| d.state == DownloadItemState::InProgress)
            .collect();
        let progress = (!running.is_empty()).then(|| {
            let known: Vec<f32> = running.iter().filter_map(|d| d.progress).collect();
            if known.is_empty() {
                0.05
            } else {
                known.iter().sum::<f32>() / known.len() as f32
            }
        });
        let attention = items
            .iter()
            .any(|d| d.state == DownloadItemState::Dangerous);
        let id = self.overlays.downloads_button;
        if let Some(b) = self.ui.widget_mut::<DownloadsButton>(id) {
            b.progress = progress;
            b.attention = attention;
        }
        set_visible(&mut self.ui, id, !items.is_empty());
        let first_new = self.overlays.downloads.is_empty()
            || items.first().map(|d| d.id) != self.overlays.downloads.first().map(|d| d.id);
        self.overlays.downloads = items;
        if self.downloads_bubble_open() {
            self.build_downloads_bubble();
        } else if open_new && first_new && !self.overlays.downloads.is_empty() {
            // A new download: show the bubble, as other browsers do.
            self.open_popup(Popup::Downloads);
        }
        self.ui.request_redraw();
    }

    /// Opens or closes the downloads bubble.
    pub fn toggle_downloads_bubble(&mut self) {
        if self.downloads_bubble_open() {
            self.close_popups();
        } else {
            self.open_popup(Popup::Downloads);
        }
    }

    /// Opens or closes the app menu.
    pub fn toggle_menu(&mut self) {
        if self.menu_open() {
            self.close_popups();
        } else {
            self.open_popup(Popup::Menu);
        }
    }

    /// Shows (or with `None` hides) the "Save password?" bubble under the
    /// omnibox.
    pub fn show_password_prompt(&mut self, prompt: Option<PasswordPromptView>) {
        if prompt == self.overlays.password {
            return;
        }
        let bubble = self.overlays.password_bubble;
        self.ui.clear_children(bubble);
        self.overlays.password_save = None;
        self.overlays.password_never = None;
        self.overlays.password_close = None;
        let Some(view) = prompt.clone() else {
            self.overlays.password = None;
            set_visible(&mut self.ui, bubble, false);
            self.ui.request_redraw();
            return;
        };
        let ui = &mut self.ui;
        let header = ui.add(
            bubble,
            crate::widgets::Panel::new(),
            Style::row()
                .height(Length::Fixed(36.0))
                .padding(Insets::new(0.0, 8.0, 0.0, 16.0))
                .gap(10.0),
        );
        ui.add(header, IconView::new(Icon::Key), Style::fixed(18.0, 18.0));
        let title = if view.update {
            "Update password?"
        } else {
            "Save password?"
        };
        ui.add(
            header,
            label(title, 15.0, FontWeight::MEDIUM, false),
            Style::default()
                .width(Length::Flex(1.0))
                .height(Length::Flex(1.0)),
        );
        let close = ui.add(
            header,
            Button::new(Icon::Close).icon_size(16.0),
            Style::fixed(28.0, 28.0),
        );
        let field_row = |ui: &mut Ui, name: &str, value: &str| {
            let row = ui.add(
                bubble,
                crate::widgets::Panel::new(),
                Style::row()
                    .height(Length::Fixed(28.0))
                    .padding(Insets::new(0.0, 16.0, 0.0, 16.0))
                    .gap(12.0),
            );
            ui.add(
                row,
                label(name, 13.0, FontWeight::NORMAL, true),
                Style::default()
                    .width(Length::Fixed(80.0))
                    .height(Length::Flex(1.0)),
            );
            ui.add(
                row,
                label(value, 13.0, FontWeight::NORMAL, false),
                Style::default()
                    .width(Length::Flex(1.0))
                    .height(Length::Flex(1.0)),
            );
        };
        field_row(ui, "Site", &view.origin);
        let user = if view.username.is_empty() {
            "(no username)"
        } else {
            view.username.as_str()
        };
        field_row(ui, "Username", user);
        field_row(ui, "Password", "••••••••••");
        let buttons = ui.add(
            bubble,
            crate::widgets::Panel::new(),
            Style::row()
                .height(Length::Fixed(46.0))
                .padding(Insets::new(8.0, 16.0, 4.0, 16.0))
                .gap(8.0)
                .justify(Justify::End),
        );
        let never = ui.add(
            buttons,
            TextButton::new("Never", false),
            Style::default().height(Length::Fixed(30.0)),
        );
        let save = ui.add(
            buttons,
            TextButton::new(if view.update { "Update" } else { "Save" }, true),
            Style::default().height(Length::Fixed(30.0)),
        );
        set_height(ui, bubble, 36.0 + 3.0 * 28.0 + 46.0 + 16.0);
        set_visible(ui, bubble, true);
        self.overlays.password_save = Some(save);
        self.overlays.password_never = Some(never);
        self.overlays.password_close = Some(close);
        self.overlays.password = prompt;
        self.ui.invalidate();
    }

    /// Shows the sign-in dropdown under a field of tab `tab`'s page
    /// (`field`: x, y, width, height in document coordinates), or hides it
    /// for an empty list.
    pub fn show_autofill(
        &mut self,
        tab: u64,
        field: (f32, f32, f32, f32),
        items: Vec<AutofillItem>,
    ) {
        let bubble = self.overlays.autofill_bubble;
        self.ui.clear_children(bubble);
        self.overlays.autofill_rows.clear();
        if items.is_empty() {
            self.hide_autofill();
            return;
        }
        let (x, y, w, h) = field;
        let rows = items.len().min(6);
        for item in items.into_iter().take(rows) {
            let height = if item.subtitle.is_some() { 48.0 } else { 36.0 };
            let row = self.ui.add(
                bubble,
                ListRow {
                    title: item.title,
                    subtitle: item.subtitle,
                    trailing: String::new(),
                    icon: Some(Icon::Key),
                },
                Style::default()
                    .width(Length::Flex(1.0))
                    .height(Length::Fixed(height)),
            );
            self.overlays.autofill_rows.push(row);
        }
        let manage = self.ui.add(
            bubble,
            ListRow {
                title: "Manage passwords…".into(),
                subtitle: None,
                trailing: String::new(),
                icon: None,
            },
            Style::default()
                .width(Length::Flex(1.0))
                .height(Length::Fixed(36.0)),
        );
        self.overlays.autofill_rows.push(manage);
        let total: f32 = self
            .overlays
            .autofill_rows
            .iter()
            .map(|&r| match self.ui.style(r).map(|s| s.height) {
                Some(Length::Fixed(v)) => v,
                _ => 36.0,
            })
            .sum();
        set_height(&mut self.ui, bubble, total + 16.0);
        if let Some(s) = self.ui.style_mut(bubble) {
            s.width = Length::Fixed(w.max(280.0));
        }
        self.overlays.autofill = Some((tab, Rect::new(x, y, x + w, y + h)));
        self.open_popup(Popup::Autofill);
    }

    /// Hides the sign-in dropdown if it belongs to tab `tab` (its page
    /// navigated).
    pub fn hide_autofill_for(&mut self, tab: u64) {
        if self.overlays.autofill.is_some_and(|(t, _)| t == tab) {
            self.hide_autofill();
        }
    }

    /// Hides the sign-in dropdown.
    pub fn hide_autofill(&mut self) {
        if self.overlays.open == Some(Popup::Autofill) {
            self.close_popups();
        }
        self.overlays.autofill = None;
    }

    fn open_popup(&mut self, popup: Popup) {
        if let Some(old) = self.overlays.open
            && old != popup
        {
            let b = self.overlays.bubble_of(old);
            set_visible(&mut self.ui, b, false);
        }
        match popup {
            Popup::Downloads => self.build_downloads_bubble(),
            Popup::Menu => self.build_menu(),
            Popup::Autofill => {}
        }
        let bubble = self.overlays.bubble_of(popup);
        set_visible(&mut self.ui, bubble, true);
        self.overlays.open = Some(popup);
        self.ui.invalidate();
        // Opened from the keyboard: focus its first entry; closing it gives
        // the focus back to the opener.
        if self.ui.focus_visible()
            && let Some(opener) = self.ui.focused()
            && !self.ui.is_ancestor_or_self(bubble, opener)
        {
            self.overlays.opener = Some(opener);
            self.ui.layout();
            if let Some(&first) = self.ui.tab_stops(bubble).first() {
                self.ui.focus_with_keyboard(first);
            }
        }
    }

    /// Closes the open pop-up (downloads bubble, menu, dropdown).
    pub fn close_popups(&mut self) {
        if let Some(open) = self.overlays.open.take() {
            let b = self.overlays.bubble_of(open);
            let had_focus = self
                .ui
                .focused()
                .is_some_and(|f| self.ui.is_ancestor_or_self(b, f));
            set_visible(&mut self.ui, b, false);
            if let Some(opener) = self.overlays.opener.take()
                && had_focus
            {
                self.ui.focus_with_keyboard(opener);
            }
            if open == Popup::Autofill {
                self.overlays.autofill = None;
            }
            self.ui.request_redraw();
        }
    }

    fn build_downloads_bubble(&mut self) {
        let bubble = self.overlays.downloads_bubble;
        self.ui.clear_children(bubble);
        self.overlays.download_actions.clear();
        let ui = &mut self.ui;
        ui.add(
            bubble,
            label("Recent downloads", 15.0, FontWeight::MEDIUM, false),
            Style::default()
                .width(Length::Flex(1.0))
                .height(Length::Fixed(32.0))
                .margin(Insets::new(0.0, 16.0, 4.0, 16.0)),
        );
        let items: Vec<DownloadItemView> = self
            .overlays
            .downloads
            .iter()
            .take(BUBBLE_ITEMS)
            .cloned()
            .collect();
        for d in &items {
            let row = ui.add(
                bubble,
                crate::widgets::Panel::new(),
                Style::row()
                    .width(Length::Flex(1.0))
                    .height(Length::Fixed(ROW_HEIGHT))
                    .padding(Insets::new(0.0, 12.0, 0.0, 16.0))
                    .gap(8.0),
            );
            let text = ui.add(
                row,
                crate::widgets::Panel::new(),
                Style::column()
                    .height(Length::Fixed(40.0))
                    .align(Align::Start),
            );
            let name_color: fn(&Theme) -> Color = if d.state == DownloadItemState::Dangerous {
                |_| Color::rgb(217, 48, 37)
            } else {
                |t| t.palette.text
            };
            ui.add(
                text,
                Label::new(&d.name).size(14.0).color(name_color),
                Style::default()
                    .width(Length::Flex(1.0))
                    .height(Length::Fixed(20.0)),
            );
            ui.add(
                text,
                label(&d.status, 12.0, FontWeight::NORMAL, true),
                Style::default()
                    .width(Length::Flex(1.0))
                    .height(Length::Fixed(18.0)),
            );
            let actions: Vec<(&str, bool, DownloadCommand)> = match d.state {
                DownloadItemState::InProgress => vec![
                    ("Pause", false, DownloadCommand::Pause(d.id)),
                    ("Cancel", false, DownloadCommand::Cancel(d.id)),
                ],
                DownloadItemState::Paused => vec![
                    ("Resume", true, DownloadCommand::Resume(d.id)),
                    ("Cancel", false, DownloadCommand::Cancel(d.id)),
                ],
                DownloadItemState::Complete => vec![("Open", false, DownloadCommand::Open(d.id))],
                DownloadItemState::Failed => vec![("Retry", false, DownloadCommand::Retry(d.id))],
                DownloadItemState::Dangerous => vec![
                    ("Discard", true, DownloadCommand::Discard(d.id)),
                    ("Keep", false, DownloadCommand::Keep(d.id)),
                ],
            };
            for (text, primary, cmd) in actions {
                let b = ui.add(
                    row,
                    TextButton::new(text, primary),
                    Style::default().height(Length::Fixed(30.0)),
                );
                self.overlays.download_actions.push((b, cmd));
            }
        }
        let show_all = ui.add(
            bubble,
            ListRow {
                title: "Show all downloads".into(),
                subtitle: None,
                trailing: "Ctrl+J".into(),
                icon: None,
            },
            Style::default()
                .width(Length::Flex(1.0))
                .height(Length::Fixed(40.0))
                .margin(Insets::new(4.0, 0.0, 0.0, 0.0)),
        );
        self.overlays.show_all = Some(show_all);
        let height = 16.0 + 36.0 + items.len() as f32 * ROW_HEIGHT + 44.0;
        set_height(ui, bubble, height);
        ui.invalidate();
    }

    fn build_menu(&mut self) {
        let bubble = self.overlays.menu_bubble;
        self.ui.clear_children(bubble);
        self.overlays.menu_rows.clear();
        for &(cmd, title, shortcut) in MENU {
            let row = self.ui.add(
                bubble,
                ListRow {
                    title: title.into(),
                    subtitle: None,
                    trailing: shortcut.into(),
                    icon: None,
                },
                Style::default()
                    .width(Length::Flex(1.0))
                    .height(Length::Fixed(34.0)),
            );
            self.overlays.menu_rows.push((row, cmd));
        }
        set_height(&mut self.ui, bubble, MENU.len() as f32 * 34.0 + 16.0);
    }

    /// Places the pop-ups next to their anchors (called before painting).
    pub(super) fn position_overlays(&mut self) {
        let content = self.ui.rect(self.content);
        let width_of = |ui: &Ui, id: WidgetId| match ui.style(id).map(|s| s.width) {
            Some(Length::Fixed(w)) => w,
            _ => 0.0,
        };
        let place = |ui: &mut Ui, id: WidgetId, x: f32, y: f32| {
            let max_x = (content.width() - width_of(ui, id) - 4.0).max(0.0);
            let offset = Vec2::new(x.clamp(4.0, max_x.max(4.0)), y.max(4.0));
            if let Some(s) = ui.style_mut(id)
                && s.offset != offset
            {
                s.offset = offset;
                ui.invalidate();
            }
        };
        if let Some(open) = self.overlays.open {
            let id = self.overlays.bubble_of(open);
            let w = width_of(&self.ui, id);
            match open {
                Popup::Downloads => {
                    let b = self.ui.rect(self.overlays.downloads_button);
                    let x = b.x1 - w - content.x0;
                    place(&mut self.ui, id, x, 4.0);
                }
                Popup::Menu => {
                    let b = self.ui.rect(self.menu);
                    let x = b.x1 - w - content.x0;
                    place(&mut self.ui, id, x, 4.0);
                }
                Popup::Autofill => {
                    if let Some((_, field)) = self.overlays.autofill {
                        let scroll =
                            self.page_scroll(self.tabs.get(self.active).map_or(0, |t| t.id));
                        place(
                            &mut self.ui,
                            id,
                            field.x0 - scroll.x,
                            field.y1 - scroll.y + 2.0,
                        );
                    }
                }
            }
        }
        if self.overlays.password.is_some() {
            let omnibox = self.ui.rect(self.omnibox);
            let id = self.overlays.password_bubble;
            place(&mut self.ui, id, omnibox.x0 - content.x0, 4.0);
        }
        self.position_prompt(content.x0, content.width());
    }

    /// Handles a click on an overlay widget; `true` if it was one.
    pub(super) fn overlay_click(&mut self, source: WidgetId) -> bool {
        if self.prompt_click(source) {
            return true;
        }
        if source == self.overlays.downloads_button {
            self.toggle_downloads_bubble();
            return true;
        }
        if source == self.menu {
            self.toggle_menu();
            return true;
        }
        if let Some((_, cmd)) = self
            .overlays
            .download_actions
            .iter()
            .find(|(w, _)| *w == source)
        {
            self.commands.push(ShellCommand::Download(cmd.clone()));
            return true;
        }
        if Some(source) == self.overlays.show_all {
            self.close_popups();
            self.commands
                .push(ShellCommand::Download(DownloadCommand::ShowAll));
            return true;
        }
        let prompt = if Some(source) == self.overlays.password_save {
            Some(PasswordPromptCommand::Save)
        } else if Some(source) == self.overlays.password_never {
            Some(PasswordPromptCommand::Never)
        } else if Some(source) == self.overlays.password_close {
            Some(PasswordPromptCommand::Dismiss)
        } else {
            None
        };
        if let Some(p) = prompt {
            self.show_password_prompt(None);
            self.commands.push(ShellCommand::PasswordPrompt(p));
            return true;
        }
        if let Some(index) = self
            .overlays
            .autofill_rows
            .iter()
            .position(|&r| r == source)
        {
            let tab = self.overlays.autofill.map(|(t, _)| t);
            let last = index + 1 == self.overlays.autofill_rows.len();
            self.close_popups();
            if last {
                self.commands
                    .push(ShellCommand::Menu(MenuCommand::Passwords));
            } else if let Some(tab) = tab {
                self.commands
                    .push(ShellCommand::AutofillPick { tab, index });
            }
            return true;
        }
        if let Some(&(_, cmd)) = self.overlays.menu_rows.iter().find(|(w, _)| *w == source) {
            self.close_popups();
            self.commands.push(ShellCommand::Menu(cmd));
            return true;
        }
        false
    }

    /// A press anywhere: closes the open pop-up unless it is inside it (or
    /// on its button, which toggles it).
    pub(super) fn overlay_pointer_down(&mut self, event: &InputEvent) {
        let InputEvent::PointerDown { pos, .. } = event else {
            return;
        };
        let Some(open) = self.overlays.open else {
            return;
        };
        let bubble = self.overlays.bubble_of(open);
        let hit = self.ui.hit_test(*pos);
        let inside = hit.is_some_and(|h| {
            self.ui.is_ancestor_or_self(bubble, h)
                || h == self.overlays.downloads_button
                || h == self.menu
        });
        if !inside {
            self.close_popups();
        }
    }

    /// Whether `pos` is over a visible pop-up (the page gets no pointer
    /// events there).
    pub(super) fn pointer_over_overlay(&mut self, pos: Point) -> bool {
        let Some(hit) = self.ui.hit_test(pos) else {
            return false;
        };
        let mut bubbles = vec![
            self.overlays.password_bubble,
            self.overlays.prompt.bubble(),
            self.field_menu.menu.surface(),
            self.autocomplete.bubble(),
            self.bookmarks.editor_bubble(),
            self.bookmarks.menu_surface(),
        ];
        if let Some(open) = self.overlays.open {
            bubbles.push(self.overlays.bubble_of(open));
        }
        bubbles.into_iter().any(|b| {
            self.ui.style(b).is_some_and(|s| s.visible) && self.ui.is_ancestor_or_self(b, hit)
        })
    }

    /// Escape closes the open pop-up (or the password prompt).
    pub(super) fn overlay_key(&mut self, key: &KeyEvent) -> bool {
        if key.key != Key::Named(NamedKey::Escape) {
            return false;
        }
        if self.overlays.open.is_none() && self.overlays.prompt.is_open() {
            return self.prompt_key(key);
        }
        if self.overlays.open.is_some() {
            self.close_popups();
            return true;
        }
        if self.overlays.password.is_some() {
            self.show_password_prompt(None);
            self.commands
                .push(ShellCommand::PasswordPrompt(PasswordPromptCommand::Dismiss));
            return true;
        }
        false
    }

    /// The pop-up bubbles (downloads, password, sign-in dropdown, menu,
    /// page prompt): Tab stays inside the one that has focus.
    pub(super) fn overlay_bubbles(&self) -> Vec<WidgetId> {
        vec![
            self.overlays.downloads_bubble,
            self.overlays.password_bubble,
            self.overlays.autofill_bubble,
            self.overlays.menu_bubble,
            self.overlays.prompt.bubble(),
            self.bookmarks.editor_bubble(),
        ]
    }

    /// Roles and names of the overlays (see `access.rs`).
    pub(super) fn annotate_overlays(&mut self) {
        let named = |role: accesskit::Role, label: &str| Some(Semantics::new(role).label(label));
        let o = &self.overlays;
        let (downloads, password, autofill, menu) = (
            o.downloads_bubble,
            o.password_bubble,
            o.autofill_bubble,
            o.menu_bubble,
        );
        let password_label = match &o.password {
            Some(p) if p.update => "Update password?",
            _ => "Save password?",
        };
        let close = o.password_close;
        let rows = o.autofill_rows.clone();
        let popup_button = o.prompt.popup_button();
        let prompt_bubble = o.prompt.bubble();
        let prompt_title = o.prompt.title().map(str::to_owned);
        let prompt_close = o.prompt.close_button();
        self.ui
            .set_semantics(downloads, named(accesskit::Role::Dialog, "Downloads"));
        self.ui
            .set_semantics(password, named(accesskit::Role::Dialog, password_label));
        self.ui.set_semantics(
            autofill,
            named(accesskit::Role::ListBox, "Sign-in suggestions"),
        );
        self.ui
            .set_semantics(menu, named(accesskit::Role::Menu, "App menu"));
        for r in rows {
            if let Some(s) = self.ui.widget::<ListRow>(r).map(|w| w.title.clone()) {
                self.ui
                    .set_semantics(r, named(accesskit::Role::ListBoxOption, &s));
            }
        }
        if let Some(c) = close {
            self.ui
                .set_semantics(c, named(accesskit::Role::Button, "Close"));
        }
        if let Some(c) = prompt_close {
            self.ui
                .set_semantics(c, named(accesskit::Role::Button, "Close"));
        }
        self.ui.set_semantics(
            popup_button,
            named(accesskit::Role::Button, "Pop-ups blocked"),
        );
        self.ui.set_semantics(prompt_bubble, {
            let mut s = Semantics::new(accesskit::Role::Dialog);
            s.label = prompt_title;
            Some(s)
        });
    }
}
