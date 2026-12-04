//! Clipboard and undo in text fields: copy, cut, paste (cleaned for one
//! line), select all, undo and redo, from the keyboard and as commands.

use rustomium_gfx::Size;
use rustomium_text::FontContext;
use rustomium_ui::widgets::{EditCommand, TextField};
use rustomium_ui::{
    ActionKind, InputEvent, KeyEvent, MemoryClipboard, Modifiers, NamedKey, Style, Theme, Ui,
    WidgetEvent, WidgetId,
};

fn field(text: &str) -> (Ui, WidgetId) {
    let mut ui = Ui::new(Theme::light(), FontContext::bundled_only());
    ui.set_size(Size::new(400.0, 100.0));
    let root = ui.root();
    let id = ui.add(root, TextField::new(), Style::fixed(300.0, 36.0));
    ui.widget_mut::<TextField>(id).unwrap().set_text(text);
    ui.focus(id);
    (ui, id)
}

fn cmd() -> Modifiers {
    if cfg!(target_os = "macos") {
        Modifiers {
            meta: true,
            ..Modifiers::default()
        }
    } else {
        Modifiers {
            ctrl: true,
            ..Modifiers::default()
        }
    }
}

fn shortcut(ui: &mut Ui, c: &str, shift: bool) {
    let mods = Modifiers { shift, ..cmd() };
    ui.handle(&InputEvent::Key(KeyEvent::character(c, mods)));
}

fn type_text(ui: &mut Ui, text: &str) {
    for c in text.chars() {
        ui.handle(&InputEvent::Key(KeyEvent::character(
            &c.to_string(),
            Modifiers::default(),
        )));
    }
}

fn key(ui: &mut Ui, k: NamedKey, mods: Modifiers) {
    ui.handle(&InputEvent::Key(KeyEvent::named(k, mods)));
}

fn tf(ui: &Ui, id: WidgetId) -> &TextField {
    ui.widget::<TextField>(id).unwrap()
}

fn shift() -> Modifiers {
    Modifiers {
        shift: true,
        ..Modifiers::default()
    }
}

#[test]
fn copy_cut_paste_with_the_keyboard() {
    let (mut ui, id) = field("hello world");
    // Focus selects everything; select the last word.
    key(&mut ui, NamedKey::End, Modifiers::default());
    for _ in 0..5 {
        key(&mut ui, NamedKey::ArrowLeft, shift());
    }
    assert_eq!(tf(&ui, id).selected_text(), Some("world"));
    shortcut(&mut ui, "c", false);
    assert_eq!(ui.clipboard().read_text().as_deref(), Some("world"));
    assert_eq!(tf(&ui, id).text(), "hello world");
    shortcut(&mut ui, "x", false);
    assert_eq!(tf(&ui, id).text(), "hello ");
    assert_eq!(tf(&ui, id).caret(), 6);
    assert!(!tf(&ui, id).has_selection());
    // Paste at the caret, twice.
    shortcut(&mut ui, "v", false);
    shortcut(&mut ui, "v", false);
    assert_eq!(tf(&ui, id).text(), "hello worldworld");
    assert_eq!(tf(&ui, id).caret(), 16);
    // The text changes are reported.
    let changes: Vec<String> = ui
        .take_actions()
        .into_iter()
        .filter_map(|a| match a.kind {
            ActionKind::TextChanged(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(changes, ["hello ", "hello world", "hello worldworld"]);
}

#[test]
fn paste_replaces_the_selection_and_is_cleaned() {
    let (mut ui, id) = field("abc");
    ui.clipboard().write_text("  example.com/\r\n  path \n");
    // Everything is selected after focus: paste replaces it.
    shortcut(&mut ui, "v", false);
    assert_eq!(tf(&ui, id).text(), "example.com/ path");
    assert_eq!(tf(&ui, id).caret(), tf(&ui, id).text().len());
    // Paste in the middle.
    key(&mut ui, NamedKey::Home, Modifiers::default());
    ui.clipboard().write_text("\n\n");
    shortcut(&mut ui, "v", false);
    assert_eq!(tf(&ui, id).text(), "example.com/ path", "blank paste");
    ui.clipboard().write_text("x\ty");
    shortcut(&mut ui, "v", false);
    assert_eq!(tf(&ui, id).text(), "x yexample.com/ path");
    assert_eq!(tf(&ui, id).caret(), 3);
}

#[test]
fn select_all_and_delete() {
    let (mut ui, id) = field("some text");
    key(&mut ui, NamedKey::End, Modifiers::default());
    assert!(!tf(&ui, id).has_selection());
    shortcut(&mut ui, "a", false);
    assert_eq!(tf(&ui, id).selection(), 0..9);
    assert!(!tf(&ui, id).can(EditCommand::SelectAll, false));
    ui.send_event(id, &WidgetEvent::Edit(EditCommand::Delete));
    assert_eq!(tf(&ui, id).text(), "");
    assert!(!tf(&ui, id).can(EditCommand::Delete, false));
    assert!(!tf(&ui, id).can(EditCommand::Copy, true));
    assert!(tf(&ui, id).can(EditCommand::Paste, true));
    assert!(!tf(&ui, id).can(EditCommand::Paste, false));
}

#[test]
fn undo_and_redo() {
    let (mut ui, id) = field("");
    type_text(&mut ui, "abc");
    type_text(&mut ui, " def");
    assert_eq!(tf(&ui, id).text(), "abc def");
    // Consecutive typing is one step.
    shortcut(&mut ui, "z", false);
    assert_eq!(tf(&ui, id).text(), "");
    shortcut(&mut ui, "z", true);
    assert_eq!(tf(&ui, id).text(), "abc def");
    // A paste is a step of its own, and so is a cut.
    ui.clipboard().write_text("XY");
    shortcut(&mut ui, "v", false);
    assert_eq!(tf(&ui, id).text(), "abc defXY");
    key(&mut ui, NamedKey::ArrowLeft, shift());
    key(&mut ui, NamedKey::ArrowLeft, shift());
    shortcut(&mut ui, "x", false);
    assert_eq!(tf(&ui, id).text(), "abc def");
    assert_eq!(ui.clipboard().read_text().as_deref(), Some("XY"));
    shortcut(&mut ui, "z", false);
    assert_eq!(tf(&ui, id).text(), "abc defXY");
    // Undo restores the selection the cut removed.
    assert_eq!(tf(&ui, id).selected_text(), Some("XY"));
    shortcut(&mut ui, "z", false);
    assert_eq!(tf(&ui, id).text(), "abc def");
    // Ctrl+Y redoes.
    shortcut(&mut ui, "y", false);
    assert_eq!(tf(&ui, id).text(), "abc defXY");
    // Backspaces join one step; a new edit drops the redo list.
    key(&mut ui, NamedKey::End, Modifiers::default());
    key(&mut ui, NamedKey::Backspace, Modifiers::default());
    key(&mut ui, NamedKey::Backspace, Modifiers::default());
    assert_eq!(tf(&ui, id).text(), "abc def");
    assert!(!tf(&ui, id).can_redo());
    ui.send_event(id, &WidgetEvent::Edit(EditCommand::Undo));
    assert_eq!(tf(&ui, id).text(), "abc defXY");
    // Setting the text forgets the history.
    ui.widget_mut::<TextField>(id).unwrap().set_text("new");
    assert!(!tf(&ui, id).can_undo());
}

#[test]
fn escape_reverts_and_can_be_undone() {
    let (mut ui, id) = field("https://a.example/");
    type_text(&mut ui, "typed");
    key(&mut ui, NamedKey::Escape, Modifiers::default());
    assert_eq!(tf(&ui, id).text(), "https://a.example/");
    shortcut(&mut ui, "z", false);
    assert_eq!(tf(&ui, id).text(), "typed");
}

#[test]
fn password_fields_do_not_copy() {
    let mut ui = Ui::new(Theme::light(), FontContext::bundled_only());
    let root = ui.root();
    let id = ui.add(root, TextField::new().secret(), Style::fixed(300.0, 36.0));
    ui.widget_mut::<TextField>(id).unwrap().set_text("hunter2");
    ui.focus(id);
    ui.set_clipboard(Box::new(MemoryClipboard {
        text: Some("before".into()),
    }));
    shortcut(&mut ui, "c", false);
    shortcut(&mut ui, "x", false);
    assert_eq!(ui.clipboard().read_text().as_deref(), Some("before"));
    assert_eq!(tf(&ui, id).text(), "hunter2");
    assert!(!tf(&ui, id).can(EditCommand::Copy, true));
}
