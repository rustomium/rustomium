//! The bookmarks bar (overflow menu, folder menus, middle click, drag to
//! reorder, Ctrl+Shift+B) and the star's dialog (name, folder picker,
//! Remove, Done, Escape, clicks elsewhere).

use rustomium_gfx::{Point, Size};
use rustomium_text::FontContext;
use rustomium_ui::{
    BookmarkCommand, BookmarkEditorView, BookmarkFolder, BookmarkItem, BrowserShell, InputEvent,
    KeyEvent, Modifiers, NamedKey, PointerButton, ShellCommand, ShellOptions, Theme, WidgetId,
};

fn shell(width: f32) -> BrowserShell {
    let mut s = BrowserShell::new(ShellOptions {
        theme: Theme::light(),
        custom_frame: true,
        fonts: FontContext::bundled_only(),
    });
    s.set_size(Size::new(width, 600.0));
    s.paint();
    s
}

fn press(s: &mut BrowserShell, at: Point, button: PointerButton) {
    s.handle_input(&InputEvent::PointerMove(at));
    s.handle_input(&InputEvent::PointerDown { pos: at, button });
    s.handle_input(&InputEvent::PointerUp { pos: at, button });
}

fn click(s: &mut BrowserShell, id: WidgetId) {
    s.paint();
    let c = s.ui().rect(id).center();
    press(s, c, PointerButton::Primary);
}

fn url(id: i64, title: &str) -> BookmarkItem {
    BookmarkItem {
        id,
        title: title.into(),
        url: Some(format!("https://{}.example/", title.to_lowercase())),
        children: Vec::new(),
    }
}

fn bar() -> Vec<BookmarkItem> {
    let mut items = vec![
        url(10, "News"),
        BookmarkItem {
            id: 11,
            title: "Work".into(),
            url: None,
            children: vec![
                url(20, "Mail"),
                BookmarkItem {
                    id: 21,
                    title: "Docs".into(),
                    url: None,
                    children: vec![url(30, "Spec")],
                },
            ],
        },
    ];
    for i in 0..12 {
        items.push(url(100 + i, &format!("Site{i}")));
    }
    items
}

fn ctrl_shift(c: &str) -> InputEvent {
    InputEvent::Key(KeyEvent::character(
        c,
        Modifiers {
            ctrl: true,
            shift: true,
            ..Modifiers::default()
        },
    ))
}

#[test]
fn bar_shows_toggles_and_overflows() {
    let mut s = shell(700.0);
    let content = s.content_rect();
    s.set_bookmarks_bar(true, 2, bar());
    s.paint();
    assert!(s.bookmarks_bar_visible());
    assert!(
        s.content_rect().y0 > content.y0,
        "the page moves down under the bar"
    );
    let buttons = s.bookmark_bar_buttons();
    assert_eq!(buttons.len(), 14);
    let shown = buttons.iter().filter(|(_, v)| *v).count();
    assert!((2..14).contains(&shown), "{shown} shown");
    // The » menu lists the others.
    let chevron = s.bookmark_overflow_button();
    click(&mut s, chevron);
    assert!(s.bookmark_menu_open());
    let entries = s.bookmark_menu_entries();
    assert_eq!(entries.len(), 14 - shown);
    assert_eq!(entries.last().unwrap().0, "Site11");
    let (_, row) = entries.last().cloned().unwrap();
    click(&mut s, row);
    assert!(!s.bookmark_menu_open());
    assert_eq!(
        s.take_commands(),
        [ShellCommand::Bookmark(BookmarkCommand::Open {
            url: "https://site11.example/".into(),
            new_tab: false
        })]
    );
    // Wider: everything fits.
    s.set_size(Size::new(2400.0, 600.0));
    assert!(s.bookmark_bar_buttons().iter().all(|(_, v)| *v));
    // Ctrl+Shift+B asks the application to toggle it.
    s.handle_input(&ctrl_shift("B"));
    assert_eq!(
        s.take_commands(),
        [ShellCommand::Bookmark(BookmarkCommand::ToggleBar)]
    );
    s.set_bookmarks_bar(false, 2, bar());
    s.paint();
    assert!(!s.bookmarks_bar_visible());
    assert_eq!(s.content_rect().y0, content.y0);
}

#[test]
fn folders_open_menus_and_middle_click_opens_new_tabs() {
    let mut s = shell(1200.0);
    s.set_bookmarks_bar(true, 2, bar());
    let buttons = s.bookmark_bar_buttons();
    // Middle click on a bookmark: a new tab.
    s.paint();
    let news = s.ui().rect(buttons[0].0).center();
    press(&mut s, news, PointerButton::Middle);
    assert_eq!(
        s.take_commands(),
        [ShellCommand::Bookmark(BookmarkCommand::Open {
            url: "https://news.example/".into(),
            new_tab: true
        })]
    );
    // A folder: its menu; a subfolder opens in place.
    click(&mut s, buttons[1].0);
    let names: Vec<String> = s.bookmark_menu_entries().into_iter().map(|e| e.0).collect();
    assert_eq!(names, ["Mail", "Docs"]);
    let docs = s.bookmark_menu_entries()[1].1;
    click(&mut s, docs);
    assert!(s.bookmark_menu_open());
    let spec = s.bookmark_menu_entries()[0].clone();
    assert_eq!(spec.0, "Spec");
    // Middle click in the menu: a new tab too.
    s.paint();
    let c = s.ui().rect(spec.1).center();
    press(&mut s, c, PointerButton::Middle);
    assert!(!s.bookmark_menu_open());
    assert_eq!(
        s.take_commands(),
        [ShellCommand::Bookmark(BookmarkCommand::Open {
            url: "https://spec.example/".into(),
            new_tab: true
        })]
    );
    // Escape closes a menu.
    click(&mut s, buttons[1].0);
    s.handle_input(&InputEvent::Key(KeyEvent::named(
        NamedKey::Escape,
        Modifiers::default(),
    )));
    assert!(!s.bookmark_menu_open());
    assert!(s.take_commands().is_empty());
}

#[test]
fn drag_reorders_the_bar() {
    let mut s = shell(1600.0);
    s.set_bookmarks_bar(true, 2, bar());
    let buttons = s.bookmark_bar_buttons();
    s.paint();
    let from = s.ui().rect(buttons[0].0).center();
    let to_rect = s.ui().rect(buttons[3].0);
    // Dropped on the right half of the fourth: after it.
    let to = Point::new(to_rect.x1 - 3.0, to_rect.center().y);
    s.handle_input(&InputEvent::PointerMove(from));
    s.handle_input(&InputEvent::PointerDown {
        pos: from,
        button: PointerButton::Primary,
    });
    s.handle_input(&InputEvent::PointerMove(Point::new(from.x + 20.0, from.y)));
    s.handle_input(&InputEvent::PointerMove(to));
    s.handle_input(&InputEvent::PointerUp {
        pos: to,
        button: PointerButton::Primary,
    });
    assert_eq!(
        s.take_commands(),
        [ShellCommand::Bookmark(BookmarkCommand::Move {
            id: 10,
            parent: 2,
            index: 3
        })]
    );
    // A small wiggle is still a click.
    s.handle_input(&InputEvent::PointerDown {
        pos: from,
        button: PointerButton::Primary,
    });
    s.handle_input(&InputEvent::PointerMove(Point::new(from.x + 2.0, from.y)));
    s.handle_input(&InputEvent::PointerUp {
        pos: Point::new(from.x + 2.0, from.y),
        button: PointerButton::Primary,
    });
    assert!(matches!(
        s.take_commands().as_slice(),
        [ShellCommand::Bookmark(BookmarkCommand::Open {
            new_tab: false,
            ..
        })]
    ));
}

fn editor() -> BookmarkEditorView {
    BookmarkEditorView {
        id: 7,
        title: "Example Domain".into(),
        folder: 2,
        folders: vec![
            BookmarkFolder {
                id: 2,
                title: "Bookmarks bar".into(),
                depth: 0,
            },
            BookmarkFolder {
                id: 11,
                title: "Work".into(),
                depth: 1,
            },
            BookmarkFolder {
                id: 3,
                title: "Other bookmarks".into(),
                depth: 0,
            },
        ],
        added: true,
    }
}

#[test]
fn star_dialog_saves_name_and_folder() {
    let mut s = shell(1000.0);
    s.show_bookmark_editor(Some(editor()));
    assert!(s.bookmark_editor_open());
    let (name, picker, _, done) = s.bookmark_editor_widgets().unwrap();
    // The name is focused and selected: typing replaces it.
    assert_eq!(s.ui().focused(), Some(name));
    s.handle_input(&InputEvent::Text("Ex".into()));
    // The folder picker lists the folders.
    click(&mut s, picker);
    let entries = s.bookmark_menu_entries();
    assert_eq!(entries.len(), 3);
    assert!(entries[1].0.ends_with("Work"));
    click(&mut s, entries[1].1);
    assert!(s.bookmark_editor_open(), "picking keeps the dialog open");
    click(&mut s, done);
    assert!(!s.bookmark_editor_open());
    assert_eq!(
        s.take_commands(),
        [ShellCommand::Bookmark(BookmarkCommand::Save {
            id: 7,
            title: "Ex".into(),
            folder: 11
        })]
    );
}

#[test]
fn star_dialog_remove_escape_and_click_elsewhere() {
    let mut s = shell(1000.0);
    s.show_bookmark_editor(Some(editor()));
    let (_, _, remove, _) = s.bookmark_editor_widgets().unwrap();
    click(&mut s, remove);
    assert_eq!(
        s.take_commands(),
        [ShellCommand::Bookmark(BookmarkCommand::Remove { id: 7 })]
    );
    assert!(!s.bookmark_editor_open());
    // Escape and Enter keep it, with the name.
    for key in [NamedKey::Escape, NamedKey::Enter] {
        s.show_bookmark_editor(Some(editor()));
        s.handle_input(&InputEvent::Key(KeyEvent::named(key, Modifiers::default())));
        assert!(!s.bookmark_editor_open(), "{key:?}");
        assert_eq!(
            s.take_commands(),
            [ShellCommand::Bookmark(BookmarkCommand::Save {
                id: 7,
                title: "Example Domain".into(),
                folder: 2
            })]
        );
    }
    // A click on the page closes it the same way.
    s.show_bookmark_editor(Some(editor()));
    s.paint();
    let page = s.content_rect().center();
    press(
        &mut s,
        Point::new(page.x - 300.0, page.y + 100.0),
        PointerButton::Primary,
    );
    assert!(!s.bookmark_editor_open());
    assert!(
        s.take_commands()
            .iter()
            .any(|c| matches!(c, ShellCommand::Bookmark(BookmarkCommand::Save { .. })))
    );
    // The star again closes it too (instead of asking again).
    s.show_bookmark_editor(Some(editor()));
    let star = s.omnibox();
    s.paint();
    let r = s.ui().rect(star);
    press(
        &mut s,
        Point::new(r.x1 - 16.0, r.center().y),
        PointerButton::Primary,
    );
    assert!(!s.bookmark_editor_open());
    let cmds = s.take_commands();
    assert!(!cmds.contains(&ShellCommand::ToggleBookmark), "{cmds:?}");
}
