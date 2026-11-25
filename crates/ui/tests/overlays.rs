//! The downloads bubble, the "Save password?" bubble, the sign-in
//! dropdown and the app menu: clicks produce shell commands, Escape and
//! clicks elsewhere close pop-ups, shortcuts open the pages.

use rustomium_gfx::{Point, Size};
use rustomium_text::FontContext;
use rustomium_ui::{
    AutofillItem, BrowserShell, DownloadCommand, DownloadItemState, DownloadItemView, InputEvent,
    KeyEvent, MenuCommand, Modifiers, NamedKey, PasswordPromptCommand, PasswordPromptView,
    PointerButton, ShellCommand, ShellOptions, Theme, WidgetId,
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

fn item(id: i64, state: DownloadItemState) -> DownloadItemView {
    DownloadItemView {
        id,
        name: format!("file{id}.bin"),
        status: "status".into(),
        progress: Some(0.5),
        state,
    }
}

#[test]
fn downloads_bubble_actions() {
    let mut s = shell();
    assert!(!s.downloads_bubble_open());
    s.set_downloads(vec![item(1, DownloadItemState::Dangerous)]);
    assert!(s.downloads_bubble_open());
    let actions = s.download_action_widgets();
    let (keep, _) = actions
        .iter()
        .find(|(_, c)| *c == DownloadCommand::Keep(1))
        .cloned()
        .expect("keep button");
    click(&mut s, keep);
    assert_eq!(
        s.take_commands(),
        [ShellCommand::Download(DownloadCommand::Keep(1))]
    );
    // A click on the page closes the bubble; the button toggles it.
    s.paint();
    let page = s.content_rect().center();
    s.handle_input(&InputEvent::PointerDown {
        pos: page,
        button: PointerButton::Primary,
    });
    s.handle_input(&InputEvent::PointerUp {
        pos: page,
        button: PointerButton::Primary,
    });
    assert!(!s.downloads_bubble_open());
    let button = s.downloads_button();
    click(&mut s, button);
    assert!(s.downloads_bubble_open());
    s.handle_input(&InputEvent::Key(KeyEvent::named(
        NamedKey::Escape,
        Modifiers::default(),
    )));
    assert!(!s.downloads_bubble_open());
}

#[test]
fn password_prompt_answers() {
    let mut s = shell();
    s.take_commands();
    s.show_password_prompt(Some(PasswordPromptView {
        username: "ann".into(),
        update: true,
        origin: "https://a.test".into(),
    }));
    assert!(s.password_prompt_open());
    let (save, _never) = s.password_prompt_widgets().expect("buttons");
    click(&mut s, save);
    assert_eq!(
        s.take_commands(),
        [ShellCommand::PasswordPrompt(PasswordPromptCommand::Save)]
    );
    assert!(!s.password_prompt_open());
    s.show_password_prompt(Some(PasswordPromptView {
        username: String::new(),
        update: false,
        origin: "https://a.test".into(),
    }));
    let (_, never) = s.password_prompt_widgets().expect("buttons");
    click(&mut s, never);
    assert_eq!(
        s.take_commands(),
        [ShellCommand::PasswordPrompt(PasswordPromptCommand::Never)]
    );
}

#[test]
fn autofill_dropdown_picks() {
    let mut s = shell();
    s.take_commands();
    let tab = s.tabs()[0].id;
    s.show_autofill(
        tab,
        (100.0, 100.0, 240.0, 30.0),
        vec![
            AutofillItem {
                title: "ann".into(),
                subtitle: None,
            },
            AutofillItem {
                title: "bob".into(),
                subtitle: Some("login.example.com".into()),
            },
        ],
    );
    assert!(s.autofill_open());
    let rows = s.autofill_rows();
    assert_eq!(rows.len(), 3, "two sign-ins and Manage passwords");
    click(&mut s, rows[1]);
    assert_eq!(
        s.take_commands(),
        [ShellCommand::AutofillPick { tab, index: 1 }]
    );
    assert!(!s.autofill_open());
}

#[test]
fn app_menu_and_shortcuts() {
    let mut s = shell();
    s.take_commands();
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    s.handle_input(&InputEvent::Key(KeyEvent::character("j", ctrl)));
    assert_eq!(
        s.take_commands(),
        [ShellCommand::Menu(MenuCommand::Downloads)]
    );
    let ctrl_shift = Modifiers {
        ctrl: true,
        shift: true,
        ..Modifiers::default()
    };
    s.handle_input(&InputEvent::Key(KeyEvent::character("R", ctrl_shift)));
    assert_eq!(s.take_commands(), [ShellCommand::HardReload]);
    s.toggle_menu();
    assert!(s.menu_open());
    let (row, cmd) = s
        .menu_rows()
        .into_iter()
        .find(|(_, c)| *c == MenuCommand::Passwords)
        .expect("passwords entry");
    assert_eq!(cmd, MenuCommand::Passwords);
    click(&mut s, row);
    assert_eq!(
        s.take_commands(),
        [ShellCommand::Menu(MenuCommand::Passwords)]
    );
    assert!(!s.menu_open());
    let _ = Point::ZERO;
}

/// Shift+Esc opens the task manager (UI-051), also from the app menu;
/// plain Esc does not.
#[test]
fn shift_escape_opens_the_task_manager() {
    let mut s = shell();
    let shift = Modifiers {
        shift: true,
        ..Modifiers::default()
    };
    s.handle_input(&InputEvent::Key(KeyEvent::named(NamedKey::Escape, shift)));
    assert_eq!(
        s.take_commands(),
        [ShellCommand::Menu(MenuCommand::TaskManager)]
    );
    s.handle_input(&InputEvent::Key(KeyEvent::named(
        NamedKey::Escape,
        Modifiers::default(),
    )));
    assert!(
        !s.take_commands()
            .contains(&ShellCommand::Menu(MenuCommand::TaskManager))
    );
    s.toggle_menu();
    let (row, _) = s
        .menu_rows()
        .into_iter()
        .find(|(_, c)| *c == MenuCommand::TaskManager)
        .expect("task manager entry");
    click(&mut s, row);
    assert_eq!(
        s.take_commands(),
        [ShellCommand::Menu(MenuCommand::TaskManager)]
    );
}
