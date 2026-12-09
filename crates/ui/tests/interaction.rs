//! Layout, hit-testing, focus and shell interaction tests (no window needed).

use rustomium_gfx::{Point, Size};
use rustomium_text::FontContext;
use rustomium_ui::icons::Icon;
use rustomium_ui::widgets::{Button, Label, Panel, TextField};
use rustomium_ui::{
    ActionKind, Align, BrowserShell, InputEvent, Key, KeyEvent, Length, Modifiers, NamedKey,
    PointerButton, ShellCommand, ShellOptions, Style, Theme, Ui, WindowRegion,
};

fn ui() -> Ui {
    let mut ui = Ui::new(Theme::light(), FontContext::bundled_only());
    ui.set_size(Size::new(400.0, 300.0));
    ui
}

fn shell(custom_frame: bool) -> BrowserShell {
    let mut shell = BrowserShell::new(ShellOptions {
        theme: Theme::light(),
        custom_frame,
        fonts: FontContext::bundled_only(),
    });
    shell.set_size(Size::new(1280.0, 800.0));
    shell
}

fn click(shell: &mut BrowserShell, p: Point) {
    shell.handle_input(&InputEvent::PointerMove(p));
    shell.handle_input(&InputEvent::PointerDown {
        pos: p,
        button: PointerButton::Primary,
    });
    shell.handle_input(&InputEvent::PointerUp {
        pos: p,
        button: PointerButton::Primary,
    });
}

fn type_text(shell: &mut BrowserShell, text: &str) {
    for c in text.chars() {
        shell.handle_input(&InputEvent::Key(KeyEvent::character(
            &c.to_string(),
            Modifiers::default(),
        )));
    }
}

fn key(shell: &mut BrowserShell, k: NamedKey, mods: Modifiers) {
    shell.handle_input(&InputEvent::Key(KeyEvent::named(k, mods)));
}

const CTRL: Modifiers = Modifiers {
    shift: false,
    ctrl: true,
    alt: false,
    meta: false,
};

fn command() -> Modifiers {
    if cfg!(target_os = "macos") {
        Modifiers {
            meta: true,
            ..Modifiers::default()
        }
    } else {
        CTRL
    }
}

fn omnibox_text(shell: &mut BrowserShell) -> String {
    let id = shell.omnibox();
    shell
        .ui()
        .widget::<TextField>(id)
        .expect("omnibox")
        .text()
        .to_owned()
}

#[test]
fn row_layout_fixed_flex_and_fit() {
    let mut ui = ui();
    let root = ui.root();
    let row = ui.add(
        root,
        Panel::new(),
        Style::row()
            .height(Length::Fixed(40.0))
            .padding(rustomium_gfx::Insets::uniform(5.0))
            .gap(10.0),
    );
    let a = ui.add(row, Panel::new(), Style::fixed(50.0, 20.0));
    let b = ui.add(
        row,
        Panel::new(),
        Style::default()
            .width(Length::Flex(1.0))
            .height(Length::Flex(1.0)),
    );
    let c = ui.add(
        row,
        Panel::new(),
        Style::default()
            .width(Length::Flex(3.0))
            .height(Length::Fixed(10.0))
            .align_self(Align::End),
    );
    let ra = ui.rect(a);
    let rb = ui.rect(b);
    let rc = ui.rect(c);
    assert_eq!((ra.x0, ra.width()), (5.0, 50.0));
    // Centred on the cross axis by default: (30 - 20) / 2 + 5.
    assert_eq!(ra.y0, 10.0);
    // 400 - 10 padding - 50 - 20 gaps = 320, split 1:3.
    assert!((rb.width() - 80.0).abs() < 0.01 && (rc.width() - 240.0).abs() < 0.01);
    assert_eq!(rb.x0, 65.0);
    assert_eq!(rb.height(), 30.0);
    assert_eq!(rc.y1, 35.0);
}

#[test]
fn flex_respects_max_and_gives_rest_to_others() {
    let mut ui = ui();
    let root = ui.root();
    let row = ui.add(root, Panel::new(), Style::row().height(Length::Fixed(30.0)));
    let a = ui.add(row, Panel::new(), Style::row().main_range(0.0, 100.0));
    let b = ui.add(row, Panel::new(), Style::row().main_range(0.0, 100.0));
    let rest = ui.add(
        row,
        Panel::new(),
        Style::default().width(Length::Flex(0.001)),
    );
    assert_eq!(ui.rect(a).width(), 100.0);
    assert_eq!(ui.rect(b).width(), 100.0);
    assert!((ui.rect(rest).width() - 200.0).abs() < 0.01);
}

#[test]
fn fit_size_measures_text() {
    let mut ui = ui();
    let root = ui.root();
    let row = ui.add(root, Panel::new(), Style::row().height(Length::Fit));
    let label = ui.add(row, Label::new("Hello"), Style::default());
    let r = ui.rect(label);
    assert!(r.width() > 20.0 && r.width() < 60.0, "{r:?}");
    assert!(r.height() > 10.0 && r.height() < 25.0);
}

#[test]
fn hit_testing_and_hover_state() {
    let mut ui = ui();
    let root = ui.root();
    let row = ui.add(root, Panel::new(), Style::row().height(Length::Fixed(40.0)));
    let button = ui.add(row, Button::new(Icon::Plus), Style::fixed(30.0, 30.0));
    let r = ui.rect(button);
    assert_eq!(ui.hit_test(r.center()), Some(button));
    assert_eq!(ui.hit_test(Point::new(200.0, 200.0)), None);
    ui.handle(&InputEvent::PointerMove(r.center()));
    assert_eq!(ui.hovered(), Some(button));
    ui.handle(&InputEvent::PointerLeave);
    assert_eq!(ui.hovered(), None);
}

#[test]
fn click_requires_press_and_release_on_same_widget() {
    let mut ui = ui();
    let root = ui.root();
    let row = ui.add(root, Panel::new(), Style::row().height(Length::Fixed(40.0)));
    let a = ui.add(row, Button::new(Icon::Plus), Style::fixed(30.0, 30.0));
    let b = ui.add(row, Button::new(Icon::Close), Style::fixed(30.0, 30.0));
    let (ca, cb) = (ui.rect(a).center(), ui.rect(b).center());
    ui.handle(&InputEvent::PointerDown {
        pos: ca,
        button: PointerButton::Primary,
    });
    ui.handle(&InputEvent::PointerUp {
        pos: cb,
        button: PointerButton::Primary,
    });
    assert!(ui.take_actions().is_empty());
    ui.handle(&InputEvent::PointerDown {
        pos: cb,
        button: PointerButton::Primary,
    });
    ui.handle(&InputEvent::PointerUp {
        pos: cb,
        button: PointerButton::Primary,
    });
    let actions = ui.take_actions();
    assert_eq!(actions.len(), 1);
    assert_eq!(
        (actions[0].source, &actions[0].kind),
        (b, &ActionKind::Click)
    );
}

#[test]
fn keyboard_focus_traversal() {
    let mut ui = ui();
    let root = ui.root();
    let a = ui.add(root, TextField::new(), Style::fixed(100.0, 30.0));
    let b = ui.add(root, TextField::new(), Style::fixed(100.0, 30.0));
    let tab = |ui: &mut Ui, shift: bool| {
        ui.handle(&InputEvent::Key(KeyEvent::named(
            NamedKey::Tab,
            Modifiers {
                shift,
                ..Modifiers::default()
            },
        )))
    };
    tab(&mut ui, false);
    assert_eq!(ui.focused(), Some(a));
    tab(&mut ui, false);
    assert_eq!(ui.focused(), Some(b));
    tab(&mut ui, false);
    assert_eq!(ui.focused(), Some(a));
    tab(&mut ui, true);
    assert_eq!(ui.focused(), Some(b));
    // Removing the focused widget clears focus.
    ui.remove(b);
    assert_eq!(ui.focused(), None);
    assert!(!ui.contains(b));
}

#[test]
fn text_field_editing() {
    let mut ui = ui();
    let root = ui.root();
    let id = ui.add(root, TextField::new(), Style::fixed(300.0, 30.0));
    ui.focus(id);
    let send = |ui: &mut Ui, e: KeyEvent| ui.handle(&InputEvent::Key(e));
    for c in ["h", "e", "l", "l", "o", " ", "w", "o", "r", "l", "d"] {
        send(&mut ui, KeyEvent::character(c, Modifiers::default()));
    }
    let field = |ui: &Ui| ui.widget::<TextField>(id).expect("field").clone();
    assert_eq!(field(&ui).text(), "hello world");
    send(
        &mut ui,
        KeyEvent::named(NamedKey::Backspace, Modifiers::default()),
    );
    assert_eq!(field(&ui).text(), "hello worl");
    let word = Modifiers {
        ctrl: !cfg!(target_os = "macos"),
        alt: cfg!(target_os = "macos"),
        ..Modifiers::default()
    };
    send(&mut ui, KeyEvent::named(NamedKey::ArrowLeft, word));
    assert_eq!(field(&ui).caret(), 6);
    send(&mut ui, KeyEvent::named(NamedKey::Backspace, word));
    assert_eq!(field(&ui).text(), "worl");
    send(
        &mut ui,
        KeyEvent::named(
            NamedKey::End,
            Modifiers {
                shift: true,
                ..Modifiers::default()
            },
        ),
    );
    assert_eq!(field(&ui).selection(), 0..4);
    send(&mut ui, KeyEvent::character("X", Modifiers::default()));
    assert_eq!(field(&ui).text(), "X");
    // Combining sequences are deleted as one grapheme.
    ui.handle(&InputEvent::Text("e\u{301}".into()));
    send(
        &mut ui,
        KeyEvent::named(NamedKey::Backspace, Modifiers::default()),
    );
    assert_eq!(field(&ui).text(), "X");
    send(
        &mut ui,
        KeyEvent::named(NamedKey::Enter, Modifiers::default()),
    );
    let actions = ui.take_actions();
    assert!(
        actions
            .iter()
            .any(|a| a.kind == ActionKind::Submit("X".into()))
    );
}

#[test]
fn text_field_pointer_selection() {
    let mut ui = ui();
    let root = ui.root();
    let id = ui.add(root, TextField::new(), Style::fixed(300.0, 30.0));
    ui.widget_mut::<TextField>(id)
        .expect("field")
        .set_text("alpha beta");
    let r = ui.rect(id);
    let p = Point::new(r.x0 + 200.0, r.center().y);
    // First click focuses and selects all.
    ui.handle(&InputEvent::PointerDown {
        pos: p,
        button: PointerButton::Primary,
    });
    ui.handle(&InputEvent::PointerUp {
        pos: p,
        button: PointerButton::Primary,
    });
    assert_eq!(ui.focused(), Some(id));
    assert_eq!(
        ui.widget::<TextField>(id).expect("field").selection(),
        0..10
    );
    // Next click places the caret at the end (clicked past the text).
    ui.set_time(10.0);
    ui.handle(&InputEvent::PointerDown {
        pos: p,
        button: PointerButton::Primary,
    });
    ui.handle(&InputEvent::PointerUp {
        pos: p,
        button: PointerButton::Primary,
    });
    assert_eq!(ui.widget::<TextField>(id).expect("field").caret(), 10);
    // Double click selects a word.
    let start = Point::new(r.x0 + 18.0, r.center().y);
    ui.set_time(20.0);
    ui.handle(&InputEvent::PointerDown {
        pos: start,
        button: PointerButton::Primary,
    });
    ui.handle(&InputEvent::PointerUp {
        pos: start,
        button: PointerButton::Primary,
    });
    ui.set_time(20.1);
    ui.handle(&InputEvent::PointerDown {
        pos: start,
        button: PointerButton::Primary,
    });
    ui.handle(&InputEvent::PointerUp {
        pos: start,
        button: PointerButton::Primary,
    });
    assert_eq!(ui.widget::<TextField>(id).expect("field").selection(), 0..5);
}

#[test]
fn shell_new_tab_and_navigation() {
    let mut s = shell(true);
    assert_eq!(s.tabs().len(), 2);
    let plus = s.new_tab_button();
    let center = s.ui().rect(plus).center();
    click(&mut s, center);
    assert_eq!(s.tabs().len(), 3);
    assert_eq!(s.active_tab(), 2);
    let omnibox = s.omnibox();
    assert_eq!(s.ui().focused(), Some(omnibox));
    type_text(&mut s, "example.com");
    assert_eq!(omnibox_text(&mut s), "example.com");
    key(&mut s, NamedKey::Enter, Modifiers::default());
    assert_eq!(
        s.take_commands(),
        vec![ShellCommand::Navigate("example.com".into())]
    );
    assert_eq!(s.tabs()[2].title, "example.com");
    assert_eq!(s.ui().focused(), None);
}

#[test]
fn shell_tab_switching_and_closing() {
    let mut s = shell(true);
    let (tab1, close1) = s.tab_widgets(1).expect("tab 1");
    let r = s.ui().rect(tab1);
    click(&mut s, Point::new(r.x0 + 40.0, r.center().y));
    assert_eq!(s.active_tab(), 1);
    assert_eq!(omnibox_text(&mut s), "");
    let (_, close1b) = s.tab_widgets(1).expect("tab 1");
    assert_ne!(close1, close1b, "tabs are rebuilt on activation");
    let c = s.ui().rect(close1b).center();
    click(&mut s, c);
    assert_eq!(s.tabs().len(), 1);
    assert_eq!(s.active_tab(), 0);
    assert_eq!(omnibox_text(&mut s), "rustomium://welcome");
    // Closing the last tab closes the window.
    let (_, close0) = s.tab_widgets(0).expect("tab 0");
    let c = s.ui().rect(close0).center();
    click(&mut s, c);
    assert_eq!(s.take_commands(), vec![ShellCommand::Close]);
}

#[test]
fn shell_keyboard_shortcuts() {
    let mut s = shell(true);
    s.handle_input(&InputEvent::Key(KeyEvent::character("t", command())));
    assert_eq!((s.tabs().len(), s.active_tab()), (3, 2));
    s.handle_input(&InputEvent::Key(KeyEvent::named(NamedKey::Tab, command())));
    assert_eq!(s.active_tab(), 0);
    s.handle_input(&InputEvent::Key(KeyEvent::character("2", command())));
    assert_eq!(s.active_tab(), 1);
    s.handle_input(&InputEvent::Key(KeyEvent::character("9", command())));
    assert_eq!(s.active_tab(), 2);
    s.handle_input(&InputEvent::Key(KeyEvent::character("w", command())));
    assert_eq!(s.tabs().len(), 2);
    s.handle_input(&InputEvent::Key(KeyEvent::character("l", command())));
    let omnibox = s.omnibox();
    assert_eq!(s.ui().focused(), Some(omnibox));
    s.handle_input(&InputEvent::Key(KeyEvent {
        key: Key::Named(NamedKey::F5),
        mods: Modifiers::default(),
        text: None,
        repeat: false,
    }));
    assert_eq!(s.take_commands(), vec![ShellCommand::Reload]);
}

#[test]
fn tabs_shrink_when_crowded() {
    let mut s = shell(true);
    let (t0, _) = s.tab_widgets(0).expect("tab");
    assert_eq!(s.ui().rect(t0).width(), 240.0);
    for _ in 0..10 {
        s.add_tab();
    }
    let (t0, _) = s.tab_widgets(0).expect("tab");
    let w = s.ui().rect(t0).width();
    assert!((52.0..120.0).contains(&w), "tab width {w}");
}

#[test]
fn window_regions_for_custom_frame() {
    let mut s = shell(true);
    // Empty strip area right of the "+" button is draggable.
    assert_eq!(
        s.window_region(Point::new(800.0, 20.0)),
        WindowRegion::Caption
    );
    // Tabs and window controls are client area.
    assert_eq!(
        s.window_region(Point::new(100.0, 25.0)),
        WindowRegion::Client
    );
    assert_eq!(
        s.window_region(Point::new(1260.0, 15.0)),
        WindowRegion::Client
    );
    // Edges resize.
    assert!(matches!(
        s.window_region(Point::new(1.0, 400.0)),
        WindowRegion::Resize(_)
    ));
    assert!(matches!(
        s.window_region(Point::new(1279.0, 799.0)),
        WindowRegion::Resize(_)
    ));
    // Pressing in the caption starts a window drag; a double click maximizes.
    s.handle_input(&InputEvent::PointerDown {
        pos: Point::new(800.0, 20.0),
        button: PointerButton::Primary,
    });
    assert_eq!(s.take_commands(), vec![ShellCommand::DragWindow]);
    s.handle_input(&InputEvent::PointerDown {
        pos: Point::new(800.0, 20.0),
        button: PointerButton::Primary,
    });
    assert_eq!(s.take_commands(), vec![ShellCommand::ToggleMaximize]);
    // Maximized windows have no resize borders.
    s.set_maximized(true);
    assert_eq!(
        s.window_region(Point::new(1.0, 400.0)),
        WindowRegion::Client
    );
    // Window control buttons.
    click(&mut s, Point::new(1280.0 - 23.0, 15.0));
    assert_eq!(s.take_commands(), vec![ShellCommand::Close]);
    click(&mut s, Point::new(1280.0 - 46.0 * 2.5, 15.0));
    assert_eq!(s.take_commands(), vec![ShellCommand::Minimize]);
}

#[test]
fn native_frame_has_no_caption_or_controls() {
    let mut s = shell(false);
    assert_eq!(
        s.window_region(Point::new(800.0, 20.0)),
        WindowRegion::Client
    );
    assert_eq!(
        s.window_region(Point::new(1.0, 400.0)),
        WindowRegion::Client
    );
    assert_eq!(s.ui().hit_test(Point::new(1260.0, 15.0)), None);
}

#[test]
fn paint_is_balanced_and_nonempty() {
    let mut s = shell(true);
    let list = s.paint();
    assert!(list.len() > 20);
    assert_eq!(list.depth(), 0);
    assert!(!s.needs_redraw());
}

#[test]
fn unchanged_chrome_state_does_not_repaint() {
    // The browser sets it whenever a renderer message arrives (an idle
    // page answering pings): only a change repaints.
    let mut s = shell(true);
    s.paint();
    s.set_bookmarked(false);
    s.set_navigation_state(false, false);
    s.set_popups_blocked(false);
    s.show_page_prompt(None);
    assert!(!s.needs_redraw());
    s.set_bookmarked(true);
    assert!(s.needs_redraw());
    s.paint();
    s.set_bookmarked(true);
    assert!(!s.needs_redraw());
}

/// Opening a URL as the omnibox does (automation's `open`) leaves the
/// focus on the page: a window opened without a URL focuses the omnibox,
/// and End must then scroll the page, not move the omnibox caret.
#[test]
fn open_in_active_tab_gives_scrolling_keys_to_the_page() {
    use rustomium_gfx::{Color, DisplayList, Vec2};
    use rustomium_ui::{PageView, TabInfo};
    use std::sync::Arc;

    let mut s = shell(true);
    s.set_tabs(vec![TabInfo::new_tab()], 0);
    let id = s.tabs()[0].id;
    s.focus_omnibox();
    s.take_commands();
    s.open_in_active_tab("https://example.com/");
    assert_eq!(
        s.take_commands(),
        vec![ShellCommand::Navigate("https://example.com/".into())]
    );
    s.set_page(
        id,
        Some(PageView {
            list: Arc::new(DisplayList::new()),
            document_size: Size::new(1280.0, 5000.0),
            background: Color::WHITE,
            scroll_regions: Vec::new(),
            scrollers: Vec::new(),
            scroll_seq: 0,
        }),
    );
    let content = s.content_rect();
    key(&mut s, NamedKey::End, Modifiers::default());
    s.set_time(10.0);
    assert_eq!(s.page_scroll(id), Vec2::new(0.0, 5000.0 - content.height()));
}

#[test]
fn content_scrolling_and_clicks() {
    use rustomium_gfx::{Color, DisplayList, Vec2};
    use rustomium_ui::{PageView, TabInfo};
    use std::sync::Arc;

    let mut s = shell(true);
    s.set_tabs(vec![TabInfo::with_url("Page", "https://example.com/")], 0);
    let id = s.tabs()[0].id;
    s.set_page(
        id,
        Some(PageView {
            list: Arc::new(DisplayList::new()),
            document_size: Size::new(1280.0, 5000.0),
            background: Color::WHITE,
            scroll_regions: Vec::new(),
            scrollers: Vec::new(),
            scroll_seq: 0,
        }),
    );
    let content = s.content_rect();
    let inside = Point::new(content.x0 + 300.0, content.y0 + 200.0);
    // Precise (touchpad) wheel deltas apply immediately.
    s.handle_input(&InputEvent::Wheel {
        pos: inside,
        delta: Vec2::new(0.0, 250.0),
        precise: true,
    });
    assert_eq!(s.page_scroll(id).y, 250.0);
    // Wheel outside the content does nothing.
    s.handle_input(&InputEvent::Wheel {
        pos: Point::new(10.0, 10.0),
        delta: Vec2::new(0.0, 250.0),
        precise: true,
    });
    assert_eq!(s.page_scroll(id).y, 250.0);
    // End scrolls to the bottom (animated; jump the clock past it).
    key(&mut s, NamedKey::End, Modifiers::default());
    s.set_time(10.0);
    assert_eq!(s.page_scroll(id).y, 5000.0 - content.height());
    key(&mut s, NamedKey::Home, Modifiers::default());
    s.set_time(20.0);
    assert_eq!(s.page_scroll(id).y, 0.0);
    // Scrolling keys go to the omnibox while it is focused.
    s.focus_omnibox();
    key(&mut s, NamedKey::End, Modifiers::default());
    s.set_time(30.0);
    assert_eq!(s.page_scroll(id).y, 0.0);
    // A click on the page reports document coordinates.
    s.take_commands();
    s.scroll_page_to(id, Vec2::new(0.0, 100.0), false);
    click(&mut s, inside);
    let cmds = s.take_commands();
    assert!(
        cmds.contains(&ShellCommand::ContentClick {
            pos: Point::new(300.0, 300.0),
            button: PointerButton::Primary,
            mods: Modifiers::default(),
        }),
        "{cmds:?}"
    );
    assert!(cmds.contains(&ShellCommand::ContentPointer(Some(Point::new(
        300.0, 300.0
    )))));
    // Hovering a link shows the hand cursor and a status bubble.
    s.set_link_status(id, Some("https://example.com/x".into()));
    assert_eq!(s.cursor(), rustomium_ui::CursorKind::Pointer);
    // Loading turns reload into stop.
    s.set_tab_loading(id, true);
    assert!(s.next_frame().is_some());
}

#[test]
fn wheel_over_overflow_scrollers_is_composited() {
    use rustomium_gfx::{
        Color, DisplayList, MainThreadReasons, Overscroll, Rect, ScrollNode, Shape, Vec2,
    };
    use rustomium_ui::{PageView, ShellCommand, TabInfo};
    use std::sync::Arc;

    let mut s = shell(true);
    s.set_tabs(vec![TabInfo::with_url("Page", "https://example.com/")], 0);
    let id = s.tabs()[0].id;
    // Two scrollers: #1 at 0,0..300,300 (300 px to scroll), and #2 at
    // 400,0..700,300, left to the renderer's main thread.
    let mut list = DisplayList::new();
    for (sid, x) in [(1u64, 0.0f32), (2, 400.0)] {
        list.push_clip(Shape::Rect(Rect::new(x, 0.0, x + 300.0, 300.0)));
        list.push_scroller(sid, Vec2::ZERO);
        list.fill_rect(Rect::new(x, 0.0, x + 300.0, 600.0), Color::rgb(0, 0, 255));
        list.pop();
        list.pop();
    }
    let node = |sid: u64, reasons: MainThreadReasons| ScrollNode {
        id: sid,
        parent: None,
        max: Vec2::new(0.0, 300.0),
        offset: Vec2::ZERO,
        port: Size::new(300.0, 300.0),
        user: (true, true),
        overscroll: (Overscroll::Auto, Overscroll::Auto),
        main_thread: reasons,
        scrollbar: Default::default(),
    };
    s.set_page(
        id,
        Some(PageView {
            list: Arc::new(list),
            document_size: Size::new(1280.0, 5000.0),
            background: Color::WHITE,
            scroll_regions: Vec::new(),
            scrollers: vec![
                node(1, MainThreadReasons::NONE),
                node(2, MainThreadReasons::BLOCKING_WHEEL_LISTENER),
            ],
            scroll_seq: 0,
        }),
    );
    let content = s.content_rect();
    let wheel = |s: &mut rustomium_ui::BrowserShell, x: f32, dy: f32| {
        s.take_commands();
        s.handle_input(&InputEvent::Wheel {
            pos: Point::new(content.x0 + x, content.y0 + 100.0),
            delta: Vec2::new(0.0, dy),
            precise: true,
        });
        s.take_commands().into_iter().find_map(|c| match c {
            ShellCommand::ContentWheel { scrolled, .. } => Some(scrolled),
            _ => None,
        })
    };
    // Over #1: it scrolls, not the page; the renderer gets the offset.
    assert_eq!(wheel(&mut s, 100.0, 200.0), Some(true));
    assert_eq!(s.page_scroll(id).y, 0.0);
    let (seq, offsets) = s.take_scroller_updates(id).expect("an update");
    assert_eq!((seq, offsets), (1, vec![(1, Vec2::new(0.0, 200.0))]));
    assert_eq!(s.take_scroller_updates(id), None);
    // At its end, within the same gesture, nothing chains (latching).
    assert_eq!(wheel(&mut s, 100.0, 200.0), Some(true));
    assert_eq!(s.page_scroll(id).y, 0.0);
    assert_eq!(wheel(&mut s, 100.0, 200.0), Some(true));
    assert_eq!(s.page_scroll(id).y, 0.0);
    // A new gesture: the page scrolls (scroll chaining).
    s.set_time(1.0);
    assert_eq!(wheel(&mut s, 100.0, 200.0), Some(true));
    assert_eq!(s.page_scroll(id).y, 200.0);
    s.scroll_page_to(id, Vec2::ZERO, false);
    // Over #2 the renderer decides: nothing scrolls here.
    s.set_time(2.0);
    assert_eq!(wheel(&mut s, 500.0, 200.0), Some(false));
    assert_eq!(s.page_scroll(id).y, 0.0);
    // The next update carries its end offset.
    assert_eq!(
        s.take_scroller_updates(id),
        Some((2, vec![(1, Vec2::new(0.0, 300.0))]))
    );
    let list = s.paint();
    assert_eq!(list.depth(), 0);
}

#[test]
fn find_bar_commands() {
    let mut s = shell(true);
    let tab = s.tabs()[0].id;
    let (field, count) = s.find_widgets();
    assert!(!s.find_open());
    s.handle_input(&InputEvent::Key(KeyEvent::character("f", command())));
    assert!(s.find_open());
    assert_eq!(s.ui().focused(), Some(field));
    s.take_commands();
    // Typing searches (and does not reach the page).
    type_text(&mut s, "ab");
    let cmds = s.take_commands();
    assert_eq!(
        cmds,
        vec![
            ShellCommand::Find {
                tab,
                query: "a".into(),
                forward: true,
                next: false
            },
            ShellCommand::Find {
                tab,
                query: "ab".into(),
                forward: true,
                next: false
            },
        ]
    );
    s.set_find_result(tab, 10, 3);
    assert_eq!(s.ui().widget::<Label>(count).expect("count").text(), "3/10");
    key(&mut s, NamedKey::Enter, Modifiers::default());
    let shift = Modifiers {
        shift: true,
        ..Modifiers::default()
    };
    key(&mut s, NamedKey::Enter, shift);
    key(&mut s, NamedKey::F3, shift);
    let step = |forward| ShellCommand::Find {
        tab,
        query: "ab".into(),
        forward,
        next: true,
    };
    assert_eq!(
        s.take_commands(),
        vec![step(true), step(false), step(false)]
    );
    // Escape closes and clears the highlights.
    key(&mut s, NamedKey::Escape, Modifiers::default());
    assert!(!s.find_open());
    assert_eq!(s.take_commands(), vec![ShellCommand::StopFind { tab }]);
    assert_eq!(s.ui().focused(), None);
    // Reopening searches the old query again, with its text selected.
    s.handle_input(&InputEvent::Key(KeyEvent::character("f", command())));
    assert_eq!(
        s.take_commands(),
        vec![ShellCommand::Find {
            tab,
            query: "ab".into(),
            forward: true,
            next: false
        }]
    );
    let sel = s
        .ui()
        .widget::<TextField>(field)
        .expect("field")
        .selection();
    assert_eq!(sel, 0..2);
    // Switching tabs closes the bar.
    s.activate_tab(1);
    assert!(!s.find_open());
    assert_eq!(s.take_commands(), vec![ShellCommand::StopFind { tab }]);
}

#[test]
fn shell_tab_speaker_mutes() {
    use rustomium_ui::TabAudio;
    let mut s = shell(true);
    let id = s.tabs()[0].id;
    assert_eq!(s.tab_audio_rect(0), None);
    s.set_tab_audio(id, TabAudio::Audible);
    assert_eq!(s.tab_audio(id), TabAudio::Audible);
    let r = s.tab_audio_rect(0).expect("speaker shown");
    let _ = s.take_commands();
    click(&mut s, r.center());
    assert_eq!(
        s.take_commands(),
        vec![ShellCommand::ToggleTabMute { tab: id }]
    );
    s.set_tab_audio(id, TabAudio::Muted);
    assert!(s.tab_audio_rect(0).is_some());
    s.set_tab_audio(id, TabAudio::None);
    assert_eq!(s.tab_audio_rect(0), None);
}

#[test]
fn developer_tools_shortcuts_and_panel_windows() {
    use rustomium_ui::MenuCommand;
    let ctrl_shift = Modifiers {
        ctrl: true,
        shift: true,
        ..Modifiers::default()
    };
    let devtools = |shell: &mut BrowserShell| {
        shell
            .take_commands()
            .iter()
            .filter(|c| matches!(c, ShellCommand::Menu(MenuCommand::DevTools)))
            .count()
    };
    let mut s = shell(true);
    key(&mut s, NamedKey::F12, Modifiers::default());
    assert_eq!(devtools(&mut s), 1);
    for c in ["I", "j"] {
        s.handle_input(&InputEvent::Key(KeyEvent::character(c, ctrl_shift)));
        assert_eq!(devtools(&mut s), 1, "Ctrl+Shift+{c}");
    }
    // A held key opens them once.
    let mut held = KeyEvent::named(NamedKey::F12, Modifiers::default());
    held.repeat = true;
    s.handle_input(&InputEvent::Key(held));
    assert_eq!(devtools(&mut s), 0);
    assert!(s.content_rect().y0 > 40.0);

    // A panel window: the page fills it and gets the browser's shortcuts.
    let mut p = shell(true);
    p.set_panel();
    assert!(p.is_panel() && !p.custom_frame());
    let r = p.content_rect();
    assert_eq!((r.x0, r.y0), (0.0, 0.0));
    assert_eq!(r.height(), 800.0);
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    let tabs = p.tabs().len();
    p.handle_input(&InputEvent::Key(KeyEvent::character("t", ctrl)));
    let commands = p.take_commands();
    assert!(
        commands
            .iter()
            .any(|c| matches!(c, ShellCommand::ContentKey { down: true, .. })),
        "{commands:?}"
    );
    assert_eq!(p.tabs().len(), tabs);
    key(&mut p, NamedKey::F12, Modifiers::default());
    assert_eq!(devtools(&mut p), 1);
    p.handle_input(&InputEvent::Key(KeyEvent::character("w", ctrl)));
    assert!(p.take_commands().contains(&ShellCommand::Close));
}

#[test]
fn private_window_shortcut_and_look() {
    use rustomium_ui::MenuCommand;
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    let ctrl_shift = Modifiers {
        shift: true,
        ..ctrl
    };
    let mut s = shell(true);
    let _ = s.take_commands();
    s.handle_input(&InputEvent::Key(KeyEvent::character("N", ctrl_shift)));
    assert_eq!(
        s.take_commands(),
        vec![ShellCommand::Menu(MenuCommand::NewPrivateWindow)]
    );
    s.handle_input(&InputEvent::Key(KeyEvent::character("n", ctrl)));
    assert_eq!(s.take_commands(), vec![ShellCommand::NewWindow]);
    // A private window: its own theme, whatever the normal one is.
    let normal = s.background();
    assert!(!s.is_private());
    s.set_private();
    s.set_private();
    assert!(s.is_private());
    assert_ne!(s.background(), normal);
    assert_eq!(s.ui().theme(), &Theme::private());
    let _ = s.paint();
}

#[test]
fn the_star_is_clicked_once_and_only_on_the_star() {
    let mut s = shell(true);
    s.paint();
    let omnibox = s.omnibox();
    let r = s.ui().rect(omnibox);
    // One press on the star: one request (it used to come twice, on the
    // press and on the release, which added and removed the bookmark).
    click(&mut s, Point::new(r.x1 - 16.0, r.center().y));
    let stars = |cmds: Vec<ShellCommand>| {
        cmds.iter()
            .filter(|c| **c == ShellCommand::ToggleBookmark)
            .count()
    };
    assert_eq!(stars(s.take_commands()), 1);
    // A click into the text is no star click.
    click(&mut s, Point::new(r.x0 + 120.0, r.center().y));
    assert_eq!(stars(s.take_commands()), 0);
}

/// A shell showing a page with one `overflow` scroller (id 1) at document
/// 0,0..300,300 with 300 px to scroll vertically.
fn scroller_page() -> (BrowserShell, u64) {
    use rustomium_gfx::{
        Color, DisplayList, MainThreadReasons, Overscroll, Rect, ScrollNode, Shape, Vec2,
    };
    use rustomium_ui::{PageView, TabInfo};
    use std::sync::Arc;
    let mut s = shell(true);
    s.set_tabs(vec![TabInfo::with_url("Page", "https://example.com/")], 0);
    let id = s.tabs()[0].id;
    let mut list = DisplayList::new();
    list.push_clip(Shape::Rect(Rect::new(0.0, 0.0, 300.0, 300.0)));
    list.push_scroller(1, Vec2::ZERO);
    list.fill_rect(Rect::new(0.0, 0.0, 300.0, 600.0), Color::rgb(0, 0, 255));
    list.pop();
    list.pop();
    s.set_page(
        id,
        Some(PageView {
            list: Arc::new(list),
            document_size: Size::new(1280.0, 5000.0),
            background: Color::WHITE,
            scroll_regions: Vec::new(),
            scrollers: vec![ScrollNode {
                id: 1,
                parent: None,
                max: Vec2::new(0.0, 300.0),
                offset: Vec2::ZERO,
                port: Size::new(300.0, 300.0),
                user: (true, true),
                overscroll: (Overscroll::Auto, Overscroll::Auto),
                main_thread: MainThreadReasons::NONE,
                scrollbar: Default::default(),
            }],
            scroll_seq: 0,
        }),
    );
    let _ = s.paint();
    (s, id)
}

#[test]
fn overflow_scroller_scrollbars_drag_and_page() {
    use rustomium_gfx::Vec2;
    let (mut s, id) = scroller_page();
    let c = s.content_rect();
    let at = |x: f32, y: f32| Point::new(c.x0 + x, c.y0 + y);
    s.take_commands();
    // The thumb (148 px, half the 296 px track) sits at the scroller's
    // right edge: dragging it 74 px (half the free track) scrolls half the
    // range.
    s.handle_input(&InputEvent::PointerMove(at(295.0, 50.0)));
    s.handle_input(&InputEvent::PointerDown {
        pos: at(295.0, 50.0),
        button: PointerButton::Primary,
    });
    s.handle_input(&InputEvent::PointerMove(at(295.0, 124.0)));
    s.handle_input(&InputEvent::PointerUp {
        pos: at(295.0, 124.0),
        button: PointerButton::Primary,
    });
    let (_, offsets) = s.take_scroller_updates(id).expect("dragged");
    assert_eq!(offsets.len(), 1);
    assert!((offsets[0].1.y - 150.0).abs() < 0.5, "{offsets:?}");
    // The page never saw the press; the document did not move.
    assert!(!s.take_commands().iter().any(|c| matches!(
        c,
        ShellCommand::ContentPress { .. } | ShellCommand::ContentClick { .. }
    )),);
    assert_eq!(s.page_scroll(id), Vec2::ZERO);
    // A click on the track below the thumb pages down (to the end).
    let _ = s.paint();
    s.handle_input(&InputEvent::PointerDown {
        pos: at(295.0, 280.0),
        button: PointerButton::Primary,
    });
    s.handle_input(&InputEvent::PointerUp {
        pos: at(295.0, 280.0),
        button: PointerButton::Primary,
    });
    s.set_time(1.0);
    let (_, offsets) = s.take_scroller_updates(id).expect("paged");
    assert_eq!(offsets, vec![(1, Vec2::new(0.0, 300.0))]);
    // Away from the scrollbar a press goes to the page.
    s.take_commands();
    s.handle_input(&InputEvent::PointerDown {
        pos: at(100.0, 50.0),
        button: PointerButton::Primary,
    });
    assert!(
        s.take_commands()
            .iter()
            .any(|c| matches!(c, ShellCommand::ContentPress { .. }))
    );
}

#[test]
fn keys_scroll_the_last_clicked_scroller_then_the_page() {
    use rustomium_gfx::Vec2;
    let (mut s, id) = scroller_page();
    let c = s.content_rect();
    // A click in the scroller makes it the key scroller.
    click(&mut s, Point::new(c.x0 + 100.0, c.y0 + 100.0));
    key(&mut s, NamedKey::ArrowDown, Modifiers::default());
    s.set_time(1.0);
    assert_eq!(
        s.take_scroller_updates(id),
        Some((1, vec![(1, Vec2::new(0.0, 40.0))]))
    );
    key(&mut s, NamedKey::End, Modifiers::default());
    s.set_time(2.0);
    assert_eq!(
        s.take_scroller_updates(id),
        Some((2, vec![(1, Vec2::new(0.0, 300.0))]))
    );
    assert_eq!(s.page_scroll(id), Vec2::ZERO);
    // At its end the document scrolls (chaining).
    key(&mut s, NamedKey::PageDown, Modifiers::default());
    s.set_time(3.0);
    assert!(s.page_scroll(id).y > 0.0);
    assert_eq!(s.take_scroller_updates(id), None);
    // A focused form control keeps its keys.
    s.set_page_takes_keys(id, true);
    key(&mut s, NamedKey::Home, Modifiers::default());
    s.set_time(4.0);
    assert_eq!(s.take_scroller_updates(id), None);
    s.set_page_takes_keys(id, false);
    // The renderer reports a focused element outside any scroller: the
    // document takes the keys.
    s.set_page_key_scroller(id, None);
    key(&mut s, NamedKey::Home, Modifiers::default());
    s.set_time(5.0);
    assert_eq!(s.page_scroll(id), Vec2::ZERO);
    assert_eq!(s.take_scroller_updates(id), None);
    // And back in the scroller.
    s.set_page_key_scroller(id, Some(1));
    key(&mut s, NamedKey::Home, Modifiers::default());
    s.set_time(6.0);
    assert_eq!(
        s.take_scroller_updates(id),
        Some((3, vec![(1, Vec2::ZERO)]))
    );
}

#[test]
fn page_is_drawn_at_whole_device_pixels() {
    // At 1.5x the content area's top (in logical px) falls between device
    // pixels; the page, which snaps its boxes to the device grid, is
    // placed on it, so a box's edges stay crisp (a sticky header and the
    // overflow clip above it share an edge, with no seam between them).
    use rustomium_gfx::{Color, DisplayList, Rect};
    use rustomium_ui::{PageView, ScreenshotOptions, TabInfo, render_shell};
    use std::sync::Arc;

    let mut s = shell(true);
    s.set_tabs(vec![TabInfo::with_url("Page", "https://example.com/")], 0);
    let id = s.tabs()[0].id;
    let mut list = DisplayList::new();
    list.fill_rect(Rect::new(0.0, 10.0, 200.0, 20.0), Color::rgb(255, 0, 0));
    s.set_page(
        id,
        Some(PageView {
            list: Arc::new(list),
            document_size: Size::new(1280.0, 800.0),
            background: Color::WHITE,
            scroll_regions: Vec::new(),
            scrollers: Vec::new(),
            scroll_seq: 0,
        }),
    );
    let scale = 1.5;
    let options = ScreenshotOptions {
        width: 1280,
        height: 800,
        scale,
        ..ScreenshotOptions::default()
    };
    let image = render_shell(&mut s, &options);
    let top = s.content_rect().y0;
    assert_ne!(
        (top * scale).fract(),
        0.0,
        "content top {top} is on the grid"
    );
    // The red box's column: only red and white, no blended edge rows.
    let x = ((s.content_rect().x0 + 100.0) * scale) as u32;
    let y0 = (top * scale) as u32;
    let mut red = 0;
    // (From the row below the content area's edge.)
    for y in y0 + 1..y0 + 60 {
        let p = image.pixel(x, y);
        match p {
            [255, 0, 0, 255] => red += 1,
            [255, 255, 255, 255] => {}
            _ => panic!("blended pixel {p:?} at device row {y}"),
        }
    }
    assert_eq!(red, 15);
}
