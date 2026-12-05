//! The PDF viewer's toolbar (FEA-010, docs/design-pdf.md): a row under
//! the main toolbar while the active tab shows a PDF, with the document
//! title, the page field `n / N`, zoom out / level / in, fit width and
//! download. The renderer reports the state ([`PdfState`]); the buttons
//! become [`ShellCommand::Pdf`] commands.

use std::collections::HashMap;

use super::{BrowserShell, ShellCommand};
use crate::event::{Key, KeyEvent, NamedKey};
use crate::icons::Icon;
use crate::theme::Theme;
use crate::tree::Ui;
use rustomium_gfx::Insets;

use crate::widget::{Align, Justify, Length, Style, WidgetId};
use crate::widgets::{Button, Label, Panel, TextField};

/// What the PDF viewer of a tab shows.
#[derive(Debug, Clone, PartialEq)]
pub struct PdfState {
    /// The document's title (or file name).
    pub title: String,
    /// The current page (1-based).
    pub page: u32,
    /// Number of pages.
    pub pages: u32,
    /// The zoom (1 = 100 %).
    pub zoom: f32,
}

/// What a PDF toolbar control asks of the tab's viewer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PdfAction {
    /// Scroll to page `n` (1-based).
    GoToPage(u32),
    /// Zoom in one step.
    ZoomIn,
    /// Zoom out one step.
    ZoomOut,
    /// Zoom so the pages fill the width of the view.
    FitWidth,
    /// Download the PDF file.
    Download,
}

/// Widgets and state of the PDF toolbar.
pub(super) struct PdfBar {
    pub(super) row: WidgetId,
    /// The line under the row.
    divider: WidgetId,
    pub(super) title: WidgetId,
    pub(super) page: WidgetId,
    pub(super) count: WidgetId,
    pub(super) zoom_out: WidgetId,
    pub(super) zoom: WidgetId,
    pub(super) zoom_in: WidgetId,
    pub(super) fit: WidgetId,
    pub(super) download: WidgetId,
    /// The viewer state of each tab showing a PDF.
    states: HashMap<u64, PdfState>,
    /// The tab whose state the row shows.
    shown: Option<u64>,
}

impl PdfBar {
    /// Builds the (hidden) row as a child of `root`.
    pub(super) fn new(ui: &mut Ui, root: WidgetId) -> PdfBar {
        let m = ui.theme().metrics;
        let row = ui.add(
            root,
            Panel::filled(|t| t.palette.toolbar),
            Style::row()
                .height(Length::Fixed(m.button_size + 8.0))
                .padding(Insets::new(0.0, 12.0, 0.0, 16.0))
                .gap(2.0)
                .align(Align::Center)
                .justify(Justify::Start),
        );
        let secondary = |t: &Theme| t.palette.text_secondary;
        let title = ui.add(
            row,
            Label::new("").size(m.tab_font_size),
            Style::default()
                .width(Length::Flex(1.0))
                .height(Length::Flex(1.0)),
        );
        let page = ui.add(
            row,
            TextField::new(),
            Style::default()
                .width(Length::Fixed(56.0))
                .height(Length::Fixed(m.field_height - 6.0)),
        );
        let count = ui.add(
            row,
            Label::new("").size(m.tab_font_size).color(secondary),
            Style::default()
                .width(Length::Fixed(64.0))
                .height(Length::Flex(1.0))
                .margin(Insets::new(0.0, 8.0, 0.0, 6.0)),
        );
        let small = Style::fixed(m.button_size, m.button_size);
        let zoom_out = ui.add(row, Button::new(Icon::Minus), small);
        let zoom = ui.add(
            row,
            Label::new("100%").size(m.tab_font_size),
            Style::default()
                .width(Length::Fixed(48.0))
                .height(Length::Flex(1.0)),
        );
        let zoom_in = ui.add(row, Button::new(Icon::Plus), small);
        let fit = ui.add(row, Button::new(Icon::FitWidth), small);
        let download = ui.add(row, Button::new(Icon::Download), small);
        let divider = ui.add(
            root,
            Panel::filled(|t| t.palette.divider),
            Style::default()
                .width(Length::Flex(1.0))
                .height(Length::Fixed(1.0)),
        );
        for id in [row, divider] {
            if let Some(st) = ui.style_mut(id) {
                st.visible = false;
            }
        }
        PdfBar {
            row,
            divider,
            title,
            page,
            count,
            zoom_out,
            zoom,
            zoom_in,
            fit,
            download,
            states: HashMap::new(),
            shown: None,
        }
    }

    /// Whether `id` is one of the toolbar's controls.
    fn action_for(&self, id: WidgetId) -> Option<PdfAction> {
        if id == self.zoom_out {
            Some(PdfAction::ZoomOut)
        } else if id == self.zoom_in {
            Some(PdfAction::ZoomIn)
        } else if id == self.fit {
            Some(PdfAction::FitWidth)
        } else if id == self.download {
            Some(PdfAction::Download)
        } else {
            None
        }
    }
}

/// The page number typed into the page field, if valid for `pages`.
pub(super) fn parse_page(text: &str, pages: u32) -> Option<u32> {
    let n: u32 = text.trim().parse().ok()?;
    (1..=pages).contains(&n).then_some(n)
}

/// The zoom as shown: "125%".
pub(super) fn zoom_label(zoom: f32) -> String {
    format!("{}%", (zoom * 100.0).round() as i64)
}

impl BrowserShell {
    /// Sets (or with `None` clears) the PDF viewer state of tab `id`.
    pub fn set_pdf_state(&mut self, id: u64, state: Option<PdfState>) {
        match state {
            Some(s) => {
                self.pdf.states.insert(id, s);
            }
            None => {
                self.pdf.states.remove(&id);
            }
        }
        self.sync_pdf_bar();
    }

    /// The PDF viewer state of tab `id`, if it shows a PDF.
    pub fn pdf_state(&self, id: u64) -> Option<&PdfState> {
        self.pdf.states.get(&id)
    }

    /// Whether the PDF toolbar is shown.
    pub fn pdf_bar_open(&self) -> bool {
        self.pdf.shown.is_some()
    }

    /// The PDF toolbar's controls: (row, page field, zoom out, zoom in, fit
    /// width, download).
    pub fn pdf_widgets(&self) -> [WidgetId; 6] {
        let p = &self.pdf;
        [p.row, p.page, p.zoom_out, p.zoom_in, p.fit, p.download]
    }

    /// Shows the row with the state of the active tab, or hides it.
    pub(super) fn sync_pdf_bar(&mut self) {
        let active = self.tabs.get(self.active).map(|t| t.id);
        let state = active.and_then(|id| self.pdf.states.get(&id).cloned());
        let shown = state.as_ref().and(active);
        let visible = state.is_some() && !self.panel;
        for id in [self.pdf.row, self.pdf.divider] {
            if let Some(st) = self.ui.style_mut(id)
                && st.visible != visible
            {
                st.visible = visible;
                self.ui.invalidate();
            }
        }
        self.pdf.shown = shown;
        let Some(s) = state else { return };
        let editing = self.ui.focused() == Some(self.pdf.page);
        let texts = [
            (self.pdf.title, s.title.clone()),
            (self.pdf.count, format!("/ {}", s.pages)),
            (self.pdf.zoom, zoom_label(s.zoom)),
        ];
        for (id, text) in texts {
            if let Some(l) = self.ui.widget_mut::<Label>(id)
                && l.text() != text
            {
                l.set_text(text);
                self.ui.invalidate();
            }
        }
        if !editing && let Some(f) = self.ui.widget_mut::<TextField>(self.pdf.page) {
            let text = s.page.to_string();
            if f.text() != text {
                f.set_text(text);
                self.ui.invalidate();
            }
        }
    }

    /// Handles a click on a PDF toolbar control.
    pub(super) fn pdf_click(&mut self, source: WidgetId) -> bool {
        let Some(action) = self.pdf.action_for(source) else {
            return false;
        };
        if let Some(tab) = self.pdf.shown {
            self.commands.push(ShellCommand::Pdf { tab, action });
        }
        true
    }

    /// Handles Enter in the page field: jumps to the typed page (an
    /// invalid number shows the current page again).
    pub(super) fn pdf_submit(&mut self, source: WidgetId, text: &str) -> bool {
        if source != self.pdf.page {
            return false;
        }
        let Some(tab) = self.pdf.shown else {
            return true;
        };
        let pages = self.pdf.states.get(&tab).map_or(0, |s| s.pages);
        if let Some(n) = parse_page(text, pages) {
            if let Some(s) = self.pdf.states.get_mut(&tab) {
                s.page = n;
            }
            self.commands.push(ShellCommand::Pdf {
                tab,
                action: PdfAction::GoToPage(n),
            });
        }
        self.ui.blur();
        self.sync_pdf_bar();
        true
    }

    /// Escape in the page field gives the focus back to the page.
    pub(super) fn pdf_key(&mut self, key: &KeyEvent) -> bool {
        if self.ui.focused() != Some(self.pdf.page) {
            return false;
        }
        if key.key == Key::Named(NamedKey::Escape) {
            self.ui.blur();
            self.sync_pdf_bar();
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_page_numbers() {
        assert_eq!(parse_page(" 3 ", 10), Some(3));
        assert_eq!(parse_page("0", 10), None);
        assert_eq!(parse_page("11", 10), None);
        assert_eq!(parse_page("x", 10), None);
        assert_eq!(parse_page("-1", 10), None);
    }

    #[test]
    fn formats_zoom() {
        assert_eq!(zoom_label(1.0), "100%");
        assert_eq!(zoom_label(1.254), "125%");
        assert_eq!(zoom_label(0.25), "25%");
    }
}
