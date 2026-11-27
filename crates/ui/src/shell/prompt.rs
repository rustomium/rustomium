//! Prompt bubbles for page requests, anchored under the omnibox like the
//! password bubble: permission prompts (Block / Allow), HTTP sign-in
//! (username and password fields), "Pop-ups blocked" and notifications.
//! The browser builds a [`PagePromptView`]; the user's answer comes back as
//! [`ShellCommand::PagePrompt`]. A toolbar button shows that the active
//! page had pop-ups blocked.
//!
//! Also the fullscreen mode of the window ([`BrowserShell::set_fullscreen`]):
//! the tab strip, toolbar and find bar are hidden and the page fills the
//! window.

use rustomium_gfx::{Insets, Vec2};
use rustomium_text::FontWeight;

use super::overlays::{TextButton, hidden_bubble, set_height, set_visible};
use super::{BrowserShell, ShellCommand};
use crate::event::{Key, KeyEvent, NamedKey};
use crate::icons::Icon;
use crate::theme::Theme;
use crate::tree::Ui;
use crate::widget::{Justify, Length, Style, WidgetId};
use crate::widgets::{Button, IconView, Label, TextField};

/// A text field of a prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptField {
    /// The label shown before it.
    pub label: String,
    /// The initial text.
    pub value: String,
    /// A password field (bullets).
    pub secret: bool,
}

/// A button of a prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptButton {
    /// The text.
    pub label: String,
    /// The main action (filled; Enter in a field picks it).
    pub primary: bool,
}

impl PromptButton {
    /// A button.
    pub fn new(label: &str, primary: bool) -> Self {
        PromptButton {
            label: label.to_owned(),
            primary,
        }
    }
}

/// A prompt for a page request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PagePromptView {
    /// The tab it belongs to.
    pub tab: u64,
    /// The browser's identifier for it (echoed in the answer).
    pub tag: u64,
    /// The icon in the header.
    pub icon: Icon,
    /// The title.
    pub title: String,
    /// Lines of text under the title (the site first).
    pub lines: Vec<String>,
    /// Text fields.
    pub fields: Vec<PromptField>,
    /// Buttons, left to right.
    pub buttons: Vec<PromptButton>,
}

/// The user's answer to a [`PagePromptView`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptAnswer {
    /// The prompt's tab.
    pub tab: u64,
    /// The prompt's tag.
    pub tag: u64,
    /// The button pressed (`None`: closed with × or Escape).
    pub button: Option<usize>,
    /// The fields' text.
    pub fields: Vec<String>,
}

const PROMPT_WIDTH: f32 = 340.0;

/// Widgets and state of the prompt bubble.
#[derive(Debug)]
pub(super) struct PromptState {
    bubble: WidgetId,
    view: Option<PagePromptView>,
    close: Option<WidgetId>,
    buttons: Vec<WidgetId>,
    fields: Vec<WidgetId>,
    /// The "pop-ups blocked" toolbar button.
    popup_button: WidgetId,
    /// Visibility of the root's rows before fullscreen hid them.
    fullscreen: Option<Vec<(WidgetId, bool)>>,
}

impl PromptState {
    pub(super) fn new(ui: &mut Ui, toolbar: WidgetId, anchor: WidgetId, button_size: f32) -> Self {
        let bubble = hidden_bubble(ui, anchor, PROMPT_WIDTH);
        let index = ui.children(toolbar).len().saturating_sub(2);
        let popup_button = ui.insert(
            toolbar,
            index,
            Button::new(Icon::PopupBlocked),
            Style::fixed(button_size, button_size),
        );
        if let Some(s) = ui.style_mut(popup_button) {
            s.visible = false;
        }
        PromptState {
            bubble,
            view: None,
            close: None,
            buttons: Vec::new(),
            fields: Vec::new(),
            popup_button,
            fullscreen: None,
        }
    }

    pub(super) fn bubble(&self) -> WidgetId {
        self.bubble
    }

    pub(super) fn is_open(&self) -> bool {
        self.view.is_some()
    }

    pub(super) fn popup_button(&self) -> WidgetId {
        self.popup_button
    }

    pub(super) fn title(&self) -> Option<&str> {
        self.view.as_ref().map(|v| v.title.as_str())
    }

    pub(super) fn close_button(&self) -> Option<WidgetId> {
        self.close
    }
}

fn text(s: &str, size: f32, weight: FontWeight, secondary: bool) -> Label {
    let l = Label::new(s).size(size).weight(weight);
    if secondary {
        l.color(|t: &Theme| t.palette.text_secondary)
    } else {
        l
    }
}

impl BrowserShell {
    /// Shows (or with `None` hides) the prompt bubble for a page request.
    pub fn show_page_prompt(&mut self, prompt: Option<PagePromptView>) {
        if prompt == self.overlays.prompt.view {
            return;
        }
        let st = &mut self.overlays.prompt;
        let bubble = st.bubble;
        self.ui.clear_children(bubble);
        st.close = None;
        st.buttons.clear();
        st.fields.clear();
        let Some(view) = prompt.clone() else {
            st.view = None;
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
        ui.add(header, IconView::new(view.icon), Style::fixed(18.0, 18.0));
        ui.add(
            header,
            text(&view.title, 15.0, FontWeight::MEDIUM, false),
            Style::default()
                .width(Length::Flex(1.0))
                .height(Length::Flex(1.0)),
        );
        let close = ui.add(
            header,
            Button::new(Icon::Close).icon_size(16.0),
            Style::fixed(28.0, 28.0),
        );
        let mut height = 36.0;
        for line in &view.lines {
            ui.add(
                bubble,
                text(line, 13.0, FontWeight::NORMAL, true),
                Style::default()
                    .width(Length::Flex(1.0))
                    .height(Length::Fixed(22.0))
                    .margin(Insets::new(0.0, 16.0, 0.0, 16.0)),
            );
            height += 22.0;
        }
        let mut fields = Vec::new();
        for f in &view.fields {
            let row = ui.add(
                bubble,
                crate::widgets::Panel::new(),
                Style::row()
                    .height(Length::Fixed(40.0))
                    .padding(Insets::new(4.0, 16.0, 4.0, 16.0))
                    .gap(8.0),
            );
            ui.add(
                row,
                text(&f.label, 13.0, FontWeight::NORMAL, true),
                Style::default()
                    .width(Length::Fixed(76.0))
                    .height(Length::Flex(1.0)),
            );
            let mut field = TextField::new();
            if f.secret {
                field = field.secret();
            }
            field.size = 13.0;
            field.set_text(f.value.clone());
            let id = ui.add(
                row,
                field,
                Style::default()
                    .width(Length::Flex(1.0))
                    .height(Length::Fixed(32.0)),
            );
            fields.push(id);
            height += 40.0;
        }
        let row = ui.add(
            bubble,
            crate::widgets::Panel::new(),
            Style::row()
                .height(Length::Fixed(46.0))
                .padding(Insets::new(8.0, 16.0, 4.0, 16.0))
                .gap(8.0)
                .justify(Justify::End),
        );
        let mut buttons = Vec::new();
        for b in &view.buttons {
            buttons.push(ui.add(
                row,
                TextButton::new(&b.label, b.primary),
                Style::default().height(Length::Fixed(30.0)),
            ));
        }
        height += 46.0 + 16.0;
        set_height(ui, bubble, height);
        set_visible(ui, bubble, true);
        if let Some(&first) = fields.first() {
            ui.focus(first);
        }
        let st = &mut self.overlays.prompt;
        st.close = Some(close);
        st.buttons = buttons;
        st.fields = fields;
        st.view = prompt;
        self.ui.invalidate();
    }

    /// The prompt shown, if any.
    pub fn page_prompt(&self) -> Option<&PagePromptView> {
        self.overlays.prompt.view.as_ref()
    }

    /// The prompt's buttons and text fields (tests, automation).
    pub fn page_prompt_widgets(&self) -> (Vec<WidgetId>, Vec<WidgetId>) {
        (
            self.overlays.prompt.buttons.clone(),
            self.overlays.prompt.fields.clone(),
        )
    }

    /// Answers the prompt shown as if the user pressed button `button`
    /// (`None`: closed it). Returns whether a prompt was shown.
    pub fn answer_page_prompt(&mut self, button: Option<usize>) -> bool {
        let Some(view) = self.overlays.prompt.view.clone() else {
            return false;
        };
        let fields = self
            .overlays
            .prompt
            .fields
            .iter()
            .map(|&f| {
                self.ui
                    .widget::<TextField>(f)
                    .map(|t| t.text().to_owned())
                    .unwrap_or_default()
            })
            .collect();
        self.show_page_prompt(None);
        self.commands.push(ShellCommand::PagePrompt(PromptAnswer {
            tab: view.tab,
            tag: view.tag,
            button,
            fields,
        }));
        true
    }

    /// Sets the text of field `index` of the prompt (automation).
    pub fn set_page_prompt_field(&mut self, index: usize, value: &str) {
        if let Some(&f) = self.overlays.prompt.fields.get(index)
            && let Some(t) = self.ui.widget_mut::<TextField>(f)
        {
            t.set_text(value);
        }
    }

    /// Shows or hides the "pop-ups blocked" button in the toolbar.
    pub fn set_popups_blocked(&mut self, blocked: bool) {
        let id = self.overlays.prompt.popup_button;
        set_visible(&mut self.ui, id, blocked);
    }

    /// Whether the "pop-ups blocked" button shows.
    pub fn popups_blocked_shown(&self) -> bool {
        self.ui
            .style(self.overlays.prompt.popup_button)
            .is_some_and(|s| s.visible)
    }

    /// The "pop-ups blocked" button (tests).
    pub fn popups_blocked_button(&self) -> WidgetId {
        self.overlays.prompt.popup_button
    }

    /// Fullscreen: hides the tab strip, toolbar and find bar so the page
    /// fills the window (the window itself goes fullscreen in the app).
    pub fn set_fullscreen(&mut self, on: bool) {
        let root = self.ui.root();
        match (on, self.overlays.prompt.fullscreen.is_some()) {
            (true, false) => {
                let rows: Vec<WidgetId> = self
                    .ui
                    .children(root)
                    .iter()
                    .copied()
                    .filter(|&c| c != self.content)
                    .collect();
                let mut saved = Vec::new();
                for r in rows {
                    let visible = self.ui.style(r).is_some_and(|s| s.visible);
                    saved.push((r, visible));
                    set_visible(&mut self.ui, r, false);
                }
                self.overlays.prompt.fullscreen = Some(saved);
                self.close_popups();
            }
            (false, true) => {
                for (r, visible) in self.overlays.prompt.fullscreen.take().unwrap_or_default() {
                    set_visible(&mut self.ui, r, visible);
                }
            }
            _ => return,
        }
        self.ui.invalidate();
        self.ui.request_redraw();
    }

    /// The document position of the active page under window position
    /// `pos` (logical px), if it is over the page.
    pub fn page_point(&mut self, pos: rustomium_gfx::Point) -> Option<rustomium_gfx::Point> {
        let rect = self.content_rect();
        (pos.x >= rect.x0 && pos.x < rect.x1 && pos.y >= rect.y0 && pos.y < rect.y1)
            .then(|| self.document_point(pos))
    }

    /// Whether the window is in fullscreen mode.
    pub fn is_fullscreen(&self) -> bool {
        self.overlays.prompt.fullscreen.is_some()
    }

    /// Places the prompt under the omnibox (or the top of the page in
    /// fullscreen).
    pub(super) fn position_prompt(&mut self, content_x0: f32, content_width: f32) {
        if self.overlays.prompt.view.is_none() {
            return;
        }
        let omnibox = self.ui.rect(self.omnibox);
        let id = self.overlays.prompt.bubble;
        let x = if self.is_fullscreen() {
            (content_width - PROMPT_WIDTH) / 2.0
        } else {
            omnibox.x0 - content_x0
        };
        // Under the password bubble when both show.
        let y = if self.password_prompt_open() {
            4.0 + {
                let b = self.password_bubble();
                self.ui.rect(b).height()
            } + 8.0
        } else {
            4.0
        };
        let max_x = (content_width - PROMPT_WIDTH - 4.0).max(4.0);
        let offset = Vec2::new(x.clamp(4.0, max_x), y);
        if let Some(s) = self.ui.style_mut(id)
            && s.offset != offset
        {
            s.offset = offset;
            self.ui.invalidate();
        }
    }

    /// A click on a prompt widget (or the pop-ups button); `true` if it
    /// was one.
    pub(super) fn prompt_click(&mut self, source: WidgetId) -> bool {
        if source == self.overlays.prompt.popup_button {
            self.commands.push(ShellCommand::PopupsBlockedClicked);
            return true;
        }
        if Some(source) == self.overlays.prompt.close {
            self.answer_page_prompt(None);
            return true;
        }
        if let Some(i) = self
            .overlays
            .prompt
            .buttons
            .iter()
            .position(|&b| b == source)
        {
            self.answer_page_prompt(Some(i));
            return true;
        }
        false
    }

    /// Enter in a prompt field picks the primary button.
    pub(super) fn prompt_submit(&mut self, source: WidgetId) -> bool {
        if !self.overlays.prompt.fields.contains(&source) {
            return false;
        }
        let primary = self
            .overlays
            .prompt
            .view
            .as_ref()
            .and_then(|v| v.buttons.iter().position(|b| b.primary));
        self.answer_page_prompt(primary);
        true
    }

    /// Escape closes the prompt.
    pub(super) fn prompt_key(&mut self, key: &KeyEvent) -> bool {
        key.key == Key::Named(NamedKey::Escape)
            && self.overlays.prompt.view.is_some()
            && self.answer_page_prompt(None)
    }
}
