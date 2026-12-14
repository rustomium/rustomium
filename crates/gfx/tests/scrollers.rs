//! Compositor scrolling of `overflow` scrollers: scroller groups drawn at
//! the browser's offsets, and hit testing the scrollers under a point.

use std::sync::Arc;

use rustomium_gfx::{
    Color, CpuRenderer, DisplayList, Point, Rect, RgbaImage, ScrollerOffsets, Shape, Vec2,
    scroller_chain_at,
};

const RED: Color = Color::rgb(255, 0, 0);
const GREEN: Color = Color::rgb(0, 255, 0);
const BLUE: Color = Color::rgb(0, 0, 255);

fn render(list: &DisplayList) -> RgbaImage {
    CpuRenderer::deterministic().render(list, 100, 100, 1.0, Color::WHITE)
}

fn px(img: &RgbaImage, x: u32, y: u32) -> Color {
    let [r, g, b, a] = img.pixel(x, y);
    Color::rgba(r, g, b, a)
}

/// A page with a scroller (id 1) at 10,10..60,60 painted at offset 0: its
/// content is a red band (y 10..60) then a green one (60..110); and an
/// inner scroller (id 2) inside it at 10,70..60,100 (blue content).
fn page() -> Arc<DisplayList> {
    let mut l = DisplayList::new();
    l.push_clip(Shape::Rect(Rect::new(10.0, 10.0, 60.0, 60.0)));
    l.push_scroller(1, Vec2::ZERO);
    l.fill_rect(Rect::new(10.0, 10.0, 60.0, 60.0), RED);
    l.fill_rect(Rect::new(10.0, 60.0, 60.0, 110.0), GREEN);
    l.push_clip(Shape::Rect(Rect::new(10.0, 70.0, 60.0, 100.0)));
    l.push_scroller(2, Vec2::ZERO);
    l.fill_rect(Rect::new(10.0, 70.0, 60.0, 200.0), BLUE);
    l.pop();
    l.pop();
    l.pop();
    l.pop();
    Arc::new(l)
}

fn composite(page: &Arc<DisplayList>, offsets: &[(u64, Vec2)]) -> RgbaImage {
    let mut ui = DisplayList::new();
    ui.push_scroller_offsets(Arc::new(ScrollerOffsets::new(offsets.to_vec())));
    ui.push_list(page.clone());
    ui.pop();
    render(&ui)
}

#[test]
fn scroller_groups_draw_at_the_compositor_offsets() {
    let page = page();
    // As painted.
    let img = render(&page);
    assert_eq!(px(&img, 30, 30), RED);
    assert_eq!(px(&img, 30, 70), Color::WHITE);
    // Scrolled by 40: green shows in the lower part, clipped to the port.
    let img = composite(&page, &[(1, Vec2::new(0.0, 40.0))]);
    assert_eq!(px(&img, 30, 15), RED);
    assert_eq!(px(&img, 30, 25), GREEN);
    assert_eq!(px(&img, 30, 35), BLUE);
    assert_eq!(px(&img, 30, 65), Color::WHITE);
    // The inner scroller moves with the outer one (its blue at 70 - 40).
    let img = composite(&page, &[(1, Vec2::new(0.0, 50.0))]);
    assert_eq!(px(&img, 30, 25), BLUE);
    // Unknown ids and lists without offsets draw as painted.
    let img = composite(&page, &[(9, Vec2::new(0.0, 40.0))]);
    assert_eq!(px(&img, 30, 30), RED);
}

#[test]
fn hit_testing_finds_the_scrollers_under_a_point() {
    let page = page();
    let none = ScrollerOffsets::default();
    assert_eq!(
        scroller_chain_at(&page, Point::new(30.0, 30.0), Vec2::ZERO, &none),
        vec![1]
    );
    // Outside every scroller.
    assert!(scroller_chain_at(&page, Point::new(80.0, 30.0), Vec2::ZERO, &none).is_empty());
    // The inner scroller is clipped away at its painted place.
    assert!(scroller_chain_at(&page, Point::new(30.0, 80.0), Vec2::ZERO, &none).is_empty());
    // Scrolled by 50, it shows at 20..50.
    let scrolled = ScrollerOffsets::new(vec![(1, Vec2::new(0.0, 50.0))]);
    assert_eq!(
        scroller_chain_at(&page, Point::new(30.0, 30.0), Vec2::ZERO, &scrolled),
        vec![1, 2]
    );
    assert_eq!(
        scroller_chain_at(&page, Point::new(30.0, 55.0), Vec2::ZERO, &scrolled),
        vec![1]
    );
}

#[test]
fn boxes_drawn_over_a_scroller_take_the_wheel() {
    let mut l = (*page()).clone();
    // A box drawn later over part of the scroller (a dialog, a header).
    l.fill_rect(Rect::new(0.0, 0.0, 100.0, 20.0), Color::BLACK);
    let none = ScrollerOffsets::default();
    assert!(scroller_chain_at(&l, Point::new(30.0, 15.0), Vec2::ZERO, &none).is_empty());
    assert_eq!(
        scroller_chain_at(&l, Point::new(30.0, 30.0), Vec2::ZERO, &none),
        vec![1]
    );
    // Nested lists are searched too.
    let mut outer = DisplayList::new();
    outer.fill_rect(Rect::new(0.0, 0.0, 100.0, 100.0), Color::WHITE);
    outer.push_list(Arc::new(l));
    assert_eq!(
        scroller_chain_at(&outer, Point::new(30.0, 30.0), Vec2::ZERO, &none),
        vec![1]
    );
}

#[test]
fn another_documents_scrollers_are_marked_foreign() {
    // An out-of-process frame's list, composited into the page in an
    // offsets group of its own.
    let mut l = DisplayList::new();
    l.push_scroller_offsets(Arc::new(ScrollerOffsets::default()));
    l.push_list(page());
    l.pop();
    let offsets = ScrollerOffsets::new(vec![(1, Vec2::new(0.0, 40.0))]);
    assert_eq!(
        scroller_chain_at(&l, Point::new(30.0, 30.0), Vec2::ZERO, &offsets),
        vec![rustomium_gfx::scroll::FOREIGN_SCROLLER, 1]
    );
    // The page's offsets do not move the frame's scroller.
    let mut ui = DisplayList::new();
    ui.push_scroller_offsets(Arc::new(offsets));
    ui.push_list(Arc::new(l));
    ui.pop();
    assert_eq!(px(&render(&ui), 30, 30), RED);
}

#[test]
fn scroller_ports_follow_the_enclosing_scrollers() {
    let page = page();
    let ports = rustomium_gfx::scroller_ports(&page, Vec2::ZERO, &ScrollerOffsets::default());
    // The inner port lies below the outer one: clipped away.
    assert_eq!(ports.len(), 1);
    assert_eq!(
        (ports[0].id, ports[0].rect),
        (1, Rect::new(10.0, 10.0, 60.0, 60.0))
    );
    // The outer scroller moved by 40: the inner port moves with it and
    // shows in part; the document scrolled by 5 moves nothing (the list
    // is in document coordinates).
    let offsets = ScrollerOffsets::new(vec![(1, Vec2::new(0.0, 40.0))]);
    let ports = rustomium_gfx::scroller_ports(&page, Vec2::new(0.0, 5.0), &offsets);
    assert_eq!(ports[1].rect, Rect::new(10.0, 30.0, 60.0, 60.0));
    assert_eq!(ports[1].visible, Rect::new(10.0, 30.0, 60.0, 60.0));
    // Another document's list (an out-of-process frame) is skipped.
    let mut ui = DisplayList::new();
    ui.push_scroller_offsets(Arc::new(ScrollerOffsets::default()));
    ui.push_list(page.clone());
    ui.pop();
    assert!(rustomium_gfx::scroller_ports(&ui, Vec2::ZERO, &ScrollerOffsets::default()).is_empty());
}
