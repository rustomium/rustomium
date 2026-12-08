//! A tab's out-of-process iframes (docs/design-oopif.md, D-26): the frame
//! tree the browser keeps, the splicing of child frames' display lists into
//! their embedders' lists, and where each frame landed (for input routing,
//! sizes and visibility).
//!
//! The data here is plain (no renderer handles): `tab.rs` owns the
//! processes and routes messages; this module decides, so it can be tested
//! without processes.

use std::sync::Arc;

use rustomium_gfx::{Affine, Color, DisplayItem, DisplayList, Point, Rect, Shape};

/// Window ids a renderer allocates start at `renderer id << ID_SHIFT`.
pub(crate) const ID_SHIFT: u32 = 32;
/// What one renderer process is budgeted to use (Chrome's estimate of a
/// renderer's footprint on 64-bit systems is of the same order).
pub(crate) const RENDERER_BUDGET_BYTES: u64 = 80 << 20;
/// Fewest and most renderer processes the budget allows (Chrome clamps
/// its renderer process limit to 3..=82).
pub(crate) const MIN_RENDERER_PROCESSES: usize = 4;
pub(crate) const MAX_RENDERER_PROCESSES: usize = 82;
/// The budget when the physical memory is unknown (as for 8 GiB).
const FALLBACK_RENDERER_PROCESSES: usize = 51;

/// The renderer process budget for `physical` bytes of installed memory
/// (decision D-26/Q2, like Chrome's `GetMaxRendererProcessCount`): half of
/// the physical memory divided by [`RENDERER_BUDGET_BYTES`], clamped to
/// [`MIN_RENDERER_PROCESSES`]..=[`MAX_RENDERER_PROCESSES`].
pub(crate) fn renderer_process_budget(physical: Option<u64>) -> usize {
    match physical {
        Some(bytes) => usize::try_from(bytes / 2 / RENDERER_BUDGET_BYTES)
            .unwrap_or(usize::MAX)
            .clamp(MIN_RENDERER_PROCESSES, MAX_RENDERER_PROCESSES),
        None => FALLBACK_RENDERER_PROCESSES,
    }
}

/// Most out-of-process frame processes in the whole browser: half of the
/// renderer process budget (the other half is for tabs' own renderers),
/// at least 2. Beyond, new cross-site frames stay in their embedder's
/// process (the P3 behaviour). 16 GiB: 41; 8 GiB: 25; 4 GiB: 12; 2 GiB: 6.
pub(crate) fn max_frame_processes(physical: Option<u64>) -> usize {
    (renderer_process_budget(physical) / 2).max(2)
}
/// Deepest nesting of out-of-process frames.
pub(crate) const MAX_FRAME_DEPTH: usize = 8;

/// The first window id of renderer `renderer`'s range.
pub(crate) fn id_base(renderer: u64) -> u64 {
    renderer << ID_SHIFT
}

/// The renderer whose range contains window id `window`.
pub(crate) fn range_owner(window: u64) -> u64 {
    window >> ID_SHIFT
}

/// Where a frame's content box landed in the top-level document.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Placement {
    /// The content box's bounding box in top-level document coordinates,
    /// clipped by the clips around it (empty: nothing shows).
    pub(crate) visible: Rect,
    /// The content box's size (the frame's viewport).
    pub(crate) size: (f32, f32),
    /// Maps top-level document coordinates to the frame's viewport
    /// coordinates (add the frame's scroll for its document coordinates).
    pub(crate) to_local: Affine,
    /// Painting order (later frames are on top).
    pub(crate) order: usize,
}

impl Placement {
    /// The point `p` (top-level document coordinates) in the frame's
    /// viewport, if the frame shows there.
    pub(crate) fn hit(&self, p: Point) -> Option<Point> {
        if !self.visible.contains(p) {
            return None;
        }
        let l = self.to_local.apply(p);
        (l.x >= 0.0 && l.y >= 0.0 && l.x < self.size.0 && l.y < self.size.1).then_some(l)
    }

    /// The visible part in the frame's viewport coordinates (`None`: none).
    pub(crate) fn local_visible(&self, viewport: Rect) -> Option<Rect> {
        let v = self.visible.intersect(&viewport);
        if v.is_empty() {
            return None;
        }
        let corners = [
            Point::new(v.x0, v.y0),
            Point::new(v.x1, v.y0),
            Point::new(v.x0, v.y1),
            Point::new(v.x1, v.y1),
        ]
        .map(|c| self.to_local.apply(c));
        let r = Rect::new(
            corners.iter().map(|c| c.x).fold(f32::INFINITY, f32::min),
            corners.iter().map(|c| c.y).fold(f32::INFINITY, f32::min),
            corners
                .iter()
                .map(|c| c.x)
                .fold(f32::NEG_INFINITY, f32::max),
            corners
                .iter()
                .map(|c| c.y)
                .fold(f32::NEG_INFINITY, f32::max),
        )
        .intersect(&Rect::new(0.0, 0.0, self.size.0, self.size.1));
        (!r.is_empty()).then_some(r)
    }
}

/// What the splice draws for one frame.
#[derive(Debug, Clone)]
pub(crate) enum FrameContent {
    /// The frame's newest list, its scroll offset and canvas colour.
    Page {
        list: Arc<DisplayList>,
        scroll: (f32, f32),
        background: Color,
    },
    /// The frame's renderer crashed: a sad frame.
    Crashed,
}

/// The inverse of `a` (`None` if singular).
pub(crate) fn invert(a: Affine) -> Option<Affine> {
    let [a0, b, c, d, e, f] = a.0;
    let det = a0 * d - b * c;
    if !det.is_finite() || det.abs() < 1e-12 {
        return None;
    }
    let inv = 1.0 / det;
    Some(Affine([
        d * inv,
        -b * inv,
        -c * inv,
        a0 * inv,
        (c * f - d * e) * inv,
        (b * e - a0 * f) * inv,
    ]))
}

/// The bounding box of `r` mapped by `a`.
fn map_rect(a: Affine, r: Rect) -> Rect {
    let pts = [
        Point::new(r.x0, r.y0),
        Point::new(r.x1, r.y0),
        Point::new(r.x0, r.y1),
        Point::new(r.x1, r.y1),
    ]
    .map(|p| a.apply(p));
    Rect::new(
        pts.iter().map(|p| p.x).fold(f32::INFINITY, f32::min),
        pts.iter().map(|p| p.y).fold(f32::INFINITY, f32::min),
        pts.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max),
        pts.iter().map(|p| p.y).fold(f32::NEG_INFINITY, f32::max),
    )
}

/// The local bounding box of a clip shape (`None`: unknown, no narrowing).
fn shape_bounds(s: &Shape) -> Option<Rect> {
    match s {
        Shape::Rect(r) | Shape::RoundedRect(r, _) | Shape::Ellipse(r) => Some(*r),
        Shape::Path(_) => None,
    }
}

/// An unbounded clip.
const NO_CLIP: Rect = Rect::new(-1e9, -1e9, 1e9, 1e9);

/// The sad-frame picture: a grey box with a frowning face in its centre.
fn sad_frame(list: &mut DisplayList, rect: Rect) {
    list.fill_rect(rect, Color::rgba(0xe8, 0xea, 0xed, 0xff));
    let c = rect.center();
    let r = (rect.width().min(rect.height()) * 0.18).clamp(6.0, 36.0);
    let ink = Color::rgba(0x70, 0x75, 0x7a, 0xff);
    let stroke = rustomium_gfx::StrokeStyle::round((r * 0.12).max(1.5));
    list.stroke(
        Shape::Ellipse(Rect::new(c.x - r, c.y - r, c.x + r, c.y + r)),
        ink,
        stroke.clone(),
    );
    let eye = r * 0.12;
    for dx in [-0.35, 0.35] {
        let (x, y) = (c.x + dx * r, c.y - 0.25 * r);
        list.fill(
            Shape::Ellipse(Rect::new(x - eye, y - eye, x + eye, y + eye)),
            ink,
        );
    }
    let mut mouth = rustomium_gfx::Path::new();
    mouth.move_to(c.x - 0.45 * r, c.y + 0.45 * r).quad_to(
        c.x,
        c.y + 0.05 * r,
        c.x + 0.45 * r,
        c.y + 0.45 * r,
    );
    list.stroke(Shape::Path(mouth), ink, stroke);
}

/// Splices frames into display lists.
pub(crate) struct Composer<'a> {
    /// The content of a frame by window id (`None`: nothing to draw yet).
    pub(crate) content: &'a dyn Fn(u64) -> Option<FrameContent>,
    /// Where each frame went (window id, placement), in painting order.
    pub(crate) placements: Vec<(u64, Placement)>,
}

impl Composer<'_> {
    /// `list` with every placeholder replaced by its frame's content
    /// (recursively); `transform` and `clip` map `list` into top-level
    /// document coordinates.
    pub(crate) fn compose(&mut self, list: &Arc<DisplayList>) -> Arc<DisplayList> {
        self.walk(list, Affine::IDENTITY, NO_CLIP, 0)
            .unwrap_or_else(|| list.clone())
    }

    /// `None` when `list` has no placeholder (it is used as it is).
    fn walk(
        &mut self,
        list: &Arc<DisplayList>,
        mut transform: Affine,
        mut clip: Rect,
        depth: usize,
    ) -> Option<Arc<DisplayList>> {
        if depth > MAX_FRAME_DEPTH * 2 {
            return None;
        }
        let items = list.items();
        let mut stack: Vec<(Affine, Rect)> = Vec::new();
        let mut out: Option<DisplayList> = None;
        for (i, item) in items.iter().enumerate() {
            let mut replacement: Option<DisplayList> = None;
            match item {
                DisplayItem::PushTransform(t) => {
                    stack.push((transform, clip));
                    transform = transform * *t;
                }
                DisplayItem::PushClip(s, _) | DisplayItem::PushMask(s) => {
                    stack.push((transform, clip));
                    if let Some(b) = shape_bounds(s) {
                        clip = clip.intersect(&map_rect(transform, b));
                    }
                }
                DisplayItem::PushOpacity(_)
                | DisplayItem::PushBlend(_)
                | DisplayItem::PushScrollOffset(_)
                | DisplayItem::PushSticky(_)
                | DisplayItem::PushFixed(_)
                | DisplayItem::PushScroller(_)
                | DisplayItem::PushScrollerOffsets(_) => stack.push((transform, clip)),
                DisplayItem::Pop => {
                    if let Some((t, c)) = stack.pop() {
                        transform = t;
                        clip = c;
                    }
                }
                DisplayItem::List(sub) => {
                    if let Some(new) = self.walk(sub, transform, clip, depth + 1) {
                        let mut l = DisplayList::new();
                        l.push_list(new);
                        replacement = Some(l);
                    }
                }
                DisplayItem::RemoteFrame { frame, rect } => {
                    replacement = Some(self.frame(*frame, *rect, transform, clip, depth));
                }
                _ => {}
            }
            match (replacement, &mut out) {
                (Some(r), Some(o)) => o.append(&r),
                (Some(r), None) => {
                    let mut o = DisplayList::new();
                    for it in &items[..i] {
                        o.push(it.clone());
                    }
                    o.append(&r);
                    out = Some(o);
                }
                (None, Some(o)) => o.push(item.clone()),
                (None, None) => {}
            }
        }
        out.map(Arc::new)
    }

    /// The items that draw frame `frame` in the content box `rect`.
    fn frame(
        &mut self,
        frame: u64,
        rect: Rect,
        transform: Affine,
        clip: Rect,
        depth: usize,
    ) -> DisplayList {
        let mut l = DisplayList::new();
        if rect.is_empty() || depth > MAX_FRAME_DEPTH * 2 {
            return l;
        }
        let Some(content) = (self.content)(frame) else {
            // Placed (it gets its size) but nothing to draw yet.
            self.place(frame, rect, transform, clip);
            return l;
        };
        self.place(frame, rect, transform, clip);
        l.push_clip(Shape::Rect(rect));
        match content {
            FrameContent::Crashed => sad_frame(&mut l, rect),
            FrameContent::Page {
                list,
                scroll,
                background,
            } => {
                let offset = Affine::translate(rect.x0 - scroll.0, rect.y0 - scroll.1);
                l.push_transform(offset);
                l.push_scroll_offset(rustomium_gfx::Vec2::new(scroll.0, scroll.1));
                if background.a > 0 {
                    l.fill_rect(
                        Rect::new(
                            scroll.0,
                            scroll.1,
                            scroll.0 + rect.width(),
                            scroll.1 + rect.height(),
                        ),
                        background,
                    );
                }
                let inner_clip = clip.intersect(&map_rect(transform, rect));
                let composed = self
                    .walk(&list, transform * offset, inner_clip, depth + 1)
                    .unwrap_or(list);
                // The frame's scrollers are its renderer's: they draw as
                // painted (the compositor's offsets are the page's, by
                // the ids of another document).
                l.push_scroller_offsets(std::sync::Arc::new(
                    rustomium_gfx::ScrollerOffsets::default(),
                ));
                l.push_list(composed);
                l.pop();
                l.pop();
                l.pop();
            }
        }
        l.pop();
        l
    }

    fn place(&mut self, frame: u64, rect: Rect, transform: Affine, clip: Rect) {
        let to_frame = transform * Affine::translate(rect.x0, rect.y0);
        let Some(to_local) = invert(to_frame) else {
            return;
        };
        let visible = clip.intersect(&map_rect(transform, rect));
        let order = self.placements.len();
        self.placements.retain(|(f, _)| *f != frame);
        self.placements.push((
            frame,
            Placement {
                visible,
                size: (rect.width(), rect.height()),
                to_local,
                order,
            },
        ));
    }
}

/// The topmost frame (window id, point in its viewport) at `p` (top-level
/// document coordinates) among `placements`.
pub(crate) fn hit(placements: &[(u64, Placement)], p: Point) -> Option<(u64, Point)> {
    placements
        .iter()
        .filter_map(|(f, pl)| pl.hit(p).map(|l| (pl.order, *f, l)))
        .max_by_key(|(o, _, _)| *o)
        .map(|(_, f, l)| (f, l))
}

/// One out-of-process frame as the browser knows it (no process handle).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FrameNode {
    /// The frame's window id.
    pub(crate) window: u64,
    /// The window id of the iframe's document.
    pub(crate) parent: u64,
    /// The renderer (id) of the document that embeds it.
    pub(crate) embedder: u64,
    /// The iframe's name.
    pub(crate) name: String,
    /// The origin of its current document (`null` before the first commit).
    pub(crate) origin: String,
}

/// Why a renderer's frame request is refused (the renderer lied: it is
/// terminated).
pub(crate) type Violation = String;

/// Checks a `CreateRemoteFrame` from renderer `sender` (whose range and
/// own windows are its): the new id must be in its range and unused, the
/// parent window must be in its range (or be its own root window), and
/// the URL must be HTTP(S).
pub(crate) fn check_create(
    nodes: &[FrameNode],
    sender: u64,
    sender_root: Option<u64>,
    frame: u64,
    parent: u64,
    url: &str,
) -> Result<(), Violation> {
    if range_owner(frame) != sender || frame == id_base(sender) {
        return Err(format!("frame id {frame:#x} outside the renderer's range"));
    }
    if nodes.iter().any(|n| n.window == frame) {
        return Err(format!("frame id {frame:#x} reused"));
    }
    let parent_ok = range_owner(parent) == sender || Some(parent) == sender_root;
    if !parent_ok {
        return Err(format!("parent window {parent:#x} is not the renderer's"));
    }
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("out-of-process frame for a non-HTTP URL".into());
    }
    Ok(())
}

/// Whether window `target` may be navigated by renderer `sender` (whose
/// root window is `sender_root`, the main renderer's top window for the
/// main renderer): its own remote frames, the tab's top window, and its
/// root's parent.
pub(crate) fn may_navigate(
    nodes: &[FrameNode],
    sender: u64,
    sender_root: u64,
    top: u64,
    target: u64,
) -> bool {
    if target == top {
        return true;
    }
    if nodes
        .iter()
        .any(|n| n.window == target && n.embedder == sender)
    {
        return true;
    }
    nodes
        .iter()
        .any(|n| n.window == sender_root && n.parent == target)
}

/// The frames to retire with `window` (itself and its descendants: frames
/// whose parent window is in a retired frame's renderer range or is a
/// retired frame).
pub(crate) fn subtree(
    nodes: &[FrameNode],
    window: u64,
    renderer_of: &dyn Fn(u64) -> Option<u64>,
) -> Vec<u64> {
    let mut out = vec![window];
    let mut renderers: Vec<u64> = renderer_of(window).into_iter().collect();
    loop {
        let more: Vec<u64> = nodes
            .iter()
            .filter(|n| !out.contains(&n.window))
            .filter(|n| out.contains(&n.parent) || renderers.contains(&n.embedder))
            .map(|n| n.window)
            .collect();
        if more.is_empty() {
            break;
        }
        for w in more {
            if let Some(r) = renderer_of(w) {
                renderers.push(r);
            }
            out.push(w);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page_with_frame(frame: u64, rect: Rect) -> Arc<DisplayList> {
        let mut l = DisplayList::new();
        l.fill_rect(Rect::new(0.0, 0.0, 800.0, 600.0), Color::WHITE);
        l.push_transform(Affine::translate(0.0, 100.0));
        l.remote_frame(frame, rect);
        l.pop();
        l.fill_rect(Rect::new(0.0, 0.0, 10.0, 10.0), Color::BLACK);
        Arc::new(l)
    }

    fn child() -> Arc<DisplayList> {
        let mut l = DisplayList::new();
        l.fill_rect(Rect::new(0.0, 0.0, 50.0, 50.0), Color::rgba(255, 0, 0, 255));
        Arc::new(l)
    }

    #[test]
    fn frames_are_spliced_where_their_placeholder_is() {
        let main = page_with_frame(7, Rect::new(20.0, 30.0, 320.0, 180.0));
        let c = child();
        let content = |f: u64| {
            (f == 7).then(|| FrameContent::Page {
                list: c.clone(),
                scroll: (0.0, 40.0),
                background: Color::TRANSPARENT,
            })
        };
        let mut composer = Composer {
            content: &content,
            placements: Vec::new(),
        };
        let out = composer.compose(&main);
        // The placeholder became clip + transform + scroll offset + list.
        assert!(out.remote_frames().is_empty());
        assert!(
            out.items()
                .iter()
                .any(|i| matches!(i, DisplayItem::List(l) if Arc::ptr_eq(l, &c)))
        );
        assert!(
            out.items()
                .contains(&DisplayItem::PushTransform(Affine::translate(20.0, -10.0)))
        );
        assert_eq!(out.depth(), 0);
        // Items after it are kept, in order.
        assert_eq!(out.items().last(), main.items().last());
        let (_, p) = composer.placements[0];
        assert_eq!(p.size, (300.0, 150.0));
        assert_eq!(p.visible, Rect::new(20.0, 130.0, 320.0, 280.0));
        // Input at the frame's top-left corner lands at its viewport origin.
        assert_eq!(
            hit(&composer.placements, Point::new(20.0, 130.0)),
            Some((7, Point::new(0.0, 0.0)))
        );
        assert_eq!(hit(&composer.placements, Point::new(10.0, 10.0)), None);
    }

    #[test]
    fn lists_without_frames_are_shared() {
        let mut l = DisplayList::new();
        l.fill_rect(Rect::new(0.0, 0.0, 8.0, 8.0), Color::BLACK);
        let main = Arc::new(l);
        let content = |_| None;
        let mut composer = Composer {
            content: &content,
            placements: Vec::new(),
        };
        assert!(Arc::ptr_eq(&composer.compose(&main), &main));
    }

    #[test]
    fn clips_and_nested_frames_place_correctly() {
        // The frame inside a clipped, scaled group, embedding a grandchild.
        let mut l = DisplayList::new();
        l.push_clip(Shape::Rect(Rect::new(0.0, 0.0, 100.0, 100.0)));
        l.push_transform(Affine::scale(2.0));
        l.remote_frame(1, Rect::new(10.0, 10.0, 110.0, 60.0));
        l.pop();
        l.pop();
        let main = Arc::new(l);
        let mut g = DisplayList::new();
        g.remote_frame(2, Rect::new(5.0, 5.0, 25.0, 25.0));
        let grandparent = Arc::new(g);
        let c = child();
        let content = |f: u64| match f {
            1 => Some(FrameContent::Page {
                list: grandparent.clone(),
                scroll: (0.0, 0.0),
                background: Color::WHITE,
            }),
            2 => Some(FrameContent::Page {
                list: c.clone(),
                scroll: (0.0, 0.0),
                background: Color::TRANSPARENT,
            }),
            _ => None,
        };
        let mut composer = Composer {
            content: &content,
            placements: Vec::new(),
        };
        let out = composer.compose(&main);
        assert!(out.remote_frames().is_empty());
        let p1 = composer.placements.iter().find(|(f, _)| *f == 1).unwrap().1;
        // Scaled by 2 and clipped to the 100x100 group.
        assert_eq!(p1.visible, Rect::new(20.0, 20.0, 100.0, 100.0));
        let p2 = composer.placements.iter().find(|(f, _)| *f == 2).unwrap().1;
        assert_eq!(p2.visible, Rect::new(30.0, 30.0, 70.0, 70.0));
        // The grandchild is on top of its parent.
        assert_eq!(
            hit(&composer.placements, Point::new(40.0, 40.0)).map(|h| h.0),
            Some(2)
        );
        let (f, local) = hit(&composer.placements, Point::new(90.0, 90.0)).unwrap();
        assert_eq!((f, local), (1, Point::new(35.0, 35.0)));
        // Outside the clip: nothing.
        assert_eq!(hit(&composer.placements, Point::new(150.0, 30.0)), None);
        // Visibility in the frame's viewport, against the top viewport.
        let v = p1.local_visible(Rect::new(0.0, 0.0, 60.0, 1000.0)).unwrap();
        assert_eq!(v, Rect::new(0.0, 0.0, 20.0, 40.0));
        assert!(
            p1.local_visible(Rect::new(500.0, 500.0, 600.0, 600.0))
                .is_none()
        );
    }

    #[test]
    fn crashed_frames_draw_a_sad_frame() {
        let main = page_with_frame(9, Rect::new(0.0, 0.0, 100.0, 80.0));
        let content = |_| Some(FrameContent::Crashed);
        let mut composer = Composer {
            content: &content,
            placements: Vec::new(),
        };
        let out = composer.compose(&main);
        assert!(out.remote_frames().is_empty());
        assert!(out.len() > main.len());
        assert_eq!(out.depth(), 0);
    }

    fn node(window: u64, parent: u64, embedder: u64) -> FrameNode {
        FrameNode {
            window,
            parent,
            embedder,
            name: String::new(),
            origin: "null".into(),
        }
    }

    #[test]
    fn process_budget_follows_physical_memory() {
        let gib = |n: u64| Some(n << 30);
        assert_eq!(max_frame_processes(gib(16)), 41);
        assert_eq!(max_frame_processes(gib(8)), 25);
        assert_eq!(max_frame_processes(gib(4)), 12);
        assert_eq!(max_frame_processes(gib(2)), 6);
        // Clamped at both ends.
        assert_eq!(
            renderer_process_budget(Some(256 << 20)),
            MIN_RENDERER_PROCESSES
        );
        assert_eq!(renderer_process_budget(gib(256)), MAX_RENDERER_PROCESSES);
        assert_eq!(max_frame_processes(None), 25);
    }

    #[test]
    fn renderers_only_create_frames_in_their_range() {
        let a = 3;
        let base = id_base(a);
        let nodes = vec![node(base + 1, base, a)];
        assert!(check_create(&nodes, a, None, base + 2, base, "https://b.test/").is_ok());
        // Another renderer's range, its top window id, a reused id.
        assert!(check_create(&nodes, a, None, id_base(4) + 1, base, "https://b.test/").is_err());
        assert!(check_create(&nodes, a, None, base, base, "https://b.test/").is_err());
        assert!(check_create(&nodes, a, None, base + 1, base, "https://b.test/").is_err());
        // A parent that is not the renderer's.
        assert!(check_create(&nodes, a, None, base + 2, id_base(4), "https://b.test/").is_err());
        // A frame renderer's root window (allocated by its embedder) may be a parent.
        let root = id_base(9) + 5;
        assert!(check_create(&nodes, a, Some(root), base + 2, root, "https://b.test/").is_ok());
        assert!(check_create(&nodes, a, None, base + 2, base, "file:///etc/passwd").is_err());
    }

    #[test]
    fn navigation_rights() {
        let (main, child) = (1, 2);
        let top = id_base(main);
        let f = id_base(main) + 1;
        let g = id_base(child) + 1;
        let nodes = vec![node(f, top, main), node(g, f, child)];
        // The embedder navigates its frame; the frame navigates top and its parent.
        assert!(may_navigate(&nodes, main, top, top, f));
        assert!(may_navigate(&nodes, child, f, top, top));
        assert!(may_navigate(&nodes, child, f, top, g));
        // A frame cannot navigate a sibling's or another embedder's frame.
        assert!(!may_navigate(&nodes, child, f, top, f + 7));
        assert!(!may_navigate(&nodes, 5, id_base(5) + 3, top, f));
    }

    #[test]
    fn subtrees_follow_embedders() {
        let (main, child, grandchild) = (1u64, 2u64, 3u64);
        let f = id_base(main) + 1;
        let g = id_base(child) + 1;
        let h = id_base(grandchild) + 1;
        let other = id_base(main) + 2;
        let nodes = vec![
            node(f, id_base(main), main),
            node(g, f, child),
            node(h, id_base(grandchild), grandchild),
            node(other, id_base(main), main),
        ];
        let renderer_of = |w: u64| match w {
            x if x == f => Some(child),
            x if x == g => Some(grandchild),
            x if x == h => Some(4),
            _ => None,
        };
        let mut s = subtree(&nodes, f, &renderer_of);
        s.sort_unstable();
        let mut want = vec![f, g, h];
        want.sort_unstable();
        assert_eq!(s, want);
    }
}
