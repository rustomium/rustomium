//! The text fields' context menu: entries and their enabled states,
//! keyboard navigation, choosing entries, closing, accessibility.

use rustomium_gfx::{Point, Size};
use rustomium_text::FontContext;
use rustomium_ui::widgets::{EditCommand, TextField};
use rustomium_ui::{
    BrowserShell, FieldMenuAction, InputEvent, KeyEvent, Modifiers, NamedKey, PointerButton,
    ShellCommand, ShellOptions, Theme,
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

fn right_click(s: &mut BrowserShell, pos: Point) {
    s.handle_input(&InputEvent::PointerMove(pos));
    s.handle_input(&InputEvent::PointerDown {
        pos,
        button: PointerButton::Secondary,
    });
    s.handle_input(&InputEvent::PointerUp {
        pos,
        button: PointerButton::Secondary,
    });
    s.paint();
}

fn left_click(s: &mut BrowserShell, pos: Point) {
    s.handle_input(&InputEvent::PointerMove(pos));
    s.handle_input(&InputEvent::PointerDown {
        pos,
        button: PointerButton::Primary,
    });
    s.handle_input(&InputEvent::PointerUp {
        pos,
        button: PointerButton::Primary,
    });
    s.paint();
}

fn key(s: &mut BrowserShell, k: NamedKey) {
    s.handle_input(&InputEvent::Key(KeyEvent::named(k, Modifiers::default())));
}

fn omnibox_point(s: &mut BrowserShell) -> Point {
    let id = s.omnibox();
    let r = s.ui().rect(id);
    Point::new(r.x0 + 120.0, r.center().y)
}

fn labels_enabled(s: &BrowserShell) -> Vec<(String, bool)> {
    s.field_menu()
        .items()
        .iter()
        .map(|i| (i.label.clone(), i.enabled))
        .collect()
}

fn index_of(s: &BrowserShell, action: FieldMenuAction) -> usize {
    s.field_menu_actions()
        .iter()
        .position(|&a| a == action)
        .expect("entry")
}

fn enabled(s: &BrowserShell, action: FieldMenuAction) -> bool {
    s.field_menu().items()[index_of(s, action)].enabled
}

/// Clicks an entry with the pointer.
fn choose(s: &mut BrowserShell, action: FieldMenuAction) {
    let row = s.field_menu().rows()[index_of(s, action)];
    let c = s.ui().rect(row).center();
    left_click(s, c);
}

#[test]
fn entries_and_enabled_states() {
    let mut s = shell();
    let at = omnibox_point(&mut s);
    right_click(&mut s, at);
    assert!(s.field_menu().is_open());
    // The unfocused omnibox took the focus with everything selected.
    let omnibox = s.omnibox();
    assert_eq!(s.ui().focused(), Some(omnibox));
    let labels: Vec<String> = labels_enabled(&s).into_iter().map(|(l, _)| l).collect();
    assert_eq!(
        labels,
        [
            "Undo",
            "Cut",
            "Copy",
            "Paste",
            "Paste and go",
            "Delete",
            "Select all"
        ]
    );
    use FieldMenuAction::{Edit, PasteAndGo};
    // "rustomium://welcome" is selected; the clipboard is empty.
    assert!(!enabled(&s, Edit(EditCommand::Undo)));
    assert!(enabled(&s, Edit(EditCommand::Cut)));
    assert!(enabled(&s, Edit(EditCommand::Copy)));
    assert!(!enabled(&s, Edit(EditCommand::Paste)));
    assert!(!enabled(&s, PasteAndGo));
    assert!(enabled(&s, Edit(EditCommand::Delete)));
    assert!(!enabled(&s, Edit(EditCommand::SelectAll)));
    // Copy through the menu; then paste is available.
    choose(&mut s, Edit(EditCommand::Copy));
    assert!(!s.field_menu().is_open());
    assert_eq!(
        s.ui().clipboard().read_text().as_deref(),
        Some("rustomium://welcome")
    );
    key(&mut s, NamedKey::End);
    right_click(&mut s, at);
    assert!(enabled(&s, Edit(EditCommand::Paste)));
    assert!(enabled(&s, PasteAndGo));
    assert!(!enabled(&s, Edit(EditCommand::Copy)), "no selection");
    assert!(!enabled(&s, Edit(EditCommand::Delete)));
    assert!(enabled(&s, Edit(EditCommand::SelectAll)));
    // The find bar's field has no "Paste and go".
    key(&mut s, NamedKey::Escape);
    s.open_find();
    let (find, _) = s.find_widgets();
    let r = s.ui().rect(find);
    right_click(&mut s, r.center());
    assert!(s.field_menu().is_open());
    assert!(
        !s.field_menu_actions()
            .contains(&FieldMenuAction::PasteAndGo)
    );
}

#[test]
fn keyboard_navigation_skips_disabled_entries() {
    let mut s = shell();
    let at = omnibox_point(&mut s);
    right_click(&mut s, at);
    assert_eq!(s.field_menu().highlighted(), None);
    // Down: Cut (Undo is disabled), Copy, then Delete (Paste and Paste
    // and go are disabled), then around to Cut.
    key(&mut s, NamedKey::ArrowDown);
    assert_eq!(s.field_menu().highlighted(), Some(1));
    key(&mut s, NamedKey::ArrowDown);
    assert_eq!(s.field_menu().highlighted(), Some(2));
    key(&mut s, NamedKey::ArrowDown);
    assert_eq!(s.field_menu().highlighted(), Some(5));
    key(&mut s, NamedKey::ArrowDown);
    assert_eq!(s.field_menu().highlighted(), Some(1), "wraps");
    key(&mut s, NamedKey::ArrowUp);
    assert_eq!(s.field_menu().highlighted(), Some(5));
    key(&mut s, NamedKey::Home);
    assert_eq!(s.field_menu().highlighted(), Some(1));
    key(&mut s, NamedKey::End);
    assert_eq!(s.field_menu().highlighted(), Some(5));
    // The highlighted entry has the accessibility focus.
    let row = s.field_menu().rows()[5];
    let tree = s.accessibility_tree();
    assert_eq!(tree.focus, Some(s.ui().access_id(row)));
    let surface = s.field_menu().surface();
    let menu = s.ui().access_id(surface);
    let (_, node) = tree.nodes.iter().find(|(id, _)| *id == menu).unwrap();
    assert_eq!(node.role(), rustomium_ui::accesskit::Role::Menu);
    // Enter chooses Delete: the omnibox empties, the focus stays.
    key(&mut s, NamedKey::Enter);
    assert!(!s.field_menu().is_open());
    let omnibox = s.omnibox();
    assert_eq!(s.ui().widget::<TextField>(omnibox).unwrap().text(), "");
    assert_eq!(s.ui().focused(), Some(omnibox));
    assert_eq!(s.tabs()[0].omnibox, "");
    // Undo is now available, from the keyboard menu (Shift+F10).
    s.handle_input(&InputEvent::Key(KeyEvent::named(
        NamedKey::F10,
        Modifiers {
            shift: true,
            ..Modifiers::default()
        },
    )));
    assert!(s.field_menu().is_open());
    assert_eq!(s.field_menu().highlighted(), Some(0), "Undo first");
    key(&mut s, NamedKey::Space);
    assert_eq!(
        s.ui().widget::<TextField>(omnibox).unwrap().text(),
        "rustomium://welcome"
    );
}

#[test]
fn closing() {
    let mut s = shell();
    let at = omnibox_point(&mut s);
    // Escape closes the menu only (the omnibox keeps the focus and text).
    right_click(&mut s, at);
    key(&mut s, NamedKey::Escape);
    assert!(!s.field_menu().is_open());
    let omnibox = s.omnibox();
    assert_eq!(s.ui().focused(), Some(omnibox));
    // Typing while it is open does not edit the field.
    right_click(&mut s, at);
    s.handle_input(&InputEvent::Key(KeyEvent::character(
        "x",
        Modifiers::default(),
    )));
    assert_eq!(
        s.ui().widget::<TextField>(omnibox).unwrap().text(),
        "rustomium://welcome"
    );
    // A click outside closes it.
    let page = s.content_rect().center();
    left_click(&mut s, page);
    assert!(!s.field_menu().is_open());
    // So does losing the window focus, or a tab switch.
    right_click(&mut s, at);
    s.handle_input(&InputEvent::WindowFocus(false));
    assert!(!s.field_menu().is_open());
    s.handle_input(&InputEvent::WindowFocus(true));
    right_click(&mut s, at);
    s.activate_tab(1);
    assert!(!s.field_menu().is_open());
    // A right click on the page does not open it.
    right_click(&mut s, page);
    assert!(!s.field_menu().is_open());
}

#[test]
fn paste_and_go() {
    let mut s = shell();
    s.ui().clipboard().write_text("  example.com/a\nb  ");
    let at = omnibox_point(&mut s);
    right_click(&mut s, at);
    s.take_commands();
    choose(&mut s, FieldMenuAction::PasteAndGo);
    assert_eq!(
        s.take_commands(),
        [ShellCommand::Navigate("example.com/a b".into())]
    );
    assert_eq!(s.ui().focused(), None);
    assert_eq!(s.tabs()[0].omnibox, "example.com/a b");
}

#[test]
fn cut_through_the_menu_reports_the_change() {
    let mut s = shell();
    let at = omnibox_point(&mut s);
    right_click(&mut s, at);
    choose(&mut s, FieldMenuAction::Edit(EditCommand::Cut));
    assert_eq!(s.tabs()[0].omnibox, "");
    assert_eq!(
        s.ui().clipboard().read_text().as_deref(),
        Some("rustomium://welcome")
    );
}
