//! Accessibility of the shell: roles and names of the controls, actions
//! from assistive technologies, and keyboard focus movement.

use rustomium_gfx::Size;
use rustomium_text::FontContext;
use rustomium_ui::accesskit::{Action, ActionData, Node, NodeId, Role};
use rustomium_ui::{
    BrowserShell, InputEvent, KeyEvent, Modifiers, NamedKey, ShellCommand, ShellOptions, TabInfo,
    Theme,
};

fn shell() -> BrowserShell {
    let mut s = BrowserShell::new(ShellOptions {
        theme: Theme::light(),
        custom_frame: true,
        fonts: FontContext::bundled_only(),
    });
    s.set_size(Size::new(1200.0, 800.0));
    s.set_tabs(
        vec![
            TabInfo::with_url("First page", "https://a.test/"),
            TabInfo::with_url("Second page", "https://b.test/"),
        ],
        1,
    );
    s.paint();
    s
}

fn find<'a>(nodes: &'a [(NodeId, Node)], role: Role, label: &str) -> Option<&'a (NodeId, Node)> {
    nodes
        .iter()
        .find(|(_, n)| n.role() == role && n.label() == Some(label))
}

fn key(s: &mut BrowserShell, k: NamedKey, shift: bool) {
    let mods = Modifiers {
        shift,
        ..Modifiers::default()
    };
    s.handle_input(&InputEvent::Key(KeyEvent::named(k, mods)));
}

fn focused_label(s: &mut BrowserShell) -> Option<String> {
    let t = s.accessibility_tree();
    let f = t.focus?;
    t.nodes
        .iter()
        .find(|(id, _)| *id == f)
        .and_then(|(_, n)| n.label().map(str::to_owned))
}

#[test]
fn controls_have_roles_and_names() {
    let mut s = shell();
    let t = s.accessibility_tree();
    for (role, label) in [
        (Role::TabList, "Tabs"),
        (Role::Tab, "First page"),
        (Role::Tab, "Second page"),
        (Role::Button, "New tab"),
        (Role::Button, "Close tab"),
        (Role::Button, "Minimize"),
        (Role::Button, "Maximize"),
        (Role::Button, "Close"),
        (Role::Toolbar, "Navigation"),
        (Role::Button, "Back"),
        (Role::Button, "Forward"),
        (Role::Button, "Reload"),
        (Role::EditableComboBox, "Address and search bar"),
        (Role::Button, "Customize and control rustOmium"),
        (Role::Pane, "Page content"),
    ] {
        assert!(find(&t.nodes, role, label).is_some(), "{role:?} {label}");
    }
    let (_, second) = find(&t.nodes, Role::Tab, "Second page").unwrap();
    assert_eq!(second.is_selected(), Some(true));
    let (_, first) = find(&t.nodes, Role::Tab, "First page").unwrap();
    assert_eq!(first.is_selected(), Some(false));
    let (_, back) = find(&t.nodes, Role::Button, "Back").unwrap();
    assert!(back.is_disabled(), "no history yet");
    // Every node is reachable from the top level exactly once.
    let mut seen = std::collections::HashSet::new();
    let mut stack = t.top.clone();
    while let Some(id) = stack.pop() {
        assert!(seen.insert(id));
        let (_, n) = t.nodes.iter().find(|(i, _)| *i == id).expect("listed");
        stack.extend(n.children().iter().copied());
    }
    assert_eq!(seen.len(), t.nodes.len());
    assert!(t.focus.is_none() || seen.contains(&t.focus.unwrap()));
}

#[test]
fn actions_click_focus_and_set_value() {
    let mut s = shell();
    let t = s.accessibility_tree();
    let (first, _) = find(&t.nodes, Role::Tab, "First page").unwrap().clone();
    assert!(s.accessibility_action(first, Action::Click, None));
    assert_eq!(s.active_tab(), 0);
    let t = s.accessibility_tree();
    let (reload, _) = find(&t.nodes, Role::Button, "Reload").unwrap().clone();
    s.accessibility_action(reload, Action::Click, None);
    assert!(s.take_commands().contains(&ShellCommand::Reload));
    let (omnibox, _) = find(&t.nodes, Role::EditableComboBox, "Address and search bar")
        .unwrap()
        .clone();
    s.accessibility_action(omnibox, Action::Focus, None);
    s.accessibility_action(
        omnibox,
        Action::SetValue,
        Some(&ActionData::Value("example.org".into())),
    );
    let t = s.accessibility_tree();
    assert_eq!(t.focus, Some(omnibox));
    let (_, n) = find(&t.nodes, Role::EditableComboBox, "Address and search bar").unwrap();
    assert_eq!(n.value(), Some("example.org"));
    assert!(!s.accessibility_action(NodeId(42), Action::Click, None));
}

#[test]
fn tab_and_f6_reach_every_pane() {
    let mut s = shell();
    // F6 from the page: the omnibox, the tab strip, the page again.
    key(&mut s, NamedKey::F6, false);
    assert_eq!(
        focused_label(&mut s).as_deref(),
        Some("Address and search bar")
    );
    key(&mut s, NamedKey::F6, false);
    assert_eq!(focused_label(&mut s).as_deref(), Some("Second page"));
    key(&mut s, NamedKey::F6, false);
    assert_eq!(focused_label(&mut s), None, "page");
    key(&mut s, NamedKey::F6, true);
    assert_eq!(focused_label(&mut s).as_deref(), Some("Second page"));
    // Arrow keys move between tabs; Enter activates.
    key(&mut s, NamedKey::ArrowLeft, false);
    assert_eq!(focused_label(&mut s).as_deref(), Some("First page"));
    key(&mut s, NamedKey::Enter, false);
    assert_eq!(s.active_tab(), 0);
    assert_eq!(focused_label(&mut s).as_deref(), Some("First page"));
    // Tab walks the strip, the window controls and the toolbar, then the page.
    let mut seen = Vec::new();
    for _ in 0..12 {
        key(&mut s, NamedKey::Tab, false);
        match focused_label(&mut s) {
            Some(l) => seen.push(l),
            None => break,
        }
    }
    for l in ["New tab", "Minimize", "Reload", "Address and search bar"] {
        assert!(seen.iter().any(|x| x == l), "{l} in {seen:?}");
    }
    assert!(!seen.iter().any(|x| x == "Close tab"), "{seen:?}");
    assert_eq!(focused_label(&mut s), None, "Tab past the toolbar: page");
    // Shift+Tab from the omnibox goes back to Reload.
    key(&mut s, NamedKey::F6, false);
    assert_eq!(
        focused_label(&mut s).as_deref(),
        Some("Address and search bar")
    );
    key(&mut s, NamedKey::Tab, true);
    assert_eq!(focused_label(&mut s).as_deref(), Some("Reload"));
}

#[test]
fn keyboard_opened_menu_gets_focus_and_returns_it() {
    let mut s = shell();
    key(&mut s, NamedKey::F6, false);
    // To the menu button: the last toolbar stop.
    for _ in 0..6 {
        key(&mut s, NamedKey::Tab, false);
        if focused_label(&mut s).as_deref() == Some("Customize and control rustOmium") {
            break;
        }
    }
    assert_eq!(
        focused_label(&mut s).as_deref(),
        Some("Customize and control rustOmium")
    );
    key(&mut s, NamedKey::Enter, false);
    assert!(s.menu_open());
    assert_eq!(focused_label(&mut s).as_deref(), Some("New tab"));
    key(&mut s, NamedKey::ArrowDown, false);
    assert_eq!(focused_label(&mut s).as_deref(), Some("New window"));
    key(&mut s, NamedKey::Escape, false);
    assert!(!s.menu_open());
    assert_eq!(
        focused_label(&mut s).as_deref(),
        Some("Customize and control rustOmium")
    );
}
