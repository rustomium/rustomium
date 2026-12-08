//! Tab dragging (UI-004): drag thresholds, reordering, tear-off detection,
//! drop target computation, keyboard moves, moving tabs between shells, and
//! a golden image of the dragging state. No window needed.
//!
//! Re-bless the golden with `RUSTOMIUM_BLESS=1 cargo test -p rustomium-ui --test tab_drag`.

use std::path::PathBuf;
use std::sync::Arc;

use rustomium_gfx::{Color, DisplayList, Point, Rect, RgbaImage, Size, Vec2};
use rustomium_text::FontContext;
use rustomium_ui::tab_drag::{
    DRAG_THRESHOLD, Slide, TEAR_OFF_THRESHOLD, clamp_tab_x, exceeds_drag_threshold,
    index_after_move, insertion_index, insertion_x, is_tear_off, move_item, over_strip, slot_index,
    step_index,
};
use rustomium_ui::{
    BrowserShell, InputEvent, KeyEvent, Modifiers, NamedKey, PageView, PointerButton,
    ScreenshotOptions, ShellCommand, ShellOptions, TabInfo, Theme, render_shell,
};

fn shell_with(titles: &[&str], width: f32) -> BrowserShell {
    let mut shell = BrowserShell::new(ShellOptions {
        theme: Theme::light(),
        custom_frame: true,
        fonts: FontContext::bundled_only(),
    });
    shell.set_size(Size::new(width, 600.0));
    let tabs = titles
        .iter()
        .map(|t| TabInfo::with_url(t, &format!("https://{t}.example/")))
        .collect();
    shell.set_tabs(tabs, 0);
    shell.take_commands();
    shell
}

fn titles(shell: &BrowserShell) -> Vec<String> {
    shell.tabs().iter().map(|t| t.title.clone()).collect()
}

fn down(shell: &mut BrowserShell, p: Point) {
    shell.handle_input(&InputEvent::PointerMove(p));
    shell.handle_input(&InputEvent::PointerDown {
        pos: p,
        button: PointerButton::Primary,
    });
}

fn up(shell: &mut BrowserShell, p: Point) {
    shell.handle_input(&InputEvent::PointerUp {
        pos: p,
        button: PointerButton::Primary,
    });
}

/// Moves the pointer from `from` to `to` in small steps.
fn drag_path(shell: &mut BrowserShell, from: Point, to: Point) {
    let steps = 12;
    for i in 1..=steps {
        let t = i as f32 / steps as f32;
        shell.handle_input(&InputEvent::PointerMove(Point::new(
            from.x + (to.x - from.x) * t,
            from.y + (to.y - from.y) * t,
        )));
    }
}

fn center(shell: &mut BrowserShell, index: usize) -> Point {
    shell.tab_rect(index).expect("tab").center()
}

fn rects(xs: &[(f32, f32)]) -> Vec<Rect> {
    xs.iter()
        .map(|&(x0, x1)| Rect::new(x0, 10.0, x1, 40.0))
        .collect()
}

// ------------------------------------------------------------ pure rules

#[test]
fn drag_threshold_is_a_dead_zone() {
    let p = Point::new(100.0, 20.0);
    assert!(!exceeds_drag_threshold(p, p));
    assert!(!exceeds_drag_threshold(
        p,
        Point::new(100.0 + DRAG_THRESHOLD, 20.0)
    ));
    assert!(!exceeds_drag_threshold(p, Point::new(97.0, 23.0)));
    assert!(exceeds_drag_threshold(
        p,
        Point::new(100.0 + DRAG_THRESHOLD + 0.5, 20.0)
    ));
    assert!(exceeds_drag_threshold(
        p,
        Point::new(100.0, 20.0 - DRAG_THRESHOLD - 1.0)
    ));
}

#[test]
fn tear_off_detection() {
    let strip = Rect::new(0.0, 0.0, 1000.0, 42.0);
    let window = Size::new(1000.0, 700.0);
    // Within the strip and just around it: no tear-off.
    assert!(!is_tear_off(strip, window, Point::new(500.0, 20.0)));
    assert!(!is_tear_off(
        strip,
        window,
        Point::new(500.0, 42.0 + TEAR_OFF_THRESHOLD)
    ));
    assert!(!is_tear_off(
        strip,
        window,
        Point::new(500.0, -TEAR_OFF_THRESHOLD)
    ));
    assert!(!is_tear_off(strip, window, Point::new(-10.0, 20.0)));
    // Far below or above the strip, or beside the window.
    assert!(is_tear_off(
        strip,
        window,
        Point::new(500.0, 42.0 + TEAR_OFF_THRESHOLD + 1.0)
    ));
    assert!(is_tear_off(
        strip,
        window,
        Point::new(500.0, -TEAR_OFF_THRESHOLD - 1.0)
    ));
    assert!(is_tear_off(
        strip,
        window,
        Point::new(1000.0 + TEAR_OFF_THRESHOLD + 1.0, 20.0)
    ));
    assert!(is_tear_off(
        strip,
        window,
        Point::new(-TEAR_OFF_THRESHOLD - 1.0, 20.0)
    ));
}

#[test]
fn slot_index_swaps_at_half_overlap_in_both_directions() {
    let slots = rects(&[(0.0, 100.0), (100.0, 200.0), (200.0, 300.0)]);
    // A tab of width 100 dragged right from slot 0.
    assert_eq!(slot_index(&slots, 49.0 + 50.0), 0);
    assert_eq!(slot_index(&slots, 50.0 + 50.0), 1);
    assert_eq!(slot_index(&slots, 160.0 + 50.0), 2);
    // Back to the left: leaves slot 1 once it covers half of slot 0.
    assert_eq!(slot_index(&slots, 51.0 + 50.0), 1);
    assert_eq!(slot_index(&slots, 49.0 + 50.0), 0);
    // Beyond the ends.
    assert_eq!(slot_index(&slots, -500.0), 0);
    assert_eq!(slot_index(&slots, 5000.0), 2);
    assert_eq!(slot_index(&[], 10.0), 0);
}

#[test]
fn clamping_keeps_the_tab_in_the_strip() {
    assert_eq!(clamp_tab_x(-40.0, 100.0, 10.0, 400.0), 10.0);
    assert_eq!(clamp_tab_x(350.0, 100.0, 10.0, 400.0), 300.0);
    assert_eq!(clamp_tab_x(120.0, 100.0, 10.0, 400.0), 120.0);
}

#[test]
fn drop_target_index_and_marker() {
    let slots = rects(&[(10.0, 110.0), (110.0, 210.0), (210.0, 310.0)]);
    assert_eq!(insertion_index(&slots, 0.0), 0);
    assert_eq!(insertion_index(&slots, 59.0), 0);
    assert_eq!(insertion_index(&slots, 61.0), 1);
    assert_eq!(insertion_index(&slots, 200.0), 2);
    assert_eq!(insertion_index(&slots, 290.0), 3);
    assert_eq!(insertion_index(&slots, 2000.0), 3);
    assert_eq!(insertion_x(&slots, 0), Some(10.0));
    assert_eq!(insertion_x(&slots, 2), Some(210.0));
    assert_eq!(insertion_x(&slots, 3), Some(310.0));
    assert_eq!(insertion_x(&[], 0), None);
    let strip = Rect::new(0.0, 0.0, 800.0, 42.0);
    assert!(over_strip(strip, Point::new(400.0, 20.0)));
    assert!(over_strip(strip, Point::new(400.0, 50.0)));
    assert!(!over_strip(strip, Point::new(400.0, 80.0)));
    assert!(!over_strip(strip, Point::new(900.0, 20.0)));
}

#[test]
fn reorder_results() {
    let mut v = vec!['a', 'b', 'c', 'd'];
    move_item(&mut v, 0, 2);
    assert_eq!(v, ['b', 'c', 'a', 'd']);
    move_item(&mut v, 3, 0);
    assert_eq!(v, ['d', 'b', 'c', 'a']);
    move_item(&mut v, 1, 99);
    assert_eq!(v, ['d', 'c', 'a', 'b']);
    move_item(&mut v, 9, 0);
    assert_eq!(v, ['d', 'c', 'a', 'b']);
    // The active index follows the move.
    assert_eq!(index_after_move(0, 0, 2), 2);
    assert_eq!(index_after_move(1, 0, 2), 0);
    assert_eq!(index_after_move(2, 0, 2), 1);
    assert_eq!(index_after_move(3, 0, 2), 3);
    assert_eq!(index_after_move(1, 3, 0), 2);
    assert_eq!(index_after_move(0, 3, 0), 1);
    assert_eq!(step_index(0, -1, 4), 0);
    assert_eq!(step_index(0, 1, 4), 1);
    assert_eq!(step_index(3, 1, 4), 3);
    assert_eq!(step_index(0, 1, 0), 0);
}

#[test]
fn slides_ease_to_zero() {
    let s = Slide {
        from: 100.0,
        start: 1.0,
    };
    assert_eq!(s.offset(1.0), 100.0);
    assert!(s.offset(1.05) < 100.0 && s.offset(1.05) > 0.0);
    assert_eq!(s.offset(2.0), 0.0);
    assert!(!s.done(1.1) && s.done(1.2));
}

// ---------------------------------------------------------- shell drags

#[test]
fn small_movement_still_selects_without_reordering() {
    let mut shell = shell_with(&["a", "b", "c"], 1200.0);
    let p = center(&mut shell, 1);
    down(&mut shell, p);
    shell.handle_input(&InputEvent::PointerMove(Point::new(p.x + 3.0, p.y + 2.0)));
    up(&mut shell, Point::new(p.x + 3.0, p.y + 2.0));
    assert_eq!(titles(&shell), ["a", "b", "c"]);
    assert_eq!(shell.active_tab(), 1);
    assert!(!shell.is_dragging_tab());
    assert!(!shell.take_commands().iter().any(|c| matches!(
        c,
        ShellCommand::TabsReordered | ShellCommand::DetachTab { .. }
    )));
}

#[test]
fn dragging_reorders_and_keeps_the_dragged_tab_active() {
    let mut shell = shell_with(&["a", "b", "c", "d"], 1200.0);
    let width = shell.tab_rect(0).unwrap().width();
    let p = center(&mut shell, 0);
    down(&mut shell, p);
    // Past half of "b": a swaps with b, but not yet with c.
    let to = Point::new(p.x + width * 0.6, p.y);
    drag_path(&mut shell, p, to);
    assert!(shell.is_dragging_tab());
    assert_eq!(titles(&shell), ["b", "a", "c", "d"]);
    // Further right, over "d".
    let to2 = Point::new(p.x + width * 2.7, p.y + 10.0);
    drag_path(&mut shell, to, to2);
    assert_eq!(titles(&shell), ["b", "c", "d", "a"]);
    // And back left of "d".
    let to3 = Point::new(p.x + width * 2.2, p.y);
    drag_path(&mut shell, to2, to3);
    assert_eq!(titles(&shell), ["b", "c", "a", "d"]);
    up(&mut shell, to3);
    assert!(!shell.is_dragging_tab());
    assert_eq!(titles(&shell), ["b", "c", "a", "d"]);
    assert_eq!(shell.tabs()[shell.active_tab()].title, "a");
    let commands = shell.take_commands();
    assert!(commands.contains(&ShellCommand::TabsReordered));
    assert!(
        !commands
            .iter()
            .any(|c| matches!(c, ShellCommand::DetachTab { .. }))
    );
    // The release did not click anything else.
    assert_eq!(shell.tabs()[shell.active_tab()].title, "a");
}

#[test]
fn dragged_tab_follows_the_pointer_clamped_to_the_strip() {
    let mut shell = shell_with(&["a", "b", "c"], 1200.0);
    let first = shell.tab_rect(0).unwrap();
    let last = shell.tab_rect(2).unwrap();
    let p = center(&mut shell, 1);
    down(&mut shell, p);
    drag_path(&mut shell, p, Point::new(p.x + 30.0, p.y));
    shell.paint();
    let (tab, _) = shell.tab_widgets(1).unwrap();
    let r = shell.ui().rect(tab);
    let slot = shell.tab_rect(1).unwrap();
    assert!((r.x0 - (slot.x0 + 30.0)).abs() < 0.5, "{r:?} vs {slot:?}");
    assert!(shell.ui().style(tab).unwrap().raised);
    // Far to the left (within the tear-off distance): clamped at the
    // first slot and moved there.
    drag_path(
        &mut shell,
        Point::new(p.x + 30.0, p.y),
        Point::new(-20.0, p.y),
    );
    assert_eq!(titles(&shell), ["b", "a", "c"]);
    shell.paint();
    let (tab, _) = shell.tab_widgets(0).unwrap();
    assert!((shell.ui().rect(tab).x0 - first.x0).abs() < 0.5);
    // Far to the right: the last slot.
    drag_path(&mut shell, Point::new(-20.0, p.y), Point::new(1210.0, p.y));
    assert_eq!(titles(&shell), ["a", "c", "b"]);
    shell.paint();
    let (tab, _) = shell.tab_widgets(2).unwrap();
    assert!((shell.ui().rect(tab).x1 - last.x1).abs() < 0.5);
    up(&mut shell, Point::new(1210.0, p.y));
}

#[test]
fn other_tabs_slide_out_of_the_way() {
    let mut shell = shell_with(&["a", "b", "c"], 1200.0);
    shell.set_time(10.0);
    let width = shell.tab_rect(0).unwrap().width();
    let p = center(&mut shell, 0);
    down(&mut shell, p);
    drag_path(&mut shell, p, Point::new(p.x + width * 0.7, p.y));
    assert_eq!(titles(&shell), ["b", "a", "c"]);
    // "b" starts where it was (slot 1) and slides to slot 0.
    shell.paint();
    let (b, _) = shell.tab_widgets(0).unwrap();
    let slot0 = shell.tab_rect(0).unwrap();
    assert!((shell.ui().rect(b).x0 - (slot0.x0 + width)).abs() < 1.0);
    assert!(shell.next_frame().is_some(), "animating");
    shell.set_time(10.05);
    shell.paint();
    let mid = shell.ui().rect(b).x0;
    assert!(mid > slot0.x0 && mid < slot0.x0 + width, "{mid}");
    shell.set_time(11.0);
    shell.paint();
    assert!((shell.ui().rect(b).x0 - slot0.x0).abs() < 0.01);
    up(&mut shell, Point::new(p.x + width * 0.7, p.y));
}

#[test]
fn close_button_does_not_start_a_drag() {
    let mut shell = shell_with(&["a", "b", "c"], 1200.0);
    let (_, close) = shell.tab_widgets(0).unwrap();
    let c = shell.ui().rect(close).center();
    down(&mut shell, c);
    drag_path(&mut shell, c, Point::new(c.x + 300.0, c.y));
    assert!(!shell.is_dragging_tab());
    up(&mut shell, Point::new(c.x + 300.0, c.y));
    assert_eq!(titles(&shell), ["a", "b", "c"]);
}

#[test]
fn dragging_out_of_the_strip_tears_the_tab_off() {
    let mut shell = shell_with(&["a", "b", "c"], 1200.0);
    let slot = shell.tab_rect(1).unwrap();
    let p = Point::new(slot.x0 + 40.0, slot.center().y);
    down(&mut shell, p);
    // Down into the toolbar: still a strip drag.
    drag_path(&mut shell, p, Point::new(p.x, p.y + 30.0));
    assert!(shell.is_dragging_tab());
    // Further down: torn off.
    drag_path(
        &mut shell,
        Point::new(p.x, p.y + 30.0),
        Point::new(p.x, 200.0),
    );
    assert!(!shell.is_dragging_tab());
    let id = shell.tabs()[1].id;
    let detach: Vec<ShellCommand> = shell
        .take_commands()
        .into_iter()
        .filter(|c| matches!(c, ShellCommand::DetachTab { .. }))
        .collect();
    assert_eq!(detach.len(), 1, "{detach:?}");
    let ShellCommand::DetachTab { tab, grab } = &detach[0] else {
        unreachable!()
    };
    assert_eq!(*tab, id);
    assert!((grab.x - 40.0).abs() < 0.01 && (grab.y - (p.y - slot.y0)).abs() < 0.01);
    // Later moves and the release do nothing in this shell.
    drag_path(
        &mut shell,
        Point::new(p.x, 200.0),
        Point::new(p.x + 50.0, 300.0),
    );
    up(&mut shell, Point::new(p.x + 50.0, 300.0));
    assert_eq!(titles(&shell), ["a", "b", "c"]);
    assert!(!shell.take_commands().iter().any(|c| matches!(
        c,
        ShellCommand::DetachTab { .. } | ShellCommand::TabsReordered
    )));
}

#[test]
fn dragging_the_only_tab_moves_the_window() {
    let mut shell = shell_with(&["solo"], 1200.0);
    let p = center(&mut shell, 0);
    down(&mut shell, p);
    shell.take_commands();
    drag_path(&mut shell, p, Point::new(p.x + 20.0, p.y));
    let commands = shell.take_commands();
    assert!(
        matches!(commands.as_slice(), [ShellCommand::DetachTab { tab, .. }] if *tab == shell.tabs()[0].id),
        "{commands:?}"
    );
}

#[test]
fn reordering_works_with_many_shrunk_tabs() {
    let names: Vec<String> = (0..12).map(|i| format!("t{i}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut shell = shell_with(&refs, 900.0);
    let w0 = shell.tab_rect(0).unwrap().width();
    assert!(w0 < 80.0, "tabs shrink: {w0}");
    let end = shell.tab_rect(11).unwrap().x1 + 20.0;
    let p = center(&mut shell, 0);
    down(&mut shell, p);
    drag_path(&mut shell, p, Point::new(end, p.y));
    up(&mut shell, Point::new(end, p.y));
    assert_eq!(shell.tabs().last().unwrap().title, "t0");
    assert_eq!(shell.tabs()[0].title, "t1");
    assert_eq!(shell.active_tab(), 11);
    // And back to the front, crossing every slot.
    let p = center(&mut shell, 11);
    down(&mut shell, p);
    drag_path(&mut shell, p, Point::new(0.0, p.y));
    up(&mut shell, Point::new(0.0, p.y));
    assert_eq!(shell.tabs()[0].title, "t0");
}

#[test]
fn keyboard_moves_the_active_tab() {
    let mut shell = shell_with(&["a", "b", "c"], 1200.0);
    let ctrl_shift = Modifiers {
        ctrl: true,
        shift: true,
        ..Modifiers::default()
    };
    let key = |shell: &mut BrowserShell, k| {
        shell.handle_input(&InputEvent::Key(KeyEvent::named(k, ctrl_shift)));
    };
    key(&mut shell, NamedKey::PageDown);
    assert_eq!(titles(&shell), ["b", "a", "c"]);
    assert_eq!(shell.active_tab(), 1);
    key(&mut shell, NamedKey::PageDown);
    key(&mut shell, NamedKey::PageDown);
    assert_eq!(titles(&shell), ["b", "c", "a"]);
    assert_eq!(shell.active_tab(), 2);
    key(&mut shell, NamedKey::PageUp);
    assert_eq!(titles(&shell), ["b", "a", "c"]);
    assert!(shell.take_commands().contains(&ShellCommand::TabsReordered));
}

#[test]
fn ctrl_n_asks_for_a_new_window() {
    let mut shell = shell_with(&["a"], 1200.0);
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    let mods = if cfg!(target_os = "macos") {
        Modifiers {
            meta: true,
            ..Modifiers::default()
        }
    } else {
        ctrl
    };
    shell.handle_input(&InputEvent::Key(KeyEvent::character("n", mods)));
    assert_eq!(shell.take_commands(), [ShellCommand::NewWindow]);
}

#[test]
fn drop_index_over_another_shells_strip() {
    let mut shell = shell_with(&["a", "b", "c"], 1200.0);
    let r0 = shell.tab_rect(0).unwrap();
    let r2 = shell.tab_rect(2).unwrap();
    let y = r0.center().y;
    assert_eq!(shell.drop_index(Point::new(r0.x0 + 2.0, y)), Some(0));
    assert_eq!(shell.drop_index(Point::new(r0.x1 - 2.0, y)), Some(1));
    assert_eq!(shell.drop_index(Point::new(r2.x1 + 50.0, y)), Some(3));
    assert_eq!(shell.drop_index(Point::new(r0.x0, 300.0)), None);
    shell.set_drop_marker(Some(1));
    shell.paint();
    shell.set_drop_marker(None);
}

#[test]
fn tabs_move_between_shells_with_their_page_and_scroll() {
    let mut a = shell_with(&["a", "b"], 1200.0);
    let mut b = shell_with(&["x", "y"], 900.0);
    let id = a.tabs()[1].id;
    a.set_page(
        id,
        Some(PageView {
            list: Arc::new(DisplayList::new()),
            document_size: Size::new(1200.0, 5000.0),
            background: Color::WHITE,
            scroll_regions: Vec::new(),
            scrollers: Vec::new(),
            scroll_seq: 0,
        }),
    );
    a.scroll_page_to(id, Vec2::new(0.0, 700.0), false);
    a.activate_tab(1);
    let tab = a.detach_tab(id).expect("detached");
    assert_eq!(tab.scroll(), Vec2::new(0.0, 700.0));
    assert_eq!(titles(&a), ["a"]);
    assert_eq!(a.active_tab(), 0);
    let attached = b.attach_tab(1, tab, true);
    assert_eq!(attached, id);
    assert_eq!(titles(&b), ["x", "b", "y"]);
    assert_eq!(b.active_tab(), 1);
    assert_eq!(b.page_scroll(id), Vec2::new(0.0, 700.0));
    // Detaching the last tab leaves an empty shell (the window closes).
    let last = a.tabs()[0].id;
    assert!(a.detach_tab(last).is_some());
    assert!(a.tabs().is_empty());
    a.paint();
    assert!(!a.take_commands().contains(&ShellCommand::Close));
    // A new window from a torn-off tab.
    let mut c = shell_with(&["placeholder"], 800.0);
    let moved = b.detach_tab(id).unwrap();
    c.replace_tabs(vec![moved], 0);
    assert_eq!(titles(&c), ["b"]);
    assert_eq!(c.page_scroll(id), Vec2::new(0.0, 700.0));
}

// ---------------------------------------------------------------- golden

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn check(name: &str, actual: &RgbaImage) {
    let path = golden_dir().join(format!("{name}.png"));
    if std::env::var_os("RUSTOMIUM_BLESS").is_some() {
        actual.save_png(&path).expect("write golden");
        return;
    }
    let expected = RgbaImage::load_png(&path)
        .unwrap_or_else(|e| panic!("missing golden {}: {e}", path.display()));
    let diff = actual.compare(&expected, 24);
    if !diff.is_some_and(|d| d.differing_fraction() <= 0.002) {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/golden-failures");
        std::fs::create_dir_all(&dir).expect("create failure dir");
        let out = dir.join(format!("{name}.png"));
        actual.save_png(&out).expect("write actual");
        panic!(
            "{name}: render differs ({diff:?}); actual at {}",
            out.display()
        );
    }
}

#[test]
fn golden_dragging_state() {
    // The second tab dragged right past the third (which slid left), and
    // the insertion marker of a drop from another window.
    let mut shell = shell_with(&["Alpha", "Bravo", "Charlie", "Delta"], 900.0);
    shell.set_size(Size::new(900.0, 120.0));
    shell.set_time(5.0);
    let width = shell.tab_rect(0).unwrap().width();
    let p = center(&mut shell, 1);
    down(&mut shell, p);
    drag_path(&mut shell, p, Point::new(p.x + width * 0.8, p.y + 6.0));
    shell.set_time(6.0);
    shell.set_drop_marker(Some(3));
    let options = ScreenshotOptions {
        width: 900,
        height: 120,
        ..ScreenshotOptions::default()
    };
    check("shell-tab-drag", &render_shell(&mut shell, &options));
}

#[test]
fn idle_shell_needs_no_frames() {
    let mut shell = shell_with(&["a", "b", "c"], 1200.0);
    shell.set_time(3.0);
    shell.paint();
    assert!(!shell.needs_redraw());
    assert_eq!(shell.next_frame(), None);
    // After a drag and drop, once the slides finished.
    let width = shell.tab_rect(0).unwrap().width();
    let p = center(&mut shell, 0);
    down(&mut shell, p);
    drag_path(&mut shell, p, Point::new(p.x + width, p.y));
    up(&mut shell, Point::new(p.x + width, p.y));
    shell.set_time(4.0);
    shell.paint();
    assert!(!shell.needs_redraw());
    assert_eq!(shell.next_frame(), None);
}
