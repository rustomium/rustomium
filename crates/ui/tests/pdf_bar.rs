//! The PDF viewer's toolbar (docs/design-pdf.md): shown for tabs whose
//! renderer reports a PDF, its controls produce `ShellCommand::Pdf`.

use rustomium_gfx::Size;
use rustomium_text::FontContext;
use rustomium_ui::{
    BrowserShell, InputEvent, KeyEvent, Modifiers, NamedKey, PdfAction, PdfState, PointerButton,
    ShellCommand, ShellOptions, Theme, WidgetId,
};

fn shell() -> BrowserShell {
    let mut s = BrowserShell::new(ShellOptions {
        theme: Theme::light(),
        custom_frame: true,
        fonts: FontContext::bundled_only(),
    });
    s.set_size(Size::new(1000.0, 700.0));
    s.paint();
    s
}

fn click(s: &mut BrowserShell, id: WidgetId) {
    s.paint();
    let c = s.ui().rect(id).center();
    s.handle_input(&InputEvent::PointerMove(c));
    s.handle_input(&InputEvent::PointerDown {
        pos: c,
        button: PointerButton::Primary,
    });
    s.handle_input(&InputEvent::PointerUp {
        pos: c,
        button: PointerButton::Primary,
    });
}

fn state(page: u32) -> PdfState {
    PdfState {
        title: "report.pdf".into(),
        page,
        pages: 12,
        zoom: 1.0,
    }
}

fn pdf_commands(s: &mut BrowserShell) -> Vec<(u64, PdfAction)> {
    s.take_commands()
        .into_iter()
        .filter_map(|c| match c {
            ShellCommand::Pdf { tab, action } => Some((tab, action)),
            _ => None,
        })
        .collect()
}

#[test]
fn shows_for_pdf_tabs_only() {
    let mut s = shell();
    let (first, second) = (s.tabs()[0].id, s.tabs()[1].id);
    assert!(!s.pdf_bar_open());
    s.set_pdf_state(first, Some(state(1)));
    assert!(s.pdf_bar_open());
    assert_eq!(s.pdf_state(first), Some(&state(1)));
    // Another tab is active: hidden; back: shown again.
    s.activate_tab(1);
    assert!(!s.pdf_bar_open());
    s.set_pdf_state(second, None);
    s.activate_tab(0);
    assert!(s.pdf_bar_open());
    // The tab navigated away from the PDF.
    s.set_pdf_state(first, None);
    assert!(!s.pdf_bar_open());
}

#[test]
fn buttons_send_viewer_commands() {
    let mut s = shell();
    let tab = s.tabs()[0].id;
    s.set_pdf_state(tab, Some(state(1)));
    let [_, _, zoom_out, zoom_in, fit, download] = s.pdf_widgets();
    s.take_commands();
    for (id, action) in [
        (zoom_in, PdfAction::ZoomIn),
        (zoom_out, PdfAction::ZoomOut),
        (fit, PdfAction::FitWidth),
        (download, PdfAction::Download),
    ] {
        click(&mut s, id);
        assert_eq!(pdf_commands(&mut s), [(tab, action)]);
    }
}

#[test]
fn page_field_jumps_to_pages() {
    let mut s = shell();
    let tab = s.tabs()[0].id;
    s.set_pdf_state(tab, Some(state(2)));
    let [_, field, ..] = s.pdf_widgets();
    let enter = |s: &mut BrowserShell, text: &str| {
        click(s, field);
        s.handle_input(&InputEvent::Key(KeyEvent::named(
            NamedKey::End,
            Modifiers::default(),
        )));
        for _ in 0..4 {
            s.handle_input(&InputEvent::Key(KeyEvent::named(
                NamedKey::Backspace,
                Modifiers::default(),
            )));
        }
        for c in text.chars() {
            s.handle_input(&InputEvent::Key(KeyEvent::character(
                &c.to_string(),
                Modifiers::default(),
            )));
        }
        s.handle_input(&InputEvent::Key(KeyEvent::named(
            NamedKey::Enter,
            Modifiers::default(),
        )));
    };
    s.take_commands();
    enter(&mut s, "7");
    assert_eq!(pdf_commands(&mut s), [(tab, PdfAction::GoToPage(7))]);
    // Out of range or not a number: nothing.
    enter(&mut s, "13");
    assert_eq!(pdf_commands(&mut s), []);
    enter(&mut s, "x");
    assert_eq!(pdf_commands(&mut s), []);
}
