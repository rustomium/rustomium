//! The screen-sharing bar (Screen Capture, `getDisplayMedia()`): a row
//! under the toolbar while a tab of the window shares a screen, a window
//! or a tab, saying what is shared with which site, with a "Stop sharing"
//! button ([`ShellCommand::StopSharing`]). Pages cannot hide it: it is
//! browser UI and stays for as long as the capture runs.

use rustomium_gfx::Insets;

use super::overlays::{TextButton, set_visible};
use super::{BrowserShell, ShellCommand};
use crate::icons::Icon;
use crate::tree::Ui;
use crate::widget::{Align, Justify, Length, Style, WidgetId};
use crate::widgets::{IconView, Label, Panel};

/// What the sharing bar says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharingView {
    /// The tab that captures (Stop ends its display captures).
    pub tab: u64,
    /// The text ("example.com is sharing your screen").
    pub text: String,
}

/// Widgets and state of the sharing bar.
pub(super) struct ShareBar {
    row: WidgetId,
    divider: WidgetId,
    label: WidgetId,
    stop: WidgetId,
    shown: Option<SharingView>,
}

impl ShareBar {
    /// Builds the (hidden) row as a child of `root`.
    pub(super) fn new(ui: &mut Ui, root: WidgetId) -> ShareBar {
        let m = ui.theme().metrics;
        let row = ui.add(
            root,
            Panel::filled(|t| t.palette.toolbar),
            Style::row()
                .height(Length::Fixed(m.button_size + 8.0))
                .padding(Insets::new(0.0, 12.0, 0.0, 16.0))
                .gap(10.0)
                .align(Align::Center)
                .justify(Justify::Start),
        );
        ui.add(row, IconView::new(Icon::Maximize), Style::fixed(18.0, 18.0));
        let label = ui.add(
            row,
            Label::new("").size(m.tab_font_size),
            Style::default()
                .width(Length::Flex(1.0))
                .height(Length::Flex(1.0)),
        );
        let stop = ui.add(
            row,
            TextButton::new("Stop sharing", true),
            Style::default().height(Length::Fixed(30.0)),
        );
        let divider = ui.add(
            root,
            Panel::filled(|t| t.palette.divider),
            Style::default()
                .width(Length::Flex(1.0))
                .height(Length::Fixed(1.0)),
        );
        for id in [row, divider] {
            set_visible(ui, id, false);
        }
        ShareBar {
            row,
            divider,
            label,
            stop,
            shown: None,
        }
    }
}

impl BrowserShell {
    /// Shows the sharing bar (or with `None` hides it); returns whether it
    /// changed.
    pub fn set_sharing(&mut self, view: Option<SharingView>) -> bool {
        if self.share.shown == view {
            return false;
        }
        let visible = view.is_some();
        for id in [self.share.row, self.share.divider] {
            set_visible(&mut self.ui, id, visible);
        }
        if let Some(v) = &view
            && let Some(l) = self.ui.widget_mut::<Label>(self.share.label)
        {
            l.set_text(v.text.clone());
        }
        self.share.shown = view;
        self.ui.invalidate();
        self.ui.request_redraw();
        true
    }

    /// What the sharing bar shows, if it is shown.
    pub fn sharing(&self) -> Option<&SharingView> {
        self.share.shown.as_ref()
    }

    /// The "Stop sharing" button (tests, automation).
    pub fn stop_sharing_button(&self) -> WidgetId {
        self.share.stop
    }

    /// Handles a click on the bar's button.
    pub(super) fn share_click(&mut self, source: WidgetId) -> bool {
        if source != self.share.stop {
            return false;
        }
        if let Some(v) = &self.share.shown {
            self.commands.push(ShellCommand::StopSharing { tab: v.tab });
        }
        true
    }
}
