//! Incremental relayout and restyle compared with full ones over many
//! kinds of DOM mutations.

use std::cell::RefCell;
use std::rc::Rc;

use rustomium_dom::{Dom, Namespace, NodeId};
use rustomium_text::FontContext;

use crate::engine::Engine;
use crate::protocol::Viewport;

fn viewport(width: f32) -> Viewport {
    Viewport {
        width,
        height: 600.0,
        scale: 1.0,
        dark: false,
    }
}

pub(crate) struct Page {
    pub(crate) engine: Engine,
    pub(crate) dom: Dom,
    pub(crate) document: NodeId,
    fonts: Rc<RefCell<FontContext>>,
    scanned: Scanned,
}

/// The paint scans of a page so far, each of the changes only.
#[derive(Default)]
struct Scanned {
    memo: rustomium_layout::ScanMemo,
    boxes: std::collections::HashMap<NodeId, rustomium_layout::ShiftBox>,
    /// What the last frame showed (scanned in full).
    items: Vec<rustomium_layout::PaintedItem>,
}

impl Page {
    pub(crate) fn new(html: &str) -> Page {
        Page::with_shadow(html, None)
    }

    /// A page whose element `#host` gets a shadow tree parsed from `shadow`.
    fn with_shadow(html: &str, shadow: Option<&str>) -> Page {
        let mut dom = Dom::new();
        let document =
            rustomium_dom::parse_document(&mut dom, html, rustomium_dom::ParseOptions::default());
        if let Some(shadow) = shadow {
            let host = dom
                .descendants(document)
                .find(|&n| {
                    dom.element(n)
                        .is_some_and(|e| e.attribute("id") == Some("host"))
                })
                .expect("#host");
            let root = dom.attach_shadow_root(
                host,
                rustomium_dom::ShadowRootData::new(host, rustomium_dom::ShadowRootMode::Open),
            );
            let frag = rustomium_dom::parse_fragment(&mut dom, host, shadow);
            let kids: Vec<NodeId> = dom.children(frag).collect();
            for k in kids {
                dom.append_child(root, k).expect("append");
            }
        }
        // Every relayout is verified (the box tree of a partial build
        // against a full build, the fragments against a full layout).
        crate::style_check::force_on();
        crate::style_check::clear();
        let fonts = Rc::new(RefCell::new(FontContext::bundled_only()));
        let mut engine = Engine::new(fonts.clone(), viewport(800.0));
        engine.ensure_layout(&dom, document);
        Page {
            engine,
            dom,
            document,
            fonts,
            scanned: Scanned::default(),
        }
    }

    pub(crate) fn id(&self, id: &str) -> NodeId {
        self.dom
            .shadow_including_descendants(self.document)
            .into_iter()
            .find(|&n| {
                self.dom
                    .element(n)
                    .is_some_and(|e| e.attribute("id") == Some(id))
            })
            .unwrap_or_else(|| panic!("no #{id}"))
    }

    pub(crate) fn text_of(&self, id: &str) -> NodeId {
        let e = self.id(id);
        self.dom
            .children(e)
            .find(|&c| self.dom.element(c).is_none())
            .expect("text child")
    }

    pub(crate) fn element(&mut self, tag: &str, text: &str) -> NodeId {
        let e =
            self.dom
                .create_element(self.document, Some(Namespace::Html), None, tag, Vec::new());
        if !text.is_empty() {
            let t = self.dom.create_text(self.document, text);
            self.dom.append_child(e, t).expect("append");
        }
        e
    }

    /// Lays out incrementally and compares with a full layout (styles and
    /// geometry); returns how many formatting-context / block layouts were
    /// kept.
    pub(crate) fn check(&mut self, what: &str) -> usize {
        self.check_with(what, true)
    }

    /// [`Page::check`] of the layout only (`styles`: also of the styles).
    pub(crate) fn check_with(&mut self, what: &str, styles: bool) -> usize {
        let compare_styles = styles;
        let incremental = self.engine.ensure_layout(&self.dom, self.document).clone();
        let stats = self.engine.layout_stats();
        let (reports, _, layout_mismatches) = crate::style_check::reports();
        assert_eq!(layout_mismatches, 0, "{what}: {reports:#?}");
        let mut fresh = Engine::new(self.fonts.clone(), self.engine.viewport);
        // (Engine state the tests set.)
        fresh.frame_docs.clone_from(&self.engine.frame_docs);
        fresh.ratio_only.clone_from(&self.engine.ratio_only);
        let full = fresh.ensure_layout(&self.dom, self.document);
        if let Some(d) = rustomium_layout::first_difference(&incremental, full, &self.dom) {
            panic!(
                "{what}: incremental layout differs from a full one: {d}\nincremental:\n{}\nfull:\n{}",
                incremental.dump(&self.dom),
                full.dump(&self.dom)
            );
        }
        // The scan of what changed, put into the last one, is a full scan.
        let viewport = rustomium_layout::Rect::new(0.0, 0.0, 800.0, 600.0);
        let last = &mut self.scanned;
        let changes = incremental.paint_scan_changes(Some(viewport), &mut last.memo);
        let scan = incremental.paint_scan(Some(viewport));
        for n in &changes.gone {
            last.boxes.remove(n);
        }
        last.boxes
            .extend(changes.boxes.iter().map(|b| (b.node, *b)));
        let boxes = scan.boxes.iter().map(|b| (b.node, *b)).collect();
        assert_eq!(last.boxes, boxes, "{what}: boxes scanned");
        for item in &scan.items {
            assert!(
                changes.items.contains(item) || last.items.contains(item),
                "{what}: {item:?} is new and was not reported"
            );
        }
        last.items = scan.items;
        // Element boxes hold the engine's shared values (animations and
        // paint-only changes patch fragments by pointer). Except the table
        // box of a table with captions whose position, `z-index` or
        // transforms the anonymous wrapper box above it takes: it holds
        // values derived from the element's.
        let styles = self.engine.styles().expect("styles");
        let mut stack: Vec<(&rustomium_layout::Fragment, bool)> = incremental
            .root
            .children
            .iter()
            .map(|f| (f, false))
            .collect();
        while let Some((f, in_wrapper)) = stack.pop() {
            if let rustomium_layout::Fragment::Box(b) = f
                && let Some(n) = b.node
                && b.pseudo.is_none()
                && self.dom.element(n).is_some()
            {
                use rustomium_style::computed::StyleLookup;
                if let Some(s) = styles.element_styles(n) {
                    let p = &s.primary;
                    let derived = in_wrapper
                        && (p.position != rustomium_style::computed::Position::Static
                            || p.z_index.is_some()
                            || *p.transforms
                                != rustomium_style::computed::TransformValues::initial());
                    assert!(
                        derived || std::sync::Arc::ptr_eq(p, &b.style),
                        "{what}: the fragment of {n:?} <{}> holds another allocation (equal: {})",
                        self.dom
                            .element(n)
                            .map(|e| e.local_name.to_string())
                            .unwrap_or_default(),
                        **p == *b.style
                    );
                }
            }
            // (The anonymous wrapper box of a table with captions.)
            let wrapper = matches!(f, rustomium_layout::Fragment::Box(b) if b.node.is_none());
            stack.extend(f.children().iter().map(|c| (c, wrapper)));
        }
        // Styles too (a fresh engine resolves everything).
        let a = self.engine.styles().expect("styles");
        let b = fresh.styles().expect("styles");
        for n in self.dom.shadow_including_descendants(self.document) {
            if compare_styles && self.dom.element(n).is_some() {
                use rustomium_style::computed::StyleLookup;
                let (x, y) = (a.element_styles(n), b.element_styles(n));
                assert!(
                    x == y,
                    "{what}: styles of {n:?} {} ({}) differ: incremental {}, full {}",
                    rustomium_style::verify::element_label(&self.dom, n),
                    rustomium_style::verify::element_path(&self.dom, n),
                    x.map_or("unstyled".to_owned(), |s| format!(
                        "{:?}",
                        s.primary.display
                    )),
                    y.map_or("unstyled".to_owned(), |s| format!(
                        "{:?}",
                        s.primary.display
                    )),
                );
            }
        }
        // Painted from what is kept, it is what a full paint gives (the
        // engine compares). Frames are left out: those of the tests show
        // the page itself.
        let frames = std::mem::take(&mut self.engine.frame_docs);
        self.engine.paint(&self.dom, self.document);
        self.engine.frame_docs = frames;
        let (reports, ..) = crate::style_check::reports();
        let (_, paint_mismatches) = crate::style_check::paint_counts();
        assert_eq!(paint_mismatches, 0, "{what}: {reports:#?}");
        stats.kept_contexts + stats.kept_blocks
    }

    /// Paints: the runs (see `DisplayList::fold_run`) of the display list.
    fn runs(&mut self) -> Vec<std::sync::Arc<rustomium_gfx::DisplayList>> {
        fn walk(
            list: &rustomium_gfx::DisplayList,
            out: &mut Vec<std::sync::Arc<rustomium_gfx::DisplayList>>,
        ) {
            for item in list.items() {
                if let rustomium_gfx::DisplayItem::List(l) = item {
                    if l.is_run() {
                        out.push(l.clone());
                    }
                    walk(l, out);
                }
            }
        }
        let list = self.engine.paint(&self.dom, self.document).list;
        let mut out = Vec::new();
        walk(&list, &mut out);
        out
    }
}

const ARTICLE: &str = "<!doctype html><style>
body { margin: 8px; font: 16px sans-serif }
.box { border: 1px solid; padding: 4px; margin: 10px 0 }
.flex { display: flex; gap: 4px }
.flex > div { flex: 1 1 auto; border: 1px solid }
.grid { display: grid; grid-template-columns: 100px 1fr auto }
.fl { float: left; width: 120px }
.abs { position: absolute; top: 5px; right: 5px; width: 50px }
.rel { position: relative; top: 3px }
.fixed { position: fixed; bottom: 0; left: 0 }
.ib { display: inline-block; padding: 2px }
.wide { width: 300px }
.narrow { width: 100px }
.hidden { display: none }
.big { font-size: 24px }
.m { margin: 20px 0 30px }
.cq { container-type: inline-size; width: 400px }
@container (min-width: 300px) { .cqi { color: red; padding-left: 10px } }
</style>
<body>
<header id=h class=box>Header <a href=#>link</a></header>
<div id=main>
  <p id=p1>First paragraph with some text that is long enough to wrap onto a second line when the viewport is narrow enough for that.</p>
  <p id=p2>Second paragraph <span id=s1>with a span</span> and more text.</p>
  <div id=empty></div>
  <div id=nest class=m><div id=nest2><p id=p3 class=m>Nested margins</p></div></div>
  <div id=flex class=flex><div id=f1>One</div><div id=f2>Two two</div><div id=f3>Three</div></div>
  <div id=grid class=grid><div id=g1>A</div><div id=g2>B b b</div><div id=g3>C</div><div id=g4>D</div></div>
  <div id=floats><div id=fl class=fl>Float text</div><p id=beside>Text beside the float that flows around it for a while.</p></div>
  <div id=posbox class=rel>Relative <div id=abs class=abs>Abs</div></div>
  <ul id=list><li id=li1>One</li><li id=li2>Two</li></ul>
  <table id=table border=1><tr><td id=c1>Cell one</td><td id=c2>Cell two</td></tr><tr><td id=c3>Three</td><td>Four</td></tr></table>
  <p id=inl>Inline <span id=ib class=ib>block</span> content</p>
  <div id=cq class=cq><div id=cqi class=cqi>Container child</div></div>
</div>
<div id=fx class=fixed>Fixed footer</div>
</body>";

#[test]
fn text_edits_keep_the_rest() {
    let mut p = Page::new(ARTICLE);
    let t = p.text_of("p2");
    p.dom.replace_data(t, 0, 6, "Changed");
    let kept = p.check("text edit");
    assert!(kept > 5, "unchanged subtrees kept ({kept})");
    let t = p.text_of("p1");
    p.dom
        .replace_data(t, 0, 5, "A much longer replacement making more lines");
    p.check("text edit that adds a line");
    let t = p.text_of("f2");
    p.dom.replace_data(t, 0, 3, "Flex item grows quite a lot");
    p.check("flex item text");
    let t = p.text_of("g2");
    p.dom.replace_data(t, 0, 1, "Grid item text");
    p.check("grid item text");
    let t = p.text_of("c1");
    p.dom.replace_data(t, 0, 4, "Table cell with longer text");
    p.check("table cell text");
    let t = p.text_of("fl");
    p.dom
        .replace_data(t, 0, 5, "Taller float with more text inside it");
    p.check("float text");
    let t = p.text_of("beside");
    p.dom.replace_data(t, 0, 4, "Words");
    p.check("text beside a float");
    let t = p.text_of("abs");
    p.dom.replace_data(t, 0, 3, "Abspos text");
    p.check("abspos text");
    let t = p.text_of("fx");
    p.dom.replace_data(t, 0, 5, "Still fixed");
    p.check("fixed text");
}

#[test]
fn insertions_and_removals() {
    let mut p = Page::new(ARTICLE);
    let p2 = p.id("p2");
    let span = p.element("span", " inserted span ");
    let s1 = p.id("s1");
    p.dom.insert_before(p2, span, Some(s1)).expect("insert");
    p.check("span inserted in a paragraph");
    let main = p.id("main");
    let para = p.element("p", "A new paragraph");
    let nest = p.id("nest");
    p.dom.insert_before(main, para, Some(nest)).expect("insert");
    p.check("paragraph inserted");
    p.dom.remove(para);
    p.check("paragraph removed");
    let list = p.id("list");
    let li = p.element("li", "Zero");
    let li1 = p.id("li1");
    p.dom.insert_before(list, li, Some(li1)).expect("insert");
    p.check("list item inserted (markers renumber)");
    let flex = p.id("flex");
    let item = p.element("div", "Four");
    p.dom.append_child(flex, item).expect("append");
    p.check("flex item appended");
    let grid = p.id("grid");
    let g = p.element("div", "E");
    p.dom.append_child(grid, g).expect("append");
    p.check("grid item appended");
    let empty = p.id("empty");
    let t = p.dom.create_text(p.document, "now has text");
    p.dom.append_child(empty, t).expect("append");
    p.check("empty block gets text");
    p.dom.remove(t);
    p.check("block empty again");
    let fl = p.id("fl");
    p.dom.remove(fl);
    p.check("float removed");
    let abs = p.id("abs");
    p.dom.remove(abs);
    p.check("abspos removed");
}

#[test]
fn style_changes() {
    let mut p = Page::new(ARTICLE);
    let cases: &[(&str, &str, &str)] = &[
        ("p1", "class", "wide"),
        ("p1", "class", "narrow big"),
        ("nest", "class", ""),
        ("nest2", "class", "m"),
        ("p3", "class", ""),
        ("empty", "class", "box"),
        ("f1", "class", "wide"),
        ("g1", "class", "big"),
        ("fl", "class", "fl big"),
        ("posbox", "class", ""),
        ("abs", "style", "top:50px"),
        ("ib", "class", "ib wide"),
        ("s1", "class", "big"),
        ("s1", "class", "hidden"),
        ("li2", "class", "hidden"),
        ("c2", "class", "wide"),
        ("cq", "style", "width: 200px"),
        ("cq", "style", "width: 500px"),
        ("main", "style", "padding-top: 1px"),
        ("h", "class", "box fixed"),
        ("fx", "class", ""),
    ];
    for &(id, attr, value) in cases {
        let e = p.id(id);
        p.dom.set_attribute(e, attr, value);
        p.check(&format!("#{id} {attr}={value:?}"));
    }
}

#[test]
fn viewport_changes_keep_fixed_size_subtrees() {
    let mut p = Page::new(ARTICLE);
    p.engine.viewport = viewport(500.0);
    p.engine.invalidate_style();
    let kept = p.check("narrower viewport");
    eprintln!("viewport stats {:?}", p.engine.layout_stats());
    assert!(kept > 0, "fixed-width subtrees are kept ({kept})");
    p.engine.viewport = viewport(1200.0);
    p.engine.invalidate_style();
    p.check("wider viewport");
}

#[test]
fn unchanged_relayout_keeps_everything() {
    let mut p = Page::new(ARTICLE);
    p.engine.invalidate_layout();
    p.check("nothing changed");
    let stats = p.engine.layout_stats();
    assert_eq!(stats.laid_out, 0, "{stats:?}");
}

#[test]
fn margin_collapsing_through_kept_blocks() {
    let mut p = Page::new(
        "<!doctype html><style>div{margin:10px 0} .t{margin-top:40px} .n{margin-top:-15px} .b{border-top:1px solid}</style>
        <body><div id=a><div id=b><div id=c><p id=p>x</p></div></div><div id=e></div><div id=f>tail</div></div><div id=g>after</div></body>",
    );
    for (id, class) in [
        ("c", "t"),
        ("b", "n"),
        ("a", "b"),
        ("e", "t"),
        ("p", "n"),
        ("f", "t b"),
        ("c", ""),
        ("e", "b"),
    ] {
        let e = p.id(id);
        p.dom.set_attribute(e, "class", class);
        p.check(&format!("#{id}.{class}"));
        let g = p.id("g");
        let t = p.dom.first_child(g).expect("text");
        p.dom.replace_data(t, 0, 1, "A");
        p.check(&format!("after #{id}.{class}: text edit elsewhere"));
    }
}

#[test]
fn shadow_dom_slots() {
    let mut p = Page::with_shadow(
        "<!doctype html><body><div id=host><span id=l1 slot=a>light one</span><span id=l2>light two</span></div><p id=after>after</p></body>",
        Some(
            "<style>slot{display:block;border:1px solid} ::slotted(span){color:red} :host(.big){font-size:30px}</style><p id=sp>Shadow</p><slot name=a id=sa></slot><slot id=sd>fallback</slot>",
        ),
    );
    let l2 = p.id("l2");
    p.dom.set_attribute(l2, "slot", "a");
    p.check("light child moved to another slot");
    let host = p.id("host");
    p.dom.set_attribute(host, "class", "big");
    p.check(":host class");
    let span = p.element("span", "new light");
    p.dom.append_child(host, span).expect("append");
    p.check("light child added");
    let t = p.text_of("sp");
    p.dom.replace_data(t, 0, 6, "Shadow text changed");
    p.check("shadow text");
    let sa = p.id("sa");
    p.dom.set_attribute(sa, "name", "b");
    p.check("slot renamed");
    let t = p.text_of("after");
    p.dom.replace_data(t, 0, 5, "outside");
    p.check("text outside the host");
}

/// A paint-only change of the shadow tree above a slot (a colour) keeps
/// the layout; the slotted light text inherits it from the slot, not from
/// its parent in the DOM (the host): the kept text kept the old colour.
#[test]
fn slotted_text_follows_a_paint_only_change_above_its_slot() {
    let mut p = Page::with_shadow(
        "<!doctype html><body><div id=host>light text</div></body>",
        Some("<div id=wrap><slot></slot></div>"),
    );
    let wrap = p.id("wrap");
    p.dom.set_attribute(wrap, "style", "color: green");
    p.check("colour above the slot");
    p.dom.set_attribute(wrap, "style", "color: blue");
    p.check("colour changed again");
}

/// The table box of a table with a caption holds the element's shared
/// values (the wrapper takes position, `z-index` and transforms; with none
/// of them set there is nothing to derive), also when the table is not a
/// `<table>`, so paint-only changes patch it by pointer. (Fuzz seed 68: a
/// caption inserted into an inline-table `<p>`.)
#[test]
fn captioned_tables_hold_the_shared_values() {
    let mut p = Page::new(
        "<!doctype html><body><p id=p style='display: inline-table'>cell<caption>cap</caption></p>\
         <table id=t><caption>cap</caption><tr><td>cell</td></tr></table></body>",
    );
    let (para, table) = (p.id("p"), p.id("t"));
    let cap = p.element("caption", "inserted");
    p.dom.append_child(para, cap).expect("append");
    p.check("caption inserted");
    for e in [para, table] {
        p.dom
            .set_attribute(e, "style", "display: inline-table; background: green");
        p.check("paint-only change");
        p.dom.set_attribute(
            e,
            "style",
            "display: inline-table; background: green; position: relative",
        );
        p.check("positioned: the wrapper takes the position");
        p.dom
            .set_attribute(e, "style", "display: table; color: blue");
        p.check("static again");
    }
}

/// A block kept while its formatting context had no floats still notes
/// its contents' float queries: the list laid out around it records them,
/// and keeps its layout only while every float ends above them. (Fuzz seed
/// 115: the first item's outside marker stayed at the start of the line
/// when a float came to overhang it.)
#[test]
fn kept_blocks_pass_their_float_queries_on() {
    let mut p = Page::new(
        "<!doctype html><body style='font: 14px sans-serif'><div id=top>lead</div>\
         <ol id=ol><li></li><li>second <span id=s>x</span></li><li>third</li></ol></body>",
    );
    // The list relays out, its first item is kept (no floats).
    let s = p.text_of("s");
    p.dom.replace_data(s, 0, 1, "y");
    p.check("second item changed");
    // A float overhangs the first item only: the list is not kept.
    let top = p.id("top");
    let float = p.element("div", "");
    p.dom
        .set_attribute(float, "style", "float: left; width: 60px; height: 20px");
    p.dom.append_child(top, float).expect("append");
    p.check("float above the list");
}

/// The width of a select follows its options' text, also text in hidden
/// elements inside them: no layout is kept. (Fuzz seed 481.)
#[test]
fn selects_follow_hidden_text_in_their_options() {
    let mut p = Page::new(
        "<!doctype html><body><p>pick <select><option id=o>one</option>\
         <option id=h style='display: none'>two</option></select></p></body>",
    );
    let o = p.id("o");
    let dialog = p.element("dialog", "a longer label");
    p.dom.append_child(o, dialog).expect("append");
    p.check("hidden text inserted into an option");
    let h = p.id("h");
    let t = p.dom.first_child(h).expect("text");
    p.dom.replace_data(t, 0, 3, "an even longer label");
    p.check("text of a hidden option");
}

#[test]
fn container_size_changes() {
    let mut p = Page::new(
        "<!doctype html><style>.c{container-type:inline-size} .w{width:250px} @container (min-width:300px){.i{padding:20px;color:green}} @container (max-width:299px){.i{font-size:30px}}</style><body><div id=c class=c><div id=i class=i>Child</div></div><div id=o class=c><div class=i>Other</div></div></body>",
    );
    let c = p.id("c");
    p.dom.set_attribute(c, "class", "c w");
    p.check("container narrowed");
    p.dom.set_attribute(c, "class", "c");
    p.check("container widened");
    let i = p.id("i");
    let t = p.dom.first_child(i).expect("text");
    p.dom.replace_data(t, 0, 5, "Changed child");
    p.check("text in a container");
}

#[test]
fn floats_growing_into_kept_blocks() {
    let mut p = Page::new(
        "<!doctype html><style>#fl{float:left;width:100px;height:20px} .tall{height:200px!important} .none{display:none}</style><body><div id=w><div id=fl></div><p id=p0>first</p><div id=a><div id=bfc style=overflow:hidden>BFC beside</div></div><div id=b><p id=p1>text that wraps around the float when it is tall enough to reach here</p><div id=cl style=clear:left>cleared</div></div></div></body>",
    );
    let fl = p.id("fl");
    for class in ["tall", "", "none", "tall", ""] {
        p.dom.set_attribute(fl, "class", class);
        p.check(&format!("float .{class}"));
        let t = p.text_of("p0");
        p.dom.replace_data(t, 0, 1, "F");
        p.check(&format!("float .{class}, then a text edit above"));
    }
}

#[test]
fn kept_fragments_hold_the_current_values() {
    let mut p = Page::new(ARTICLE);
    let p2 = p.id("p2");
    // Paint-only: the layout is kept and its fragments patched.
    p.dom.set_attribute(p2, "style", "background-color: yellow");
    p.check("paint-only change");
    // Back, with a relayout elsewhere: #p2 is unchanged since the last
    // full layout, in a new allocation.
    p.dom.remove_attribute(p2, "style");
    let t = p.text_of("p1");
    p.dom.replace_data(t, 0, 1, "Q");
    p.check("value restored, text edit elsewhere");
    p.engine.invalidate_style();
    p.check("full restyle");
}

/// Runs `f` with restyle/relayout verification on and returns the
/// mismatch reports it produced.
fn verified(f: impl FnOnce()) -> Vec<String> {
    crate::style_check::force_on();
    crate::style_check::clear();
    f();
    crate::style_check::reports().0
}

#[test]
fn transition_ending_before_an_incremental_restyle() {
    // A transition ends while the DOM changes elsewhere: the next restyle
    // is incremental and does not visit the transitioned element, whose
    // last sampled (mid-transition) value must not stay.
    let reports = verified(|| {
        let mut p = Page::new(
            "<style>#t { opacity: 1; transition: opacity 100ms linear }
             #t.off { opacity: 0 }</style>
             <div id=t>fading</div><section><div id=other>x</div></section>",
        );
        let t = p.id("t");
        p.dom.set_attribute(t, "class", "off");
        p.engine.tick_animations(&p.dom, p.document, 0.0);
        p.engine.paint(&p.dom, p.document);
        p.engine.tick_animations(&p.dom, p.document, 50.0);
        p.engine.paint(&p.dom, p.document);
        // An unrelated change, then a frame past the end.
        let other = p.id("other");
        p.dom.set_attribute(other, "data-x", "1");
        p.engine.tick_animations(&p.dom, p.document, 500.0);
        p.engine.paint(&p.dom, p.document);
        use rustomium_style::computed::StyleLookup;
        let opacity = p
            .engine
            .styles()
            .and_then(|s| s.element_styles(t))
            .map(|s| s.primary.opacity);
        assert_eq!(opacity, Some(0.0), "the transition's end value");
    });
    assert!(reports.is_empty(), "{reports:#?}");
}

#[test]
fn text_follows_animated_and_patched_styles() {
    // An animation patches the paragraph's transform in place, then a
    // paint-only class change keeps the layout: the text fragments must
    // hold the paragraph's values as a full layout does.
    let reports = verified(|| {
        let mut p = Page::new(
            "<style>@keyframes slide { from { translate: -200% } to { translate: 200% } }
             #p { animation: slide 1s linear infinite }
             #p.hi { background-color: yellow }</style>
             <p id=p>Some text<div>block</div></p>",
        );
        let el = p.id("p");
        for t in [0.0, 100.0, 200.0] {
            p.engine.tick_animations(&p.dom, p.document, t);
            p.engine.paint(&p.dom, p.document);
        }
        p.dom.set_attribute(el, "class", "hi");
        p.engine.paint(&p.dom, p.document);
    });
    assert!(reports.is_empty(), "{reports:#?}");
}

#[test]
fn custom_element_definition_restyles() {
    // `customElements.define()` upgrading elements already in the page
    // makes `:defined` match: their styles must follow.
    let reports = verified(|| {
        let mut p = Page::new(
            "<style>x-card:not(:defined) { display: none } x-card { display: block; color: red }</style>
             <x-card id=c>card</x-card><p>after</p>",
        );
        let c = p.id("c");
        p.dom
            .set_custom_element_state(c, rustomium_dom::CustomElementState::Undefined);
        p.engine.invalidate_style();
        p.engine.paint(&p.dom, p.document);
        p.dom
            .set_custom_element_state(c, rustomium_dom::CustomElementState::Custom);
        p.engine.paint(&p.dom, p.document);
        use rustomium_style::computed::StyleLookup;
        let display = p
            .engine
            .styles()
            .and_then(|s| s.element_styles(c))
            .map(|s| s.primary.display);
        assert_ne!(
            display,
            Some(rustomium_style::computed::Display::None),
            "defined: shown"
        );
    });
    assert!(reports.is_empty(), "{reports:#?}");
}

#[test]
fn hover_restyles_only_what_it_reaches() {
    use crate::element_state::ElementState;
    use rustomium_style::computed::StyleLookup;
    const STYLES: &str = "<style>
        a { color: blue; text-decoration: none }
        a:hover { text-decoration: underline; color: red }
        .menu:hover .item { font-weight: bold }
        li:not(:hover) { padding-left: 1px }
        button:active { color: green }
        </style>";
    let body = "<ul class=menu id=menu><li id=l1><a id=a1 href=#>one</a></li>
        <li id=l2 class=item><a id=a2 href=#>two</a></li></ul>
        <p id=p><a id=a3 href=#>three</a> <button id=b>press</button></p>";
    // Each step: the state set incrementally gives the styles of a fresh
    // engine resolving everything with that state.
    let run = |extra: &str, expect_scoped: bool| {
        let reports = verified(|| {
            let mut p = Page::new(&format!("{STYLES}{extra}{body}"));
            let (a1, a2, a3, b) = (p.id("a1"), p.id("a2"), p.id("a3"), p.id("b"));
            let steps = [
                ElementState {
                    hover: Some(a1),
                    active: None,
                },
                ElementState {
                    hover: Some(a2),
                    active: None,
                },
                ElementState {
                    hover: Some(a3),
                    active: None,
                },
                ElementState {
                    hover: Some(b),
                    active: Some(b),
                },
                ElementState {
                    hover: Some(b),
                    active: None,
                },
                ElementState {
                    hover: None,
                    active: None,
                },
            ];
            for (i, state) in steps.into_iter().enumerate() {
                let generation = p.engine.style_generation();
                assert!(p.engine.set_element_state_scoped(&mut p.dom, state));
                assert_eq!(
                    p.engine.style_generation() == generation,
                    expect_scoped,
                    "step {i}: scoped restyle"
                );
                p.engine.ensure_layout(&p.dom, p.document);
                let mut fresh = Engine::new(p.fonts.clone(), p.engine.viewport);
                fresh.set_element_state(state);
                fresh.ensure_layout(&p.dom, p.document);
                let (x, y) = (
                    p.engine.styles().expect("styles"),
                    fresh.styles().expect("styles"),
                );
                for n in p.dom.descendants(p.document) {
                    if p.dom.element(n).is_some() {
                        assert!(
                            x.element_styles(n) == y.element_styles(n),
                            "step {i}: styles of {n:?} differ ({extra})"
                        );
                    }
                }
            }
            // The underline follows the pointer.
            let a3 = p.id("a3");
            p.engine.set_element_state_scoped(
                &mut p.dom,
                ElementState {
                    hover: Some(a3),
                    active: None,
                },
            );
            p.engine.ensure_layout(&p.dom, p.document);
            let s = p.engine.styles().expect("styles");
            let deco = |n| s.element_styles(n).map(|s| s.primary.text_decoration_line);
            assert_ne!(deco(a3), deco(p.id("a1")));
        });
        assert!(reports.is_empty(), "{extra}: {reports:#?}");
    };
    run("", true);
    // `:has()`: its invalidation re-checks the ancestors of what changed.
    run(
        "<style>ul:has(a:hover) { outline: 1px solid } p:has(:active) a { color: navy }</style>",
        true,
    );
    // The state of an earlier sibling: everything.
    run("<style>li:hover + li { color: gray }</style>", false);
}

#[test]
fn hover_inside_shadow_trees() {
    use crate::element_state::ElementState;
    use rustomium_style::computed::StyleLookup;
    let reports = verified(|| {
        let mut p = Page::with_shadow(
            "<style>#host:hover { color: red } .menu:hover p { margin-left: 3px }</style>
             <div class=menu><div id=host>light <span id=light>slotted</span></div></div>
             <p id=after>after</p>",
            Some(
                "<style>a:hover { text-decoration: underline } .bar:hover b { color: green }</style>
                 <div class=bar><a id=inner href=#>inner <b id=bold>b</b></a></div><slot></slot>",
            ),
        );
        let ids = ["inner", "bold", "light", "after", "host"];
        for (i, id) in ids.iter().chain([&"inner"]).enumerate() {
            let state = ElementState {
                hover: Some(p.id(id)),
                active: None,
            };
            let generation = p.engine.style_generation();
            p.engine.set_element_state_scoped(&mut p.dom, state);
            assert_eq!(p.engine.style_generation(), generation, "step {i}: scoped");
            p.engine.ensure_layout(&p.dom, p.document);
            let mut fresh = Engine::new(p.fonts.clone(), p.engine.viewport);
            fresh.set_element_state(state);
            fresh.ensure_layout(&p.dom, p.document);
            let (x, y) = (
                p.engine.styles().expect("styles"),
                fresh.styles().expect("styles"),
            );
            for n in p.dom.shadow_including_descendants(p.document) {
                if p.dom.element(n).is_some() {
                    assert!(
                        x.element_styles(n) == y.element_styles(n),
                        "step {i} ({id}): styles of {n:?} differ"
                    );
                }
            }
        }
    });
    assert!(reports.is_empty(), "{reports:#?}");
}

#[test]
fn transitions_starting_and_ending_restyle_only_their_elements() {
    // A transition starts, runs and ends on one element of a long page:
    // the restyles it needs visit that element, not the whole document
    // (and match what a full restyle computes).
    let reports = verified(|| {
        let mut html = String::from(
            "<style>#t { opacity: 1; transition: opacity 100ms linear }
             #t.off { opacity: 0 } .wide { width: 10px }</style><div id=t>fading</div>",
        );
        for i in 0..200 {
            html.push_str(&format!("<p class=wide>paragraph {i}</p>"));
        }
        let mut p = Page::new(&html);
        let t = p.id("t");
        let generation = p.engine.style_generation();
        p.dom.set_attribute(t, "class", "off");
        for now in [0.0, 50.0, 500.0] {
            p.engine.tick_animations(&p.dom, p.document, now);
            p.engine.paint(&p.dom, p.document);
        }
        assert_eq!(
            p.engine.style_generation(),
            generation,
            "the transition restyled the whole document"
        );
        use rustomium_style::computed::StyleLookup;
        let opacity = p
            .engine
            .styles()
            .and_then(|s| s.element_styles(t))
            .map(|s| s.primary.opacity);
        assert_eq!(opacity, Some(0.0), "the transition's end value");
    });
    assert!(reports.is_empty(), "{reports:#?}");
}

/// What the passes over a layout that look for a few boxes found (the
/// scroll containers with their offsets, the size containers, the image
/// URLs), and the layout itself.
fn found(engine: &mut Engine, dom: &Dom, document: NodeId) -> String {
    let tree = engine.ensure_layout(dom, document);
    assert_eq!(tree.stale_fragment_kinds(), None);
    let scrollers: Vec<String> = rustomium_layout::scroll_containers(tree)
        .iter()
        .map(|c| format!("{:?} {:?} {:?}", c.node, c.offset, c.max))
        .collect();
    let mut containers: Vec<String> = rustomium_layout::container_sizes(tree)
        .iter()
        .map(|(n, s)| format!("{n:?} {s:?}"))
        .collect();
    containers.sort();
    let images = rustomium_paint::css_image_urls(tree);
    format!(
        "scrollers {scrollers:?}\ncontainers {containers:?}\nimages {images:?}\n{}",
        tree.dump(dom)
    )
}

#[test]
fn passes_over_a_relayout_find_what_changes_add_and_remove() {
    // Passes that look for transformed, sticky, scrolled, container and
    // image boxes skip the subtrees whose (kept) child lists remember
    // none: a change that adds or removes one, deep inside otherwise
    // unchanged subtrees, must be seen.
    let reports = verified(|| {
        let mut sections = String::new();
        for i in 0..6 {
            sections.push_str(&format!(
                "<section id=s{i}><div class=box><p>Paragraph {i} <span id=sp{i}>span</span></p><div id=d{i} class=inner><div id=e{i} class=leaf>leaf {i}</div></div></div></section>"
            ));
        }
        let mut p = Page::new(&format!(
            "<!doctype html><style>
               body {{ margin: 0 }} .box {{ padding: 2px }} .leaf {{ height: 30px }}
               .t {{ transform: translate(7px, 3px) rotate(10deg) }}
               .t2 {{ transform: scale(2) }}
               .st {{ position: sticky; top: 5px }}
               .sc {{ overflow: auto; height: 20px }}
               .cq {{ container-type: inline-size }}
               @container (min-width: 100px) {{ .leaf {{ padding-left: 9px }} }}
               .bg {{ background-image: url(a.png) }} .mask {{ mask-image: url(m.png) }}
               #tall {{ height: 2000px }}
             </style>{sections}<div id=tall></div>"
        ));
        let compare = |p: &mut Page, what: &str| {
            // (`check` compares with an engine that scrolled nothing.)
            if p.engine.element_scroll.is_empty() {
                p.check(what);
            }
            let kept = found(&mut p.engine, &p.dom, p.document);
            let mut fresh = Engine::new(p.fonts.clone(), p.engine.viewport);
            fresh.scroll = p.engine.scroll;
            fresh.element_scroll.clone_from(&p.engine.element_scroll);
            let full = found(&mut fresh, &p.dom, p.document);
            assert_eq!(kept, full, "{what}");
        };
        compare(&mut p, "plain");
        // Each kind appears deep in one section, changes, moves to
        // another section and goes away.
        for (class, other) in [
            ("t", "t2"),
            ("st", "st t"),
            ("sc", "sc bg"),
            ("cq", "cq sc"),
            ("bg", "mask"),
            ("t st sc cq bg", "leaf"),
        ] {
            let (d1, d4, e2) = (p.id("d1"), p.id("d4"), p.id("e2"));
            p.dom.set_attribute(d1, "class", &format!("inner {class}"));
            compare(&mut p, &format!("{class} added"));
            p.dom.set_attribute(d1, "class", &format!("inner {other}"));
            compare(&mut p, &format!("{class} changed to {other}"));
            p.dom.set_attribute(d4, "class", &format!("inner {class}"));
            p.dom.set_attribute(e2, "class", &format!("leaf {class}"));
            compare(&mut p, &format!("{class} added elsewhere"));
            // Scrolled: the page, and the boxes if they scroll.
            p.engine.scroll = (0.0, 40.0);
            p.engine
                .scroll_element_to(&p.dom, p.document, d4, 0.0, 12.0, None);
            compare(&mut p, &format!("{class} scrolled"));
            p.dom.set_attribute(d1, "class", "inner");
            compare(&mut p, &format!("{class} removed"));
            p.dom.set_attribute(d4, "class", "inner");
            p.dom.set_attribute(e2, "class", "leaf");
            p.engine.scroll = (0.0, 0.0);
            compare(&mut p, &format!("{class} removed everywhere"));
            // (The engine forgets the offsets of boxes that are gone with
            // the next scroll; here by hand.)
            p.engine
                .scroll_element_to(&p.dom, p.document, d4, 0.0, 0.0, None);
            p.engine.element_scroll.clear();
            // A text edit elsewhere: everything else is kept.
            let t = p.text_of("sp5");
            p.dom.replace_data(t, 0, 1, "S");
            compare(&mut p, &format!("{class}: text edit"));
            p.dom.replace_data(t, 0, 1, "s");
        }
    });
    assert!(reports.is_empty(), "{reports:#?}");
}

/// An empty block whose margins collapse through it, after an absolutely
/// positioned sibling, once the paragraph before their parent goes
/// (css/CSS2/margin-padding-clear/margin-bottom-103.xht under the
/// mutation checker).
#[test]
fn collapsed_through_block_after_a_removal() {
    let html = "<!doctype html><style>div { position: relative; width: 2in }
        #div1 { border-bottom: 3px solid red; position: absolute; width: 100% }
        #div2 { margin-bottom: 50% } #div3 { border-bottom: 3px solid black; margin-top: -1in }</style>
        <body><p id=p>Test passes if there is no red.</p>
        <div id=wrapper><div id=div1></div><div id=div2></div><div id=div3></div></div></body>";
    for id in ["p", "wrapper", "div1", "div2", "div3"] {
        let mut p = Page::new(html);
        let n = p.id(id);
        let parent = p.dom.parent(n).expect("parent");
        let next = p.dom.next_sibling(n);
        p.dom.remove(n);
        p.check(&format!("#{id} removed"));
        p.dom.insert_before(parent, n, next).expect("insert");
        p.check(&format!("#{id} inserted again"));
    }
}

/// Writes `decls` into the `style` attribute of `el` as the CSSOM does
/// (the parsed declarations kept with the element).
fn set_inline_style(dom: &mut Dom, el: NodeId, decls: &[(&str, &str, bool)]) {
    use rustomium_style::inline_style::{InlineDeclaration, InlineStyle};
    let decls = decls
        .iter()
        .map(|&(n, v, i)| {
            let mut d = InlineDeclaration::new(n.into(), v.into(), i);
            d.parsed = rustomium_style::stylesheet::parse_inline_declaration(n, v, i);
            d
        })
        .collect();
    let style = InlineStyle::new(decls);
    let text = style.text().to_owned();
    style.store(dom, el);
    let e = dom.style_attribute_mut(el).expect("element");
    match e
        .attributes
        .iter_mut()
        .find(|a| a.namespace.is_none() && &*a.local_name == "style")
    {
        Some(a) => a.value = text,
        None => e
            .attributes
            .push(rustomium_dom::Attribute::new("style", &text)),
    }
}

#[test]
fn cssom_inline_styles_restyle_like_style_attributes() {
    let mut p = Page::new(
        "<style>.a { color: red; --v: 3px } .a > span { margin-left: var(--v) }</style>\
         <div id=a class=a style='width: 50px'><span id=b>x</span></div><p id=c>y</p>",
    );
    let (a, c) = (p.id("a"), p.id("c"));
    for i in 0..4 {
        set_inline_style(
            &mut p.dom,
            a,
            &[
                ("width", "50px", false),
                ("transform", &format!("rotate({i}deg)"), false),
                ("color", "blue", i % 2 == 0),
                ("--v", &format!("{i}px"), false),
            ],
        );
        set_inline_style(&mut p.dom, c, &[("opacity", &format!("0.{i}"), false)]);
        p.check(&format!("frame {i}"));
    }
    // An attribute set otherwise: the kept parse is stale.
    p.dom.set_attribute(a, "style", "color: green; width: 10px");
    p.check("setAttribute");
    set_inline_style(&mut p.dom, a, &[("display", "none", false)]);
    p.check("display: none");
    set_inline_style(&mut p.dom, a, &[]);
    p.check("emptied");
    // Selectors that read the attribute.
    let mut p = Page::new(
        "<style>[style*=red] + p { color: red } div[style] { padding: 3px }</style>\
         <div id=a>x</div><p id=c>y</p>",
    );
    let a = p.id("a");
    set_inline_style(&mut p.dom, a, &[("color", "red", false)]);
    p.check("matches");
    set_inline_style(&mut p.dom, a, &[("color", "blue", false)]);
    p.check("no longer matches");
    let (reports, style_mismatches, _) = crate::style_check::reports();
    assert_eq!(style_mismatches, 0, "{reports:#?}");
}

#[test]
fn kept_stacking_contexts_paint_as_a_full_paint_does() {
    let mut p = Page::new(
        "<style>.t { transform: rotate(5deg); width: 40px; height: 10px; background: red }\
         .z { position: relative; z-index: 2; opacity: 0.5 }</style>\
         <div class=t id=a>a</div><div class=z id=b><span>b</span><div class=t>c</div>\
         <p>1<p>2<p>3<p>4<p>5<p>6<p>7<p>8<p>9<p>10<p>11<p>12<p>13<p>14<p>15<p>16<p>17</div>\
         <p id=c>d</p>",
    );
    let (a, b) = (p.id("a"), p.id("b"));
    for i in 0..8 {
        set_inline_style(
            &mut p.dom,
            a,
            &[
                ("transform", &format!("rotate({i}deg)"), false),
                ("color", if i % 3 == 0 { "red" } else { "blue" }, false),
            ],
        );
        if i == 5 {
            p.dom.set_attribute(b, "class", "");
        }
        p.engine.paint(&p.dom, p.document);
    }
    let (checks, mismatches) = crate::style_check::paint_counts();
    let (reports, ..) = crate::style_check::reports();
    assert!(checks >= 8, "{checks}");
    assert_eq!(mismatches, 0, "{reports:#?}");
    // (`#b` is kept while only `#a` changes.)
    let stats = p.engine.paint_cache.stats();
    assert!(stats.hits >= 4, "{stats:?}");
}

/// Content in the flow that did not change paints as the same runs, and
/// what is painted is what a full paint gives.
#[test]
fn unchanged_flow_is_painted_from_kept_runs() {
    let mut html = String::from(
        "<style>p { background: #eee; margin: 2px } .f { float: left; width: 30px }\
         .x { display: flex } .fixed { background: url(a.png) fixed, #ddd }</style><body>",
    );
    for i in 0..60 {
        html += &format!(
            "<div id=d{i}><p id=p{i}>text <b>{i}</b> and <i>more</i><p>second<div class=f>fl</div>\
             <div class=x><span>a</span><span>b</span></div></div>"
        );
    }
    let mut p = Page::new(&html);
    let same = |a: &[std::sync::Arc<rustomium_gfx::DisplayList>],
                b: &[std::sync::Arc<rustomium_gfx::DisplayList>]| {
        b.iter()
            .filter(|r| a.iter().any(|o| std::sync::Arc::ptr_eq(o, r)))
            .count()
    };
    let first = p.runs();
    assert!(first.len() > 20, "{}", first.len());
    let again = p.runs();
    assert_eq!(same(&first, &again), first.len());
    // A colour: only the runs with it are new.
    let mid = p.id("p30");
    set_inline_style(&mut p.dom, mid, &[("color", "red", false)]);
    p.check("colour");
    let after = p.runs();
    // (So does the scan for the performance timeline.)
    let changes = {
        let tree = p.engine.ensure_layout(&p.dom, p.document);
        p.scanned.memo.clear();
        tree.paint_scan_changes(None, &mut p.scanned.memo);
        set_inline_style(&mut p.dom, mid, &[("color", "lime", false)]);
        let tree = p.engine.ensure_layout(&p.dom, p.document);
        tree.paint_scan_changes(None, &mut p.scanned.memo)
    };
    assert!(changes.boxes.len() < 80, "{}", changes.boxes.len());
    p.scanned = Scanned::default();
    let changed = after.len() - same(&again, &after);
    assert!((1..=4).contains(&changed), "{changed} of {}", after.len());
    // A new block above the others at the same places, one removed.
    let (d59, d58) = (p.id("d59"), p.id("d58"));
    let parent = p.dom.parent(d59).unwrap();
    p.dom.remove_child(parent, d58).unwrap();
    p.check("removed");
    let e = p.element("p", "new");
    p.dom.insert_before(parent, e, Some(d59)).unwrap();
    p.check("inserted");
    let d0 = p.id("d0");
    let e = p.element("p", "first");
    p.dom.insert_before(parent, e, Some(d0)).unwrap();
    p.check("all moved");
    let p10 = p.id("p10");
    p.dom.set_attribute(p10, "class", "fixed");
    p.check("fixed background");
    p.engine.scroll = (0.0, 200.0);
    p.check("scrolled");
    let before = p.runs();
    p.dom.set_attribute(p10, "class", "");
    p.check("fixed background gone");
    let after = p.runs();
    assert!(after.len() - same(&before, &after) <= 4);
    let (_, mismatches) = crate::style_check::paint_counts();
    assert_eq!(mismatches, 0);
}

/// Inline SVG is rendered again only when something it is drawn from
/// changed.
#[test]
fn unchanged_inline_svg_is_not_rendered_again() {
    let mut p = Page::new(
        "<style>#s { color: red } .big circle { r: 4px }</style>\
         <svg width=0 height=0><defs><g id=shape><rect id=r width=5 height=5 /></g></defs></svg>\
         <svg id=s width=20 height=20><use href=#shape /><circle id=c r=2 fill=currentColor /></svg>\
         <svg width=20 height=20><circle r=3 /></svg><p id=t>text</p>",
    );
    fn vectors(p: &mut Page) -> Vec<std::sync::Arc<rustomium_gfx::DisplayList>> {
        fn walk(
            list: &rustomium_gfx::DisplayList,
            out: &mut Vec<std::sync::Arc<rustomium_gfx::DisplayList>>,
        ) {
            for item in list.items() {
                match item {
                    rustomium_gfx::DisplayItem::List(l) if l.is_run() => walk(l, out),
                    rustomium_gfx::DisplayItem::List(l) => out.push(l.clone()),
                    _ => {}
                }
            }
        }
        let list = p.engine.paint(&p.dom, p.document).list;
        let mut out = Vec::new();
        walk(&list, &mut out);
        out
    }
    let kept = |a: &[std::sync::Arc<_>], b: &[std::sync::Arc<_>]| -> Vec<bool> {
        assert_eq!(a.len(), b.len());
        a.iter()
            .zip(b)
            .map(|(a, b)| std::sync::Arc::ptr_eq(a, b))
            .collect()
    };
    let a = vectors(&mut p);
    assert_eq!(a.len(), 2, "{a:?}");
    let t = p.id("t");
    set_inline_style(&mut p.dom, t, &[("color", "blue", false)]);
    p.check("elsewhere");
    let b = vectors(&mut p);
    assert_eq!(kept(&a, &b), [true, true]);
    // An inherited colour.
    let s = p.id("s");
    set_inline_style(&mut p.dom, s, &[("color", "blue", false)]);
    p.check("colour");
    let c = vectors(&mut p);
    assert_eq!(kept(&b, &c), [false, true]);
    assert_ne!(b[0], c[0]);
    // An element it refers to by id: its style, then an attribute.
    let r = p.id("r");
    set_inline_style(&mut p.dom, r, &[("fill", "lime", false)]);
    p.check("fill of the used shape");
    let d = vectors(&mut p);
    assert_ne!(c[0], d[0]);
    p.dom.set_attribute(r, "width", "9");
    p.check("attribute of the used shape");
    let e = vectors(&mut p);
    assert_ne!(d[0], e[0]);
    // Another element gets the id.
    let shape = p.id("shape");
    p.dom.set_attribute(shape, "id", "other");
    p.check("id gone");
    let f = vectors(&mut p);
    assert_ne!(e[0], f[0]);
    // A selector.
    p.dom.set_attribute(s, "class", "big");
    p.check("rule");
    assert_ne!(f[0], vectors(&mut p)[0]);
    let c = p.id("c");
    let parent = p.dom.parent(c).unwrap();
    p.dom.remove_child(parent, c).unwrap();
    p.check("removed");
    let (_, mismatches) = crate::style_check::paint_counts();
    assert_eq!(mismatches, 0);
}

#[test]
fn anonymous_table_objects_after_dom_changes() {
    let mut p = Page::new(
        "<!doctype html><body style='font-family: monospace'><div style='font-size: 2em'>\
<div style='padding: 1px'>\n    <span style='display: table-row-group'>\n      <span style='display: table-cell'>Row 1, Col 1</span>\n      <span style='display: table-cell'>Row 1, Col 2</span>\n    </span>\n    <span style='display: table-row-group'>\n      <span style='display: table-cell'>Row 22, Col 1</span>\n      <span id=t>To be removed</span>\n      <span style='display: table-cell'>Row 22, Col 2</span>\n    </span>\n  </div></div>",
    );
    let t = p.id("t");
    let parent = p.dom.parent(t).unwrap();
    p.dom.remove_child(parent, t).unwrap();
    p.check("remove");
    let mut q = Page::new(
        "<!doctype html><body><div style='font-size: 2em'><span style='display: block'>\n    <span style='display: table-cell'>a</span>\n    <span style='display: table-cell; white-space: pre'> </span>\n    <span style='display: table-cell; white-space: pre' id=t> </span>\n    <span style='display: table-cell'>d</span>\n</span></div>",
    );
    let t = q.id("t");
    let parent = q.dom.parent(t).unwrap();
    let c = q.element("span", "bc");
    q.dom.set_attribute(c, "style", "display: table-cell");
    q.dom.insert_before(parent, c, Some(t)).unwrap();
    q.check("insert");
}

/// White space between internal table boxes generates no anonymous
/// cells, even preserved (CSS 2 §17.2.1 rule 1.3); replaced elements with
/// `display: table-cell` are inline and share one anonymous cell with the
/// white space around them.
#[test]
fn table_white_space_and_replaced_cells() {
    let mut p = Page::new(
        "<!doctype html><style>.table { display: table; white-space: pre } \
         .row { display: table-row } .c { display: table-cell } \
         img { width: 10px; height: 10px }</style><div class=table id=table>\n    \
         <div class=row>\n      <div class=c> <img id=a1>\t <img id=a2>   </div>\n    </div>\n    \
         <div class=row> <img class=c id=b1>\t <img class=c id=b2>   </div>\n  </div>",
    );
    let (table, a1, a2, b1, b2) = (
        p.id("table"),
        p.id("a1"),
        p.id("a2"),
        p.id("b1"),
        p.id("b2"),
    );
    let tree = p.engine.ensure_layout(&p.dom, p.document);
    let rect = |n| tree.border_boxes(n)[0];
    let line = rect(a2).y - rect(a1).y;
    assert_eq!(line, 0.0);
    assert_eq!(rect(b1).x, rect(a1).x);
    assert_eq!(rect(b2).x, rect(a2).x);
    assert_eq!(rect(b1).y, rect(b2).y);
    // Two rows of one line each.
    assert_eq!(rect(table).height, 2.0 * (rect(b1).y - rect(a1).y));
    p.check("table white space");
}

/// A layout query after `getComputedStyle` and another change goes on from
/// the styles the read resolved, not from those of the last layout.
#[test]
fn a_layout_goes_on_from_styles_resolved_without_one() {
    let mut p = Page::new(
        "<style>.x { color: red; width: 90px } .y { color: blue }</style>\
         <div id=a>one <b>two</b></div><p id=b>three</p>",
    );
    let (a, b) = (p.id("a"), p.id("b"));
    p.dom.set_attribute(a, "class", "x");
    p.engine.ensure_styles(&p.dom, p.document);
    let read = p.engine.seal_read_styles().expect("styles");
    p.dom.set_attribute(b, "class", "y");
    p.check("a change after a style read");
    let styles = p.engine.ensure_styles(&p.dom, p.document).expect("styles");
    // (Only what changed since the read is restyled.)
    let since = styles.changed_since(read).expect("made from those styles");
    assert!(since.contains(&b) && !since.contains(&a), "{since:?}");
    // Styles read and then changed back are not used.
    p.dom.set_attribute(a, "class", "");
    p.engine.ensure_styles(&p.dom, p.document);
    p.dom.set_attribute(a, "class", "x");
    p.check("changed back");
}
