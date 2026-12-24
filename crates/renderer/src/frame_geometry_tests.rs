//! Geometry queries in frame documents: how much style and layout work a
//! query costs (the embedding page's engine is left alone while only the
//! frame's document changes) and that queries still see what changes of
//! the embedding page do to the frame.

use std::cell::RefCell;
use std::rc::Rc;

use rustomium_dom::{Dom, NodeId};
use rustomium_script::ElementMetrics;
use rustomium_text::FontContext;

use crate::engine::Engine;
use crate::protocol::Viewport;

fn viewport() -> Viewport {
    Viewport {
        width: 800.0,
        height: 600.0,
        scale: 1.0,
        dark: false,
    }
}

/// A page with frame documents in its arena.
struct Page {
    engine: Engine,
    dom: Dom,
    document: NodeId,
    fonts: Rc<RefCell<FontContext>>,
}

/// Style, layout and layout-reuse-check counts of an engine.
type Work = (u64, u64, u64);

impl Page {
    fn new(html: &str) -> Page {
        let mut dom = Dom::new();
        let document =
            rustomium_dom::parse_document(&mut dom, html, rustomium_dom::ParseOptions::default());
        let fonts = Rc::new(RefCell::new(FontContext::bundled_only()));
        let engine = Engine::new(fonts.clone(), viewport());
        Page {
            engine,
            dom,
            document,
            fonts,
        }
    }

    fn id_in(&self, doc: NodeId, id: &str) -> NodeId {
        self.dom
            .shadow_including_descendants(doc)
            .into_iter()
            .find(|&n| {
                self.dom
                    .element(n)
                    .is_some_and(|e| e.attribute("id") == Some(id))
            })
            .unwrap_or_else(|| panic!("no #{id}"))
    }

    fn id(&self, id: &str) -> NodeId {
        self.id_in(self.document, id)
    }

    /// Parses `html` as the document of the frame element `#frame` of
    /// `parent`.
    fn frame(&mut self, parent: NodeId, frame: &str, html: &str) -> NodeId {
        let element = self.id_in(parent, frame);
        let doc = rustomium_dom::parse_document(
            &mut self.dom,
            html,
            rustomium_dom::ParseOptions::default(),
        );
        self.engine.frame_docs.push((element, doc));
        self.engine.invalidate_layout();
        doc
    }

    fn metrics(&mut self, node: NodeId) -> Option<ElementMetrics> {
        self.engine.metrics(&self.dom, self.document, node)
    }

    /// The first border box of `node`: x, y, width, height.
    fn rect(&mut self, node: NodeId) -> Option<[f64; 4]> {
        self.metrics(node)
            .and_then(|m| m.border_boxes.first().copied())
            .map(|r| [r.x, r.y, r.width, r.height])
    }

    /// What a new engine answers for `node` (no kept state at all).
    fn fresh(&self, node: NodeId) -> Option<ElementMetrics> {
        let mut fresh = Engine::new(self.fonts.clone(), self.engine.viewport);
        fresh.frame_docs.clone_from(&self.engine.frame_docs);
        fresh.metrics(&self.dom, self.document, node)
    }

    #[track_caller]
    fn assert_fresh(&mut self, what: &str, nodes: &[NodeId]) {
        for &n in nodes {
            let kept = self.metrics(n);
            assert_eq!(kept, self.fresh(n), "{what}: {n:?}");
        }
    }

    fn work(&self) -> Work {
        work(&self.engine)
    }

    /// The work counts of the engine of frame document `doc`.
    fn frame_work(&mut self, doc: NodeId) -> Work {
        let (e, _) = self.engine.engine_for(doc).expect("a frame engine");
        work(e)
    }
}

fn work(e: &Engine) -> Work {
    (e.restyle_count, e.layout_count, e.reuse_check_count)
}

const OUTER: &str = "<!doctype html><style>body, p { margin: 0 } #box { width: 400px } iframe { border: 0; display: block; width: 100%; height: 200px }</style><div id=box><iframe id=f></iframe></div><p id=after>after</p>";
const INNER: &str = "<!doctype html><style>body { margin: 0 } #a { height: 20px } #b { width: 50%; height: 30px }</style><div id=a></div><div id=b><span id=s>text</span></div>";

fn outer_and_inner() -> (Page, NodeId) {
    let mut p = Page::new(OUTER);
    let doc = p.frame(p.document, "f", INNER);
    (p, doc)
}

/// Runs `f` with restyle/relayout verification on and asserts that it
/// reported no mismatch.
fn verified(f: impl FnOnce()) {
    crate::style_check::force_on();
    crate::style_check::clear();
    f();
    let reports = crate::style_check::reports().0;
    assert!(reports.is_empty(), "{reports:#?}");
}

#[test]
fn a_frame_change_costs_one_restyle_and_nothing_in_the_page() {
    let (mut p, doc) = outer_and_inner();
    let (a, b) = (p.id_in(doc, "a"), p.id_in(doc, "b"));
    assert_eq!(p.rect(b), Some([0.0, 20.0, 200.0, 30.0]));
    let outer = p.work();
    let inner = p.frame_work(doc);
    assert_eq!(outer.0, 1, "the page was styled once");
    assert_eq!(inner.0, 1, "the frame was styled once");

    // A layout change in the frame, then a query there.
    p.dom.set_attribute(a, "style", "height: 45px");
    assert_eq!(p.rect(b), Some([0.0, 45.0, 200.0, 30.0]));
    assert_eq!(p.work(), outer, "the page is neither restyled nor laid out");
    let after = p.frame_work(doc);
    assert_eq!(after.0, inner.0 + 1, "one restyle of the frame");
    assert_eq!(after.1, inner.1 + 1, "one layout of the frame");

    // More queries without a change: no work at all.
    assert_eq!(p.rect(a), Some([0.0, 0.0, 400.0, 45.0]));
    assert_eq!(p.rect(b), Some([0.0, 45.0, 200.0, 30.0]));
    assert_eq!(p.work(), outer);
    assert_eq!(p.frame_work(doc), after);

    // Insertions, removals and text changes in the frame.
    let extra = p.dom.create_html_element(doc, "div");
    p.dom.set_attribute(extra, "style", "height: 5px");
    let body = p.dom.parent(a).expect("body");
    p.dom.insert_before(body, extra, Some(a)).expect("insert");
    assert_eq!(p.rect(b), Some([0.0, 50.0, 200.0, 30.0]));
    p.dom.remove(extra);
    assert_eq!(p.rect(b), Some([0.0, 45.0, 200.0, 30.0]));
    assert_eq!(p.work(), outer);
    let end = p.frame_work(doc);
    assert_eq!(end.0, after.0 + 2);
    p.assert_fresh("after frame changes", &[a, b]);
}

#[test]
fn a_page_change_that_leaves_the_frame_alone_costs_nothing_in_the_frame() {
    let (mut p, doc) = outer_and_inner();
    let b = p.id_in(doc, "b");
    let after = p.id("after");
    p.rect(b);
    let outer = p.work();
    let inner = p.frame_work(doc);
    // An attribute no rule reads: the page restyles and keeps its layout.
    p.dom.set_attribute(after, "data-x", "1");
    assert_eq!(p.rect(b), Some([0.0, 20.0, 200.0, 30.0]));
    assert_eq!(p.work(), (outer.0 + 1, outer.1, outer.2 + 1));
    assert_eq!(p.frame_work(doc), inner);
    // A query in the page after frame changes: the frame is not touched
    // either, and the page does nothing.
    let outer = p.work();
    let a = p.id_in(doc, "a");
    p.dom.set_attribute(a, "style", "height: 1px");
    assert_eq!(p.rect(after).map(|r| r[1]), Some(200.0));
    assert_eq!(p.work(), outer);
    assert_eq!(p.frame_work(doc), inner);
}

#[test]
fn frame_queries_follow_the_frame_size() {
    verified(|| {
        let (mut p, doc) = outer_and_inner();
        let b = p.id_in(doc, "b");
        let (f, bx) = (p.id("f"), p.id("box"));
        assert_eq!(p.rect(b), Some([0.0, 20.0, 200.0, 30.0]));
        // The frame element is resized.
        p.dom.set_attribute(f, "style", "width: 300px");
        assert_eq!(p.rect(b), Some([0.0, 20.0, 150.0, 30.0]));
        // An ancestor of the frame element changes its width.
        p.dom.remove_attribute(f, "style");
        p.dom.set_attribute(bx, "style", "width: 100px");
        assert_eq!(p.rect(b), Some([0.0, 20.0, 50.0, 30.0]));
        // A class a rule of the page matches.
        let style = p.dom.create_html_element(p.document, "style");
        let text = p
            .dom
            .create_text(p.document, ".wide { width: 600px !important }");
        p.dom.append_child(style, text).expect("append");
        let body = p.dom.parent(bx).expect("body");
        p.dom.append_child(body, style).expect("append");
        p.dom.set_attribute(bx, "class", "wide");
        assert_eq!(p.rect(b), Some([0.0, 20.0, 300.0, 30.0]));
        // The page's viewport: nothing here depends on it, the frame stays.
        p.engine.viewport.width = 500.0;
        assert_eq!(p.rect(b), Some([0.0, 20.0, 300.0, 30.0]));
        p.dom.remove_attribute(bx, "class");
        p.dom.set_attribute(bx, "style", "width: auto");
        assert_eq!(p.rect(b), Some([0.0, 20.0, 250.0, 30.0]));
        p.assert_fresh("after resizes", &[b]);
    });
}

#[test]
fn frame_queries_follow_the_frame_being_hidden_and_shown() {
    verified(|| {
        let (mut p, doc) = outer_and_inner();
        let b = p.id_in(doc, "b");
        let (f, bx) = (p.id("f"), p.id("box"));
        assert!(p.rect(b).is_some());
        p.dom.set_attribute(f, "style", "display: none");
        assert_eq!(p.rect(b), None);
        p.dom.remove_attribute(f, "style");
        assert_eq!(p.rect(b), Some([0.0, 20.0, 200.0, 30.0]));
        // An ancestor hidden, with changes in the frame meanwhile.
        p.dom.set_attribute(bx, "style", "display: none");
        assert_eq!(p.rect(b), None);
        let a = p.id_in(doc, "a");
        p.dom.set_attribute(a, "style", "height: 7px");
        assert_eq!(p.rect(b), None);
        p.dom.remove_attribute(bx, "style");
        assert_eq!(p.rect(b), Some([0.0, 7.0, 200.0, 30.0]));
        // The frame element removed and inserted again.
        p.dom.remove(f);
        assert_eq!(p.rect(b), None);
        p.dom.append_child(bx, f).expect("append");
        assert_eq!(p.rect(b), Some([0.0, 7.0, 200.0, 30.0]));
        p.assert_fresh("after hiding", &[b]);
    });
}

#[test]
fn scrolling_moves_sticky_and_fixed_boxes_of_the_frame_only() {
    let mut p = Page::new(OUTER);
    let doc = p.frame(
        p.document,
        "f",
        "<!doctype html><style>body { margin: 0 } #top { position: sticky; top: 0; height: 10px } #fix { position: fixed; top: 5px; left: 0; width: 10px; height: 10px } #tall { height: 1000px }</style><div id=top></div><div id=fix></div><div id=tall></div>",
    );
    let (top, fix, tall) = (
        p.id_in(doc, "top"),
        p.id_in(doc, "fix"),
        p.id_in(doc, "tall"),
    );
    assert_eq!(p.rect(top).map(|r| r[1]), Some(0.0));
    assert_eq!(p.rect(fix).map(|r| r[1]), Some(5.0));
    let outer = p.work();
    let inner = p.frame_work(doc);
    // The frame scrolls: boxes are in document coordinates, so the sticky
    // and the fixed box move with the offset.
    p.engine.engine_for(doc).expect("frame").0.scroll = (0.0, 120.0);
    assert_eq!(p.rect(top).map(|r| r[1]), Some(120.0));
    assert_eq!(p.rect(fix).map(|r| r[1]), Some(125.0));
    assert_eq!(p.rect(tall).map(|r| r[1]), Some(10.0));
    // The page scrolls: nothing in the frame moves.
    p.engine.scroll = (0.0, 30.0);
    assert_eq!(p.rect(top).map(|r| r[1]), Some(120.0));
    assert_eq!(p.rect(fix).map(|r| r[1]), Some(125.0));
    assert_eq!(p.work(), outer, "scrolling restyles and lays out nothing");
    assert_eq!(p.frame_work(doc), inner);
}

#[test]
fn scroll_containers_and_fragmented_boxes_in_frames() {
    verified(|| {
        let mut p = Page::new(OUTER);
        let doc = p.frame(
            p.document,
            "f",
            "<!doctype html><style>body { margin: 0 } #sc { overflow: auto; height: 50px; width: 100px } #long { height: 300px } </style><div id=sc><div id=long></div></div><div id=c1><span id=c2>a<br>b<br id=br>c</span></div>",
        );
        let (sc, long) = (p.id_in(doc, "sc"), p.id_in(doc, "long"));
        let (c1, c2) = (p.id_in(doc, "c1"), p.id_in(doc, "c2"));
        let m = p.metrics(sc).expect("rendered");
        assert_eq!(m.scroll_size.1, 300.0);
        assert_eq!(m.scroll_offset, (0.0, 0.0));
        let outer = p.work();
        assert!(
            p.engine
                .scroll_element_to(&p.dom, p.document, sc, 0.0, 70.0, None)
        );
        let m = p.metrics(sc).expect("rendered");
        assert_eq!(m.scroll_offset, (0.0, 70.0));
        assert_eq!(m.scroll_size.1, 300.0);
        assert_eq!(p.rect(long).map(|r| r[1]), Some(-70.0));
        // The scrolled contents grow.
        p.dom.set_attribute(long, "style", "height: 500px");
        let m = p.metrics(sc).expect("rendered");
        assert_eq!(m.scroll_size.1, 500.0);
        assert_eq!(m.scroll_offset, (0.0, 70.0));
        // An inline box in several fragments (layout has no multi-column
        // fragmentation; wrapped inline boxes are its fragmented boxes).
        let lines = |p: &mut Page| p.metrics(c2).map_or(0, |m| m.border_boxes.len());
        assert_eq!(lines(&mut p), 3);
        let br = p.id_in(doc, "br");
        p.dom.remove(br);
        assert_eq!(lines(&mut p), 2);
        p.dom.set_attribute(c1, "style", "display: none");
        assert_eq!(p.rect(c1), None);
        assert_eq!(lines(&mut p), 0);
        p.dom.remove_attribute(c1, "style");
        p.dom.append_child(c2, br).expect("append");
        assert_eq!(lines(&mut p), 2);
        assert_eq!(p.work(), outer, "the page did nothing");
        p.assert_fresh("fragments", &[c1, c2]);
    });
}

#[test]
fn nested_frames() {
    verified(|| {
        let mut p = Page::new(OUTER);
        let mid = p.frame(
            p.document,
            "f",
            "<!doctype html><style>body { margin: 0 } iframe { border: 0; display: block; width: 50%; height: 100px }</style><div id=m style='height: 10px'></div><iframe id=g></iframe>",
        );
        let inner = p.frame(mid, "g", INNER);
        let (a, b) = (p.id_in(inner, "a"), p.id_in(inner, "b"));
        let (m, g, f) = (p.id_in(mid, "m"), p.id_in(mid, "g"), p.id("f"));
        // 400px page box, 200px inner frame, #b is half of that.
        assert_eq!(p.rect(b), Some([0.0, 20.0, 100.0, 30.0]));
        let outer = p.work();
        let middle = p.frame_work(mid);
        let innermost = p.frame_work(inner);
        // A change in the innermost document.
        p.dom.set_attribute(a, "style", "height: 21px");
        assert_eq!(p.rect(b), Some([0.0, 21.0, 100.0, 30.0]));
        assert_eq!(p.work(), outer, "the page did nothing");
        assert_eq!(p.frame_work(mid), middle, "the middle frame did nothing");
        assert_eq!(p.frame_work(inner).0, innermost.0 + 1, "one restyle");
        // A change in the middle document that moves the inner frame only.
        p.dom.set_attribute(m, "style", "height: 15px");
        assert_eq!(p.rect(g).map(|r| r[1]), Some(15.0));
        assert_eq!(p.work(), outer, "the page did nothing");
        assert_eq!(p.frame_work(inner).0, innermost.0 + 1);
        // The middle document resizes the inner frame.
        p.dom.set_attribute(g, "style", "width: 100%");
        assert_eq!(p.rect(b), Some([0.0, 21.0, 200.0, 30.0]));
        assert_eq!(p.work(), outer, "the page did nothing");
        // The page resizes the middle frame: the inner one follows.
        p.dom.set_attribute(f, "style", "width: 300px");
        assert_eq!(p.rect(b), Some([0.0, 21.0, 150.0, 30.0]));
        // The inner frame is hidden by the middle document.
        p.dom.set_attribute(g, "style", "display: none");
        assert_eq!(p.rect(b), None);
        p.dom.set_attribute(g, "style", "width: 100px");
        assert_eq!(p.rect(b), Some([0.0, 21.0, 50.0, 30.0]));
        p.assert_fresh("nested frames", &[a, b, g, m]);
    });
}

#[test]
fn nodes_adopted_between_the_page_and_a_frame() {
    verified(|| {
        let (mut p, doc) = outer_and_inner();
        let (a, b) = (p.id_in(doc, "a"), p.id_in(doc, "b"));
        let after = p.id("after");
        assert_eq!(p.rect(after).map(|r| r[1]), Some(200.0));
        assert_eq!(p.rect(b).map(|r| r[1]), Some(20.0));
        // From the frame into the page (`#a` is 20px high in the frame's
        // styles only).
        let page_body = p.dom.parent(after).expect("body");
        p.dom
            .insert_before(page_body, a, Some(after))
            .expect("insert");
        assert_eq!(p.dom.node_document(a), p.document);
        assert_eq!(p.rect(b).map(|r| r[1]), Some(0.0));
        assert_eq!(p.rect(a), Some([0.0, 200.0, 800.0, 0.0]));
        p.dom.set_attribute(a, "style", "height: 12px");
        assert_eq!(p.rect(after).map(|r| r[1]), Some(212.0));
        // And back, changed while it is detached.
        p.dom.remove(a);
        p.dom.set_attribute(a, "style", "margin-left: 3px");
        let frame_body = p.dom.parent(b).expect("body");
        p.dom.insert_before(frame_body, a, Some(b)).expect("insert");
        assert_eq!(p.dom.node_document(a), doc);
        assert_eq!(p.rect(a), Some([3.0, 0.0, 397.0, 20.0]));
        assert_eq!(p.rect(b).map(|r| r[1]), Some(20.0));
        assert_eq!(p.rect(after).map(|r| r[1]), Some(200.0));
        p.assert_fresh("adoption", &[a, b, after]);
    });
}

#[test]
fn shadow_trees_in_frames() {
    verified(|| {
        let mut p = Page::new(OUTER);
        let doc = p.frame(
            p.document,
            "f",
            "<!doctype html><style>body { margin: 0 }</style><div id=host><span id=light>light</span></div><div id=below style='height: 5px'></div>",
        );
        let (host, below) = (p.id_in(doc, "host"), p.id_in(doc, "below"));
        assert!(p.rect(below).is_some());
        let outer = p.work();
        let root = p.dom.attach_shadow_root(
            host,
            rustomium_dom::ShadowRootData::new(host, rustomium_dom::ShadowRootMode::Open),
        );
        let inside = p.dom.create_html_element(doc, "div");
        p.dom.set_attribute(inside, "id", "inside");
        p.dom.set_attribute(inside, "style", "height: 33px");
        p.dom.append_child(root, inside).expect("append");
        // The light child is not slotted: only the shadow tree renders.
        assert_eq!(p.rect(below).map(|r| r[1]), Some(33.0));
        assert_eq!(p.rect(inside), Some([0.0, 0.0, 400.0, 33.0]));
        p.dom.set_attribute(inside, "style", "height: 44px");
        assert_eq!(p.rect(below).map(|r| r[1]), Some(44.0));
        assert_eq!(p.work(), outer, "the page did nothing");
        p.assert_fresh("shadow tree", &[host, below, inside]);
    });
}

#[test]
fn one_arena_many_changes_elsewhere_keep_the_page_incremental() {
    // The page's last restyle must not fall out of the arena's change log
    // while only a frame changes: its next restyle stays incremental.
    let (mut p, doc) = outer_and_inner();
    let (a, b) = (p.id_in(doc, "a"), p.id_in(doc, "b"));
    let after = p.id("after");
    p.rect(b);
    for i in 0..60_000 {
        p.dom
            .set_attribute(a, "data-n", if i % 2 == 0 { "0" } else { "1" });
        if i % 20_000 == 0 {
            p.rect(b);
        }
    }
    p.rect(b);
    let outer = p.work();
    p.dom.set_attribute(after, "data-x", "1");
    assert!(p.rect(after).is_some());
    // A reuse check ran and kept the layout: the change log reached back.
    assert_eq!(p.work(), (outer.0 + 1, outer.1, outer.2 + 1));
}

/// Every geometry query about every node of `docs` answers what the whole
/// metrics give ([`ElementMetrics::geometry`]).
#[track_caller]
fn assert_queries_agree(p: &mut Page, what: &str, docs: &[NodeId]) -> usize {
    use rustomium_script::GeometryQuery;
    let nodes: Vec<NodeId> = docs
        .iter()
        .flat_map(|&d| p.dom.shadow_including_descendants(d))
        .collect();
    let mut answers = 0;
    for &n in &nodes {
        for q in GeometryQuery::ALL {
            let got = p.engine.geometry(&p.dom, p.document, n, q);
            let expected = p.metrics(n).and_then(|m| m.geometry(q));
            assert_eq!(got, expected, "{what}: {q:?} of {n:?}");
            answers += usize::from(got.is_some());
        }
    }
    answers
}

const RICH: &str = "<!doctype html><style>
    body { margin: 3px } p { margin: 0 }
    #rel { position: relative; border: 2px solid; padding: 5px 7px; margin-left: 11px; width: 300px }
    #abs { position: absolute; left: 13px; top: 17px; width: 40px; height: 20px; border-left: 4px solid }
    #spin { transform: rotate(30deg) scale(1.5); width: 80px; height: 40px }
    #moved { transform: translate(15px, -5px); display: inline-block; width: 10px; height: 10px }
    #sc { overflow: auto; width: 120px; height: 60px; border: 3px solid; padding: 4px }
    #wide { width: 400px; height: 200px }
    #clip { overflow: hidden; width: 50px; height: 20px } #big { width: 900px; height: 900px }
    #fix { position: fixed; right: 10px; bottom: 10px; width: 30px; height: 30px }
    #stick { position: sticky; top: 0; height: 12px }
    td { border: 1px solid; padding: 2px } #none { display: none }
    #tall { height: 1500px } iframe { border: 5px solid; width: 200px; height: 100px }
  </style>
  <div id=stick></div>
  <div id=rel>text <span id=sp>a<br>b <b id=bold>bold<br>more</b></span><div id=abs><i id=in>x</i></div></div>
  <div id=spin><div id=moved></div></div>
  <div id=sc><div id=wide><div id=clip><div id=big></div></div></div></div>
  <table id=t><tr><td id=c1>one</td><td id=c2><div id=incell>two</div></td></tr></table>
  <div id=none><div id=hidden></div></div>
  <div id=fix><span id=infix>f</span></div>
  <iframe id=f></iframe><div id=tall></div>";

#[test]
fn single_queries_agree_with_the_whole_metrics() {
    let mut p = Page::new(RICH);
    let doc = p.frame(
        p.document,
        "f",
        "<!doctype html><style>#sc2 { overflow: scroll; height: 30px } #l { height: 90px; margin: 4px; border: 1px solid }</style><div id=sc2><div id=l>frame</div></div><span id=fs>s</span>",
    );
    let docs = [p.document, doc];
    // The first query of a layout answers from a walk for its node, the
    // later ones from the index: both orders.
    let n = assert_queries_agree(&mut p, "first layout", &docs);
    assert!(n > 150, "the page has boxes: {n}");
    let (sc, wide, big, rel) = (p.id("sc"), p.id("wide"), p.id("big"), p.id("rel"));
    for (i, id) in ["bold", "abs", "moved", "sc", "c2", "fix", "hidden", "f"]
        .into_iter()
        .enumerate()
    {
        // A new layout for each query, asked about this node first.
        let first = p.id(id);
        for (j, q) in rustomium_script::GeometryQuery::ALL.into_iter().enumerate() {
            p.dom
                .set_attribute(rel, "style", &format!("padding-top: {}px", i * 8 + j));
            let got = p.engine.geometry(&p.dom, p.document, first, q);
            let expected = p.metrics(first).and_then(|m| m.geometry(q));
            assert_eq!(got, expected, "{q:?} of #{id}");
        }
    }
    // Scrolled: the page, a scroll container, and the frame's.
    p.engine.scroll = (0.0, 40.0);
    assert!(
        p.engine
            .scroll_element_to(&p.dom, p.document, sc, 25.0, 35.0, None)
    );
    let sc2 = p.id_in(doc, "sc2");
    assert!(
        p.engine
            .scroll_element_to(&p.dom, p.document, sc2, 0.0, 15.0, None)
    );
    p.engine.engine_for(doc).expect("frame").0.scroll = (0.0, 6.0);
    assert_queries_agree(&mut p, "scrolled", &docs);
    // Layout changes: the scrolled contents, a transform, removals.
    p.dom.set_attribute(wide, "style", "width: 700px");
    p.dom.set_attribute(big, "style", "margin-top: 30px");
    assert_queries_agree(&mut p, "resized contents", &docs);
    let spin = p.id("spin");
    p.dom.set_attribute(spin, "style", "transform: none");
    assert_queries_agree(&mut p, "transform removed", &docs);
    p.dom.remove(wide);
    let l = p.id_in(doc, "l");
    p.dom.set_attribute(l, "style", "height: 10px");
    assert_queries_agree(&mut p, "contents removed", &docs);
}

#[test]
fn scroll_sizes_follow_layout_changes() {
    use rustomium_script::GeometryQuery::{ScrollOffset, ScrollSize};
    let mut p = Page::new(RICH);
    let (sc, wide, big, clip) = (p.id("sc"), p.id("wide"), p.id("big"), p.id("clip"));
    let size = |p: &mut Page, n: NodeId| {
        p.engine
            .geometry(&p.dom, p.document, n, ScrollSize)
            .map(|g| (g.values[0], g.values[1]))
    };
    // 4px of padding around 400x200 of contents, at the end only below
    // (the clipped box inside does not count beyond its own size).
    assert_eq!(size(&mut p, sc), Some((404.0, 208.0)));
    assert_eq!(size(&mut p, sc), Some((404.0, 208.0)));
    assert_eq!(size(&mut p, clip), Some((900.0, 900.0)));
    // Scrolling moves the contents, not their size.
    assert!(
        p.engine
            .scroll_element_to(&p.dom, p.document, sc, 30.0, 50.0, None)
    );
    assert_eq!(size(&mut p, sc), Some((404.0, 208.0)));
    let offset = p.engine.geometry(&p.dom, p.document, sc, ScrollOffset);
    assert_eq!(
        offset.map(|g| (g.values[0], g.values[1])),
        Some((30.0, 50.0))
    );
    // The contents change size.
    p.dom.set_attribute(wide, "style", "height: 300px");
    assert_eq!(size(&mut p, sc), Some((404.0, 308.0)));
    p.dom
        .set_attribute(big, "style", "height: 50px; width: 60px");
    assert_eq!(size(&mut p, clip), Some((60.0, 50.0)));
    assert_eq!(size(&mut p, sc), Some((404.0, 308.0)));
    // The clip goes: its contents count for the scroll container.
    p.dom.set_attribute(clip, "style", "overflow: visible");
    p.dom
        .set_attribute(big, "style", "height: 50px; width: 600px");
    assert_eq!(size(&mut p, sc), Some((604.0, 308.0)));
    // Inline boxes and unrendered elements have none.
    let (sp, hidden) = (p.id("sp"), p.id("hidden"));
    assert_eq!(size(&mut p, sp), None);
    assert_eq!(size(&mut p, hidden), None);
}

#[test]
fn computed_values_of_frame_elements_follow_the_frame() {
    // The page's engine keeps serialized computed values of its frames'
    // elements too: they change with the frame's document, not with the
    // page's.
    let (mut p, doc) = outer_and_inner();
    let (a, b) = (p.id_in(doc, "a"), p.id_in(doc, "b"));
    let value = |p: &mut Page, n: NodeId, name: &str, layout: bool| {
        p.engine
            .computed_style_property(&p.dom, p.document, n, None, name, layout)
    };
    assert_eq!(value(&mut p, a, "height", true).as_deref(), Some("20px"));
    assert_eq!(value(&mut p, b, "width", true).as_deref(), Some("200px"));
    assert_eq!(value(&mut p, a, "display", false).as_deref(), Some("block"));
    let outer = p.work();
    p.dom
        .set_attribute(a, "style", "height: 31px; display: flex");
    assert_eq!(value(&mut p, a, "height", true).as_deref(), Some("31px"));
    assert_eq!(value(&mut p, a, "display", false).as_deref(), Some("flex"));
    // A rule of the frame's own sheet starts to match.
    let style = p.dom.create_html_element(doc, "style");
    let text = p.dom.create_text(doc, ".w { width: 77px !important }");
    p.dom.append_child(style, text).expect("append");
    let body = p.dom.parent(a).expect("body");
    p.dom.append_child(body, style).expect("append");
    assert_eq!(value(&mut p, b, "width", true).as_deref(), Some("200px"));
    p.dom.set_attribute(b, "class", "w");
    assert_eq!(value(&mut p, b, "width", true).as_deref(), Some("77px"));
    assert_eq!(value(&mut p, b, "width", false).as_deref(), Some("77px"));
    assert_eq!(p.work(), outer, "the page did nothing");
    // The page resizes the frame: percentages in the frame follow.
    p.dom.remove_attribute(b, "class");
    let f = p.id("f");
    p.dom.set_attribute(f, "style", "width: 100px");
    assert_eq!(value(&mut p, b, "width", true).as_deref(), Some("50px"));
    // Unrendered elements of the frame: styled by the frame's engine.
    let hidden = p.dom.create_html_element(doc, "p");
    p.dom
        .set_attribute(hidden, "style", "display: none; color: rgb(1, 2, 3)");
    let inner = p.dom.create_html_element(doc, "i");
    p.dom.append_child(hidden, inner).expect("append");
    p.dom.append_child(body, hidden).expect("append");
    assert_eq!(
        value(&mut p, inner, "color", false).as_deref(),
        Some("rgb(1, 2, 3)")
    );
    p.dom
        .set_attribute(hidden, "style", "display: none; color: rgb(4, 5, 6)");
    assert_eq!(
        value(&mut p, inner, "color", false).as_deref(),
        Some("rgb(4, 5, 6)")
    );
    assert_eq!(p.engine.hidden_resolves, 0, "not the page's engine");
}
