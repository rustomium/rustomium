//! Page request prompts (permissions, sign-in), the pop-ups blocked
//! button and fullscreen mode: clicks, typing, Enter and Escape produce the
//! answers; fullscreen hides the browser UI.

use rustomium_gfx::Size;
use rustomium_text::FontContext;
use rustomium_ui::icons::Icon;
use rustomium_ui::{
    BrowserShell, InputEvent, KeyEvent, Modifiers, NamedKey, PagePromptView, PointerButton,
    PromptAnswer, PromptButton, PromptField, ShellCommand, ShellOptions, Theme, WidgetId,
};

fn shell() -> BrowserShell {
    let mut s = BrowserShell::new(ShellOptions {
        theme: Theme::light(),
        custom_frame: true,
        fonts: FontContext::bundled_only(),
    });
    s.set_size(Size::new(1000.0, 700.0));
    s.paint();
    s.take_commands();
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

fn sign_in(tab: u64) -> PagePromptView {
    PagePromptView {
        tab,
        tag: 7,
        icon: Icon::Lock,
        title: "Sign in".into(),
        lines: vec!["https://a.test".into()],
        fields: vec![
            PromptField {
                label: "Username".into(),
                value: "ann".into(),
                secret: false,
            },
            PromptField {
                label: "Password".into(),
                value: String::new(),
                secret: true,
            },
        ],
        buttons: vec![
            PromptButton::new("Cancel", false),
            PromptButton::new("Sign in", true),
        ],
    }
}

#[test]
fn permission_prompt_buttons_answer() {
    let mut s = shell();
    let tab = s.tabs()[0].id;
    s.show_page_prompt(Some(PagePromptView {
        tab,
        tag: 3,
        icon: Icon::Bell,
        title: "a.test wants to".into(),
        lines: vec!["Show notifications".into()],
        fields: Vec::new(),
        buttons: vec![
            PromptButton::new("Block", false),
            PromptButton::new("Allow", true),
        ],
    }));
    assert!(s.page_prompt().is_some());
    let (buttons, fields) = s.page_prompt_widgets();
    assert_eq!((buttons.len(), fields.len()), (2, 0));
    click(&mut s, buttons[1]);
    assert_eq!(
        s.take_commands(),
        [ShellCommand::PagePrompt(PromptAnswer {
            tab,
            tag: 3,
            button: Some(1),
            fields: Vec::new(),
        })]
    );
    assert!(s.page_prompt().is_none());
}

#[test]
fn sign_in_prompt_takes_typed_credentials() {
    let mut s = shell();
    let tab = s.tabs()[0].id;
    s.show_page_prompt(Some(sign_in(tab)));
    let (_, fields) = s.page_prompt_widgets();
    // The username field has the focus; Tab moves to the password.
    s.handle_input(&InputEvent::Key(KeyEvent::named(
        NamedKey::Tab,
        Modifiers::default(),
    )));
    assert_eq!(s.ui().focused(), Some(fields[1]));
    for c in "pw!".chars() {
        let k = KeyEvent::character(&c.to_string(), Modifiers::default());
        s.handle_input(&InputEvent::Key(k.clone()));
        s.handle_input(&InputEvent::KeyUp(k));
    }
    // The password paints as bullets (no crash shaping it) and Enter signs in.
    s.paint();
    s.handle_input(&InputEvent::Key(KeyEvent::named(
        NamedKey::Enter,
        Modifiers::default(),
    )));
    assert_eq!(
        s.take_commands(),
        [ShellCommand::PagePrompt(PromptAnswer {
            tab,
            tag: 7,
            button: Some(1),
            fields: vec!["ann".into(), "pw!".into()],
        })]
    );
    // Escape closes a prompt without a button.
    s.show_page_prompt(Some(sign_in(tab)));
    s.handle_input(&InputEvent::Key(KeyEvent::named(
        NamedKey::Escape,
        Modifiers::default(),
    )));
    let commands = s.take_commands();
    assert!(
        matches!(
            &commands[..],
            [ShellCommand::PagePrompt(PromptAnswer { button: None, .. })]
        ),
        "{commands:?}"
    );
}

#[test]
fn popups_button_and_fullscreen() {
    let mut s = shell();
    assert!(!s.popups_blocked_shown());
    s.set_popups_blocked(true);
    assert!(s.popups_blocked_shown());
    let b = s.popups_blocked_button();
    click(&mut s, b);
    assert_eq!(s.take_commands(), [ShellCommand::PopupsBlockedClicked]);

    let before = s.content_rect();
    assert!(before.y0 > 0.0);
    s.set_fullscreen(true);
    s.paint();
    assert!(s.is_fullscreen());
    let full = s.content_rect();
    assert_eq!((full.y0, full.height()), (0.0, 700.0));
    s.set_fullscreen(false);
    s.paint();
    assert_eq!(s.content_rect(), before);
}
