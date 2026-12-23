//! Random DOM and style edits on generated pages, each followed by an
//! incremental layout that is verified: the box tree of the partial build
//! against a full build (the layout crate's check, reported through
//! [`crate::style_check`]), and the fragments against a fresh engine's
//! ([`Page::check`]).
//!
//! The pages mix what makes box generation non-local: list numbering,
//! outside markers, text decorations, anonymous table parts and inline
//! splits, white space between blocks, `display: contents`, generated
//! content, floats and positioned boxes, fieldset legends, replaced
//! elements and form controls, frames, shadow trees with slots, and the
//! top layer.

use rustomium_dom::{Dom, Namespace, NodeData, NodeId};

use crate::incremental_tests::Page;

/// xorshift64*: the same sequence everywhere.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

const CSS: &str = "<style>
body { margin: 8px; font: 14px sans-serif }
.blk { display: block } .inl { display: inline } .ib { display: inline-block }
.none { display: none } .cont { display: contents } .li { display: list-item }
.flex { display: flex } .grid { display: grid; grid-template-columns: 1fr 1fr }
.tbl { display: table } .tr { display: table-row } .td { display: table-cell }
.trg { display: table-row-group } .cap { display: table-caption } .itbl { display: inline-table }
.fl { float: left; width: 60px } .fr { float: right }
.abs { position: absolute; top: 3px; left: 3px } .fix { position: fixed; bottom: 0; right: 0 }
.rel { position: relative; left: 2px }
.ul { text-decoration: underline } .lt { text-decoration: line-through }
.pre { white-space: pre } .wrap { white-space: pre-wrap }
.inside { list-style-position: inside } .roman { list-style-type: upper-roman } .nomark { list-style-type: none }
.red { color: red } .bg { background: yellow } .big { font-size: 20px } .w { width: 120px } .pad { padding: 3px }
.ov { overflow: hidden; height: 30px }
.q::before { content: open-quote } .q::after { content: close-quote }
.gen::before { content: 'before ' } .gen::after { content: ' after'; display: block }
.genabs::before { content: 'x'; position: absolute }
.mk::marker { content: '* ' }
table { border-spacing: 2px } td, th { padding: 1px }
</style>";

/// Added to the pages of the seeds from [`COUNTER_SEEDS`] on: the classes
/// use counters too.
const COUNTER_CSS: &str = "<style>
.red { counter-increment: a } .bg { counter-reset: a 3 } .w { counter-set: a 7 }
.pad { counter-reset: list-item 4 } .roman { counter-reset: reversed(list-item) } h3 { counter-increment: list-item 2 b }
.ov { contain: style } .rel { content-visibility: auto }
p::before { content: counter(a) ' ' } .big::after { content: counters(a, '.') ' ' counter(b); counter-increment: b }
.ib::before { counter-reset: a; content: 'reset' } .mk::marker { content: counter(list-item) ') ' }
</style>";
const COUNTER_SEEDS: u64 = 10_000;

const CLASSES: &[&str] = &[
    "blk", "inl", "ib", "none", "cont", "li", "flex", "grid", "tbl", "tr", "td", "trg", "cap",
    "itbl", "fl", "fr", "abs", "fix", "rel", "ul", "lt", "pre", "wrap", "inside", "roman",
    "nomark", "red", "bg", "big", "w", "pad", "ov", "q", "gen", "genabs", "mk",
];

const TAGS: &[&str] = &[
    "div", "span", "p", "b", "u", "a", "ul", "ol", "li", "table", "tbody", "tr", "td", "th",
    "caption", "colgroup", "col", "fieldset", "legend", "img", "input", "textarea", "select",
    "button", "canvas", "iframe", "object", "br", "pre", "section", "h3", "dialog", "slot",
    "details", "summary", "label", "em",
];

const TEXTS: &[&str] = &[
    "text",
    " ",
    "\n  ",
    "two words",
    "a longer run of text that can wrap onto another line when it has to",
    "x",
    "",
    "  padded  ",
];

/// A page with one of everything, and `extra` random elements on top.
fn page(rng: &mut Rng, extra: usize) -> String {
    let mut body = String::from(
        "<div id=top class=rel>lead <span class=ul>under <b>bold <div>block in inline</div> tail</b></span></div>
<ol id=ol start=3><li>one</li><li value=7>seven</li><li>eight<ul><li>inner</li><li class=inside>inside</li></ul></li><li><p>block first</p><p>second</p></li></ol>
<ol reversed><li>r1</li><li>r2</li></ol>
<ul class=roman><li class=mk>custom marker</li><div class=cont><li>through contents</li></div></ul>
<table id=t><caption>cap</caption><colgroup><col span=2></colgroup><tr><td>a</td> <td colspan=2>b</td></tr> stray <tr><td rowspan=2>c</td><td>d</td></tr><tr><td>e</td></tr></table>
<div class=tr><div class=td>cell without table</div> <span>loose</span></div>
<span class=td>inline cell</span><div class=trg>group</div>
<div class=flex>flex text <span>item</span><div>block item</div> <div class=abs>abs</div></div>
<div class=grid>grid text<div>g1</div><div class=fl>g2</div></div>
<fieldset><legend>Legend</legend>inside the fieldset <input value=text></fieldset>
<p class='q gen'>generated <span class=genabs>content</span></p>
<div class=pre>pre   text
second line</div>
<div><div class=fl>float</div> beside <div class=fr>right</div><p>para</p></div>
<div class=fix>fixed</div>
<p>replaced: <img width=20 height=10> <canvas width=30 height=20></canvas> <textarea>ta</textarea> <select><option>one<option>two</select> <button>btn</button> <iframe width=40 height=30></iframe> <object>fallback <b>content</b></object><br>after break</p>
<div id=host><span slot=a>slotted a</span>light <b>default</b></div>
<div class=cont>contents text <div>contents block</div></div>
<dialog id=dlg>dialog text</dialog>
<details open><summary>sum</summary>details body</details>
",
    );
    for _ in 0..extra {
        let tag = *rng.pick(TAGS);
        let class = *rng.pick(CLASSES);
        let text = *rng.pick(TEXTS);
        body.push_str(&format!("<{tag} class={class}>{text}</{tag}>"));
    }
    format!("<!doctype html>{CSS}<body>{body}</body>")
}

const SHADOW: &str = "<style>slot { display: block } .named { border: 1px solid }</style>\
    <p>shadow <slot name=a class=named>fallback a</slot></p><div><slot>fallback</slot></div><slot name=none>unused</slot>";

/// The nodes edits pick from: everything below the body, shadow trees
/// included (not the head, whose style sheet the page needs).
fn nodes(dom: &Dom, document: NodeId) -> Vec<NodeId> {
    let body = dom
        .descendants(document)
        .find(|&n| dom.is_html_element(n, "body"));
    match body {
        Some(b) => dom
            .shadow_including_descendants(b)
            .into_iter()
            .filter(|&n| n != b)
            .collect(),
        None => Vec::new(),
    }
}

fn elements(dom: &Dom, document: NodeId) -> Vec<NodeId> {
    nodes(dom, document)
        .into_iter()
        .filter(|&n| dom.element(n).is_some())
        .collect()
}

fn texts(dom: &Dom, document: NodeId) -> Vec<NodeId> {
    nodes(dom, document)
        .into_iter()
        .filter(|&n| matches!(dom.data(n), NodeData::Text(_)))
        .collect()
}

fn label(dom: &Dom, n: NodeId) -> String {
    match dom.element(n) {
        Some(e) => format!(
            "<{} class={:?}>",
            e.local_name,
            e.attribute("class").unwrap_or("")
        ),
        None => "#text".to_owned(),
    }
}

/// A place to insert at: a parent (an element or a shadow root) and a
/// child to insert before.
fn place(p: &Page, rng: &mut Rng) -> Option<(NodeId, Option<NodeId>)> {
    let mut parents = elements(&p.dom, p.document);
    parents.extend(p.dom.shadow_roots().filter(|&r| {
        p.dom
            .shadow_host(r)
            .is_some_and(|h| p.dom.is_connected(h) && p.dom.node_document(h) == p.document)
    }));
    let body = p
        .dom
        .descendants(p.document)
        .find(|&n| p.dom.is_html_element(n, "body"))?;
    parents.push(body);
    let parent = *rng.pick(&parents);
    let kids: Vec<NodeId> = p.dom.children(parent).collect();
    let before = if kids.is_empty() || rng.chance(30) {
        None
    } else {
        Some(*rng.pick(&kids))
    };
    Some((parent, before))
}

/// Applies one random edit and describes it; `None` if it was not possible.
fn edit(p: &mut Page, rng: &mut Rng) -> Option<String> {
    let els = elements(&p.dom, p.document);
    if els.is_empty() {
        return None;
    }
    let e = *rng.pick(&els);
    let what = label(&p.dom, e);
    Some(match rng.below(22) {
        0..=3 => {
            let class = *rng.pick(CLASSES);
            p.dom.set_attribute(e, "class", class);
            format!("{what}.class = {class}")
        }
        4 => {
            let (a, b) = (*rng.pick(CLASSES), *rng.pick(CLASSES));
            p.dom.set_attribute(e, "class", &format!("{a} {b}"));
            format!("{what}.class = {a} {b}")
        }
        5 => {
            p.dom.remove_attribute(e, "class");
            format!("{what}: class removed")
        }
        6 => {
            let (name, value) = *rng.pick(&[
                ("value", "4"),
                ("value", "x"),
                ("start", "10"),
                ("reversed", ""),
                ("colspan", "3"),
                ("rowspan", "2"),
                ("span", "2"),
                ("slot", "a"),
                ("slot", "none"),
                ("name", "a"),
                ("name", "b"),
                ("width", "33"),
                ("height", "17"),
                ("type", "checkbox"),
                ("type", "hidden"),
                ("open", ""),
                ("data-x", "1"),
                ("title", "t"),
                ("rows", "4"),
                ("size", "3"),
                ("multiple", ""),
                ("controls", ""),
            ]);
            if p.dom.get_attribute(e, name).is_some() && rng.chance(40) {
                p.dom.remove_attribute(e, name);
                format!("{what}: {name} removed")
            } else {
                p.dom.set_attribute(e, name, value);
                format!("{what}.{name} = {value:?}")
            }
        }
        7 => {
            let style = *rng.pick(&[
                "display: block",
                "display: inline",
                "display: none",
                "float: left",
                "position: absolute",
                "text-decoration: overline",
                "color: green",
                "width: 50px",
                "list-style-type: lower-alpha",
                "overflow: scroll",
                "",
            ]);
            p.dom.set_attribute(e, "style", style);
            format!("{what}.style = {style:?}")
        }
        8..=10 => {
            let ts = texts(&p.dom, p.document);
            if ts.is_empty() {
                return None;
            }
            let t = *rng.pick(&ts);
            let len = match p.dom.data(t) {
                NodeData::Text(s) => s.encode_utf16().count() as u32,
                _ => 0,
            };
            let new = *rng.pick(TEXTS);
            let parent = p.dom.parent(t).map(|x| label(&p.dom, x));
            p.dom.replace_data(t, 0, len, new);
            format!("text in {parent:?} = {new:?}")
        }
        11..=13 => {
            let tag = *rng.pick(TAGS);
            let new = p.element(tag, rng.pick(TEXTS));
            if rng.chance(60) {
                p.dom.set_attribute(new, "class", rng.pick(CLASSES));
            }
            let (parent, before) = place(p, rng)?;
            p.dom.insert_before(parent, new, before).ok()?;
            format!("<{tag}> inserted into {}", label(&p.dom, parent))
        }
        14 => {
            let t = p.dom.create_text(p.document, rng.pick(TEXTS));
            let (parent, before) = place(p, rng)?;
            p.dom.insert_before(parent, t, before).ok()?;
            format!("text inserted into {}", label(&p.dom, parent))
        }
        15 | 16 => {
            let all = nodes(&p.dom, p.document);
            let n = *rng.pick(&all);
            let d = label(&p.dom, n);
            p.dom.remove(n);
            format!("{d} removed")
        }
        17 | 18 => {
            let all = nodes(&p.dom, p.document);
            let n = *rng.pick(&all);
            let (parent, before) = place(p, rng)?;
            if p.dom.is_shadow_including_inclusive_ancestor(n, parent) || before == Some(n) {
                return None;
            }
            let d = label(&p.dom, n);
            p.dom.insert_before(parent, n, before).ok()?;
            format!("{d} moved into {}", label(&p.dom, parent))
        }
        19 => {
            // (While the top layer has elements every build is a full
            // one: they do not stay long.)
            let top = p.dom.top_layer();
            if let Some(&t) = top.first() {
                p.dom.top_layer_remove(t);
                format!("{} leaves the top layer", label(&p.dom, t))
            } else if rng.chance(40) {
                p.dom.top_layer_add(e);
                format!("{what} enters the top layer")
            } else {
                return None;
            }
        }
        20 => {
            if !p.dom.valid_shadow_host(e) || p.dom.shadow_root(e).is_some() {
                return None;
            }
            attach_shadow(p, e);
            format!("{what} gets a shadow tree")
        }
        _ => {
            // Engine state that neither the DOM nor the styles show.
            if rng.chance(50) {
                let imgs: Vec<NodeId> = els
                    .iter()
                    .copied()
                    .filter(|&n| p.dom.is_html_element(n, "img"))
                    .collect();
                if imgs.is_empty() {
                    return None;
                }
                let img = *rng.pick(&imgs);
                let ratio = *rng.pick(&[0.5, 2.0, 3.0]);
                p.engine.ratio_only.insert(img, ratio);
                p.engine.invalidate_layout();
                format!("an image gets the ratio {ratio}")
            } else {
                let frames: Vec<NodeId> = els
                    .iter()
                    .copied()
                    .filter(|&n| p.dom.is_html_element(n, "object"))
                    .collect();
                if frames.is_empty() {
                    return None;
                }
                let f = *rng.pick(&frames);
                if p.engine.frame_docs.iter().any(|&(e, _)| e == f) {
                    p.engine.frame_docs.retain(|&(e, _)| e != f);
                } else {
                    p.engine.frame_docs.push((f, p.document));
                }
                p.engine.invalidate_frames();
                "an <object> starts or stops showing a document".to_owned()
            }
        }
    })
}

fn attach_shadow(p: &mut Page, host: NodeId) {
    let root = p.dom.attach_shadow_root(
        host,
        rustomium_dom::ShadowRootData::new(host, rustomium_dom::ShadowRootMode::Open),
    );
    let frag = rustomium_dom::parse_fragment(&mut p.dom, host, SHADOW);
    let kids: Vec<NodeId> = p.dom.children(frag).collect();
    for k in kids {
        p.dom.append_child(root, k).expect("append");
    }
}

/// `steps` random edits on a generated page, `batch` of them between two
/// layouts; returns (layouts with a partial build, boxes they built,
/// boxes in their trees). `styles`: the styles are compared with a full
/// restyle too.
fn run(seed: u64, steps: usize, batch: usize, partial: bool) -> (usize, usize, usize) {
    run_with(seed, steps, batch, partial, true)
}

fn run_with(
    seed: u64,
    steps: usize,
    batch: usize,
    partial: bool,
    styles: bool,
) -> (usize, usize, usize) {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut html = page(&mut rng, 12);
    if seed >= COUNTER_SEEDS {
        html = html.replacen("<body>", &format!("{COUNTER_CSS}<body>"), 1);
    }
    let mut p = Page::new(&html);
    p.engine.partial_box_trees = partial;
    let host = p.id("host");
    attach_shadow(&mut p, host);
    p.check("shadow tree attached");
    let (mut partials, mut built, mut boxes) = (0, 0, 0);
    let mut full: std::collections::BTreeMap<&str, usize> = Default::default();
    let mut log: Vec<String> = Vec::new();
    for step in 0..steps {
        let mut done = Vec::new();
        for _ in 0..batch {
            if let Some(d) = edit(&mut p, &mut rng) {
                done.push(d);
            }
        }
        if done.is_empty() {
            continue;
        }
        log.push(done.join("; "));
        let recent = log[log.len().saturating_sub(6)..].join("\n  ");
        p.check_with(
            &format!("seed {seed}, step {step} (partial builds {partial}), after:\n  {recent}\n"),
            styles,
        );
        let stats = p.engine.layout_stats();
        if partial && !stats.full_build {
            assert!(stats.box_tree_checked, "{stats:?}");
            partials += 1;
            built += stats.built;
            boxes += stats.boxes;
        } else if partial {
            *full.entry(stats.full_reason).or_insert(0usize) += 1;
        }
    }
    if partial {
        eprintln!("seed {seed}: {partials} partial builds; full builds: {full:?}");
    }
    (partials, built, boxes)
}

/// A sequence of edits whose incremental restyle left styled the
/// light-DOM children of a slot whose shadow-tree ancestor became `display:
/// none` (a full restyle does not style them).
#[test]
fn random_edits_restyle_like_a_full_restyle() {
    run_with(201, 80, 1, false, true);
    run_with(154, 80, 2, true, true);
    run_with(316, 80, 2, true, true);
}

/// A slot moved out of its shadow tree (below an element that moves with
/// it: only that element is inserted) shows its fallback content instead
/// of the host's light children, and the partial build of the box tree
/// builds it again. (Fuzz seed 141: the shadow root itself was inserted
/// into a light element, which moves its children.)
#[test]
fn slots_moved_out_of_their_shadow_tree_show_their_children() {
    let mut p = Page::new(
        "<!doctype html><body><div id=host><span slot=a>slotted a</span>light</div>\
         <div id=light>group</div></body>",
    );
    p.engine.partial_box_trees = true;
    let host = p.id("host");
    let root = p.dom.attach_shadow_root(
        host,
        rustomium_dom::ShadowRootData::new(host, rustomium_dom::ShadowRootMode::Open),
    );
    let frag = rustomium_dom::parse_fragment(
        &mut p.dom,
        host,
        "<p>shadow <span><slot name=a>fallback a</slot></span></p><div><slot>fallback</slot></div>",
    );
    let kids: Vec<NodeId> = p.dom.children(frag).collect();
    for k in kids {
        p.dom.append_child(root, k).expect("append");
    }
    p.check("shadow tree attached");
    p.check("unchanged");
    let light = p.id("light");
    p.dom.insert_before(light, root, None).expect("insert");
    p.check("the shadow tree's children moved into the light tree");
    let stats = p.engine.layout_stats();
    assert!(!stats.full_build && stats.box_tree_checked, "{stats:?}");
}

/// An element whose boxes its parent left out (white space alone in
/// `display: contents`, in a table row) keeps its memo: a style sheet
/// change that gives it a box of its own (no DOM change of it) rebuilds
/// it and the row, which wraps it in an anonymous cell. (Fuzz seed 55: the
/// row of a light-tree `<slot> </slot>` when a shadow tree's `slot {
/// display: block }` moved into the light tree.)
#[test]
fn elements_without_boxes_follow_their_styles() {
    let mut p = Page::new(
        "<!doctype html><style id=s></style><body><table><tr><td>a</td>\
         <td id=b>b</td></tr></table></body>",
    );
    p.engine.partial_box_trees = true;
    let s = p.id("s");
    let t = p.dom.create_text(p.document, ".x { display: contents }");
    p.dom.append_child(s, t).expect("append");
    // (The parser would move a <span> out of the row.)
    let span = p.element("span", " ");
    p.dom.set_attribute(span, "class", "x");
    let b = p.id("b");
    let row = p.dom.parent(b).expect("row");
    p.dom.insert_before(row, span, Some(b)).expect("insert");
    p.check("contents");
    p.check("unchanged");
    p.dom.replace_data(t, 0, 24, ".x { display: block }");
    p.check("the white space's element becomes a block");
    let stats = p.engine.layout_stats();
    assert!(!stats.full_build && stats.box_tree_checked, "{stats:?}");
}

/// Elements assigned to a slot lose their styles when an ancestor of the
/// slot in the shadow tree stops being rendered, and get them back.
#[test]
fn slotted_elements_follow_a_hidden_slot() {
    let mut p = Page::new(
        "<!doctype html><body><div id=host><span id=a>light <b>bold</b></span><i slot=n>named</i></div></body>",
    );
    let host = p.id("host");
    let root = p.dom.attach_shadow_root(
        host,
        rustomium_dom::ShadowRootData::new(host, rustomium_dom::ShadowRootMode::Open),
    );
    let frag = rustomium_dom::parse_fragment(
        &mut p.dom,
        host,
        "<div><p><slot></slot></p></div><section><slot name=n></slot></section>",
    );
    let kids: Vec<NodeId> = p.dom.children(frag).collect();
    for k in kids {
        p.dom.append_child(root, k).expect("append");
    }
    p.check("shadow tree attached");
    let wrappers: Vec<NodeId> = p.dom.children(root).collect();
    for &w in &wrappers {
        p.dom.set_attribute(w, "style", "display: none");
        p.check("a slot's ancestor hidden");
        p.dom.set_attribute(w, "style", "color: green");
        p.check("shown again");
    }
}

#[test]
fn random_edits_with_partial_builds() {
    let (mut partials, mut built, mut boxes) = (0, 0, 0);
    for seed in 1..=12 {
        let (p, b, n) = run(seed, 120, 1, true);
        partials += p;
        built += b;
        boxes += n;
    }
    eprintln!("{partials} partial builds built {built} boxes of {boxes}");
    assert!(partials > 300, "{partials} partial builds");
    assert!(
        built * 3 < boxes,
        "partial builds build few boxes: {built} of {boxes}"
    );
}

#[test]
fn random_edits_in_batches_with_partial_builds() {
    for seed in 100..=105 {
        run(seed, 60, 4, true);
    }
}

#[test]
fn random_edits_with_counters() {
    let (mut partials, mut built, mut boxes) = (0, 0, 0);
    for (steps, batch) in [(120, 1), (60, 4)] {
        for seed in COUNTER_SEEDS..COUNTER_SEEDS + 8 {
            let (p, b, n) = run(seed, steps, batch, true);
            partials += p;
            built += b;
            boxes += n;
        }
    }
    eprintln!("{partials} partial builds built {built} boxes of {boxes}");
    assert!(partials > 300, "{partials} partial builds");
    assert!(built * 2 < boxes, "{built} of {boxes}");
}

/// In a document with counters, a change that cannot change one builds what
/// it changed; one that does, also the elements showing another value.
#[test]
fn counters_build_what_shows_another_value() {
    let items: String = (0..100)
        .map(|i| format!("<h2 class=n id=h{i}>title {i}</h2><p id=p{i}>text {i}</p>"))
        .collect();
    let mut p = Page::new(&format!(
        "<!doctype html><style>body {{ counter-reset: n }} .n {{ counter-increment: n }}
         .n::before {{ content: counter(n) '. ' }}</style><body>{items}<ul id=ul><li>a<li>b<li>c</ul></body>"
    ));
    p.engine.partial_box_trees = true;
    let built = |p: &mut Page, what: &str| {
        p.check(what);
        let stats = p.engine.layout_stats();
        assert!(
            !stats.full_build && stats.box_tree_checked,
            "{what}: {stats:?}"
        );
        stats.built_elements
    };
    let t = p.text_of("p50");
    p.dom.replace_data(t, 0, 4, "other");
    assert_eq!(built(&mut p, "text"), 3);
    let new = p.element("div", "new");
    let (body, first) = (p.dom.parent(p.id("h0")).expect("body"), p.id("h0"));
    p.dom.insert_before(body, new, Some(first)).expect("insert");
    assert_eq!(built(&mut p, "an element inserted before all counters"), 3);
    p.dom.remove(new);
    assert_eq!(built(&mut p, "and removed"), 2);
    let h = p.id("h90");
    p.dom.set_attribute(h, "class", "");
    assert_eq!(built(&mut p, "one title does not count"), 12);
    let h = p.id("h95");
    p.dom.remove(h);
    assert_eq!(built(&mut p, "a title removed"), 6);
    // Bullets do not show their number.
    let li = p.dom.first_child(p.id("ul")).expect("item");
    p.dom.remove(li);
    assert_eq!(built(&mut p, "a list item removed"), 3);
}

/// Many seeds of the three runs above (ignored: minutes). The seeds come
/// from `RUSTOMIUM_FUZZ_SEEDS` (`first..last`, default `1..300`); prints
/// each failing seed with the first lines of its failure.
#[test]
#[ignore]
fn sweep_seeds() {
    let range = std::env::var("RUSTOMIUM_FUZZ_SEEDS").unwrap_or_else(|_| "1..300".into());
    let (a, b) = range.split_once("..").expect("first..last");
    let (a, b): (u64, u64) = (a.parse().expect("first"), b.parse().expect("last"));
    let mut failed = Vec::new();
    for (steps, batch, partial) in [(120, 1, true), (60, 4, true), (80, 1, false)] {
        for seed in a..=b {
            let r = std::panic::catch_unwind(|| run(seed, steps, batch, partial));
            if let Err(e) = r {
                let msg = e
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                    .unwrap_or_default();
                let head: Vec<&str> = msg.lines().take(12).collect();
                eprintln!(
                    "FAILED seed {seed} (steps {steps}, batch {batch}, partial {partial}):\n{}\n",
                    head.join("\n")
                );
                failed.push((seed, batch, partial));
            }
        }
    }
    assert!(failed.is_empty(), "{} failed: {failed:?}", failed.len());
}

/// Partial builds off: every pass builds all boxes, and verification runs
/// the partial build on a copy of the tree.
#[test]
fn random_edits_checking_partial_builds_on_a_copy() {
    for seed in 200..=205 {
        run(seed, 80, 1, false);
    }
}

#[test]
fn a_partial_build_builds_what_changed() {
    let mut items = String::new();
    for i in 0..200 {
        items.push_str(&format!("<li class=item>item {i}</li>"));
    }
    let html = format!(
        "<!doctype html><style>#box {{ width: 100px }}</style><body>\
         <div id=box><span id=sp>t</span><span>u</span></div><ul id=list>{items}</ul>\
         <div id=scratch></div></body>"
    );
    let mut p = Page::new(&html);
    p.engine.partial_box_trees = true;
    let all = p.engine.layout_stats().boxes;
    assert!(all > 600, "{all} boxes");
    // A style write: the element and its ancestors are built, the list
    // (a clean sibling) is not looked at.
    let b = p.id("box");
    p.dom.set_attribute(b, "style", "width: 105px");
    p.check("style write");
    let stats = p.engine.layout_stats();
    assert!(!stats.full_build && stats.box_tree_checked, "{stats:?}");
    assert!(stats.built <= 8, "{stats:?}");
    assert!(stats.built_elements <= 3, "{stats:?}");
    assert_eq!(stats.boxes, all);
    // A text edit builds its paragraph.
    let t = p.text_of("sp");
    p.dom.replace_data(t, 0, 1, "other");
    p.check("text edit");
    let stats = p.engine.layout_stats();
    assert!(!stats.full_build && stats.built <= 10, "{stats:?}");
    // A removed list item renumbers nothing here (bullets), so only the
    // list's own box is new; the items keep theirs.
    let list = p.id("list");
    let first = p.dom.first_child(list).expect("item");
    p.dom.remove(first);
    p.check("list item removed");
    let stats = p.engine.layout_stats();
    assert!(!stats.full_build && stats.built <= 6, "{stats:?}");
    // Nothing changed: nothing is built.
    p.engine.invalidate_style();
    p.check("restyle without changes");
    let stats = p.engine.layout_stats();
    assert_eq!((stats.full_build, stats.built), (false, 0), "{stats:?}");
}

/// The memory trim forgets the memos and the shaped lines: the next pass
/// builds every box (and leaves memos), the one after is partial again.
#[test]
fn a_memory_trim_drops_memos_until_the_next_layout() {
    let mut items = String::new();
    for i in 0..50 {
        items.push_str(&format!("<p>paragraph {i}</p>"));
    }
    let html = format!("<!doctype html><body><div id=box>{items}</div></body>");
    let mut p = Page::new(&html);
    p.engine.partial_box_trees = true;
    let b = p.id("box");
    p.dom.set_attribute(b, "style", "width: 300px");
    p.check("style write");
    assert!(!p.engine.layout_stats().full_build);
    assert!(p.engine.fonts.borrow().shape_cache_size().0 > 0);
    let released = p.engine.trim_memory();
    assert!(released > 0);
    assert_eq!(p.engine.fonts.borrow().shape_cache_size(), (0, 0));
    p.dom.set_attribute(b, "style", "width: 310px");
    p.check("after the trim");
    let stats = p.engine.layout_stats();
    assert!(stats.full_build, "{stats:?}");
    p.dom.set_attribute(b, "style", "width: 320px");
    p.check("partial again");
    let stats = p.engine.layout_stats();
    assert!(!stats.full_build && stats.box_tree_checked, "{stats:?}");
}

#[test]
fn list_numbers_follow_removed_items() {
    let mut p = Page::new(
        "<!doctype html><body><ol id=ol><li id=a>a</li><li id=b>b</li><li id=c>c</li><li id=d value=9>d</li><li id=e>e</li></ol></body>",
    );
    p.engine.partial_box_trees = true;
    let b = p.id("b");
    p.dom.remove(b);
    p.check("second item removed");
    // `c` is renumbered and built again; `d` (with a `value`) and `e`
    // start from the same counter and keep their boxes.
    let stats = p.engine.layout_stats();
    assert!(!stats.full_build, "{stats:?}");
    assert!(stats.kept_elements >= 3, "{stats:?}");
    let ol = p.id("ol");
    p.dom.set_attribute(ol, "start", "5");
    p.check("start changed");
    p.dom.set_attribute(ol, "reversed", "");
    p.check("reversed");
    let _ = Namespace::Html;
}

/// A page where colors reach boxes in every way: inherited,
/// `currentcolor`, `inherit`, decorations drawn on the text of
/// descendants, collapsed borders, and boxes whose values are derived from
/// an element's (table wrappers, anonymous boxes).
const COLORS: &str = "<!doctype html><style>
body { font: 14px sans-serif } u, .u { text-decoration: underline }
.lt { text-decoration: line-through wavy } .own { text-decoration: overline #123 }
.red { color: red } .green { color: green } .inh { color: inherit; border-color: inherit }
.b { border: 1px solid } .bt { border-top: 2px dotted currentcolor; border-left: 1px solid red }
.sh { text-shadow: 1px 1px, 2px 2px red } .cl { border-collapse: collapse }
.ell { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; width: 60px }
.ib { display: inline-block } .fl { float: left } .cont { display: contents }
.rel { position: relative; z-index: 1 } .v { color: var(--c) } .q::before { content: 'q '; text-decoration: underline }
.a::after { content: ' a'; color: inherit; display: block; border: inherit }
.p3 { color: color(display-p3 1 0 0) } .cur { color: currentcolor; background: currentcolor }
.bg { background: linear-gradient(currentcolor, red); box-shadow: 1px 1px; outline: 1px solid }
</style><body id=body style='--c: blue'>text <u>under <b>bold <i class=red>red</i></b><span class=ib>atomic</span>
<span class=fl>float</span><span class=cont>contents <s>s</s></span></u>
<div class='ell u'>an anonymous block that is long <p>block</p> after</div>
<table class='cl b'><caption>cap</caption><tr><td class=b>a</td><td>b</td></tr></table>
<table class=cl><tr><td>a <u>u</u></td><td class=red>b</td></tr></table>
<table class='rel bt'><caption class=u>cap</caption><tr><td class=sh>shadow</td></tr></table>
<ul class=sh><li class=u>item <a class='v q'>var</a></li><li class=a>after</li></ul>
<div class='u own'><div class='lt green'>nested <em class=inh>inherit</em></div><p class='bt cur bg'>p</p></div>
<div id=host class=u><span slot=a class=lt>slotted <b>x</b></span>light</div><p class=p3>p3 <u>u</u></p>
<svg width=10 height=10><rect fill=currentcolor stroke=red /><text>t</text></svg></body>";

/// Random changes of colors, of the root and `<body>` too: the restyles
/// and the kept layouts are those of a fresh engine. Returns how many
/// changes there were, and how many of them laid out again.
fn recolor(seed: u64, steps: usize) -> (usize, usize) {
    const CLASSES: &[&str] = &[
        "u", "lt", "own", "red", "green", "inh", "b", "bt", "sh", "v", "q", "a", "p3", "cur", "bg",
        "",
    ];
    const STYLES: &[&str] = &[
        "color: red",
        "color: green",
        "color: #123",
        "color: rgb(0 0 0 / 50%)",
        "color: color(display-p3 0 1 0)",
        "color: inherit",
        "color: var(--c)",
        "color: currentcolor",
        "color: red; border-color: red",
        "text-decoration: underline",
        "text-decoration: underline red",
        "text-shadow: 1px 1px",
        "caret-color: currentcolor; color: blue",
        "visibility: hidden",
        "--c: red",
        "--c: currentcolor",
        "",
    ];
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    // (The drawn collapsed borders of a table are laid out again.)
    let page = if seed.is_multiple_of(2) {
        COLORS.replace("<table class='cl b'>", "<table class=cl>")
    } else {
        COLORS.to_owned()
    };
    let mut p = Page::new(&page.replace("<td class=b>", "<td>"));
    let host = p.id("host");
    attach_shadow(&mut p, host);
    p.check("shadow tree attached");
    let body = p.id("body");
    let root = p.dom.parent(body).expect("root");
    let first = p.engine.layout_count;
    let mut log: Vec<String> = Vec::new();
    for step in 0..steps {
        for _ in 0..=rng.below(2) {
            let e = match rng.below(6) {
                0 | 1 => body,
                2 => root,
                _ => *rng.pick(&elements(&p.dom, p.document)),
            };
            let what = label(&p.dom, e);
            if e != body && e != root && rng.chance(30) {
                let class = *rng.pick(CLASSES);
                p.dom.set_attribute(e, "class", class);
                log.push(format!("{what}.class = {class}"));
            } else {
                let style = *rng.pick(STYLES);
                p.dom.set_attribute(e, "style", style);
                log.push(format!("{what}.style = {style}"));
            }
        }
        let recent = log[log.len().saturating_sub(8)..].join("\n  ");
        p.check(&format!("seed {seed}, step {step}, after:\n  {recent}\n"));
    }
    (steps, (p.engine.layout_count - first) as usize)
}

#[test]
fn random_colors_restyle_and_keep_the_layout() {
    let (mut steps, mut layouts) = (0, 0);
    for seed in 1..=8 {
        let (s, l) = recolor(seed, 60);
        steps += s;
        layouts += l;
    }
    eprintln!("{layouts} layouts for {steps} changes");
    assert!(
        layouts * 5 < steps * 4,
        "{layouts} layouts for {steps} changes"
    );
}

/// Many seeds of the run above (see [`sweep_seeds`]).
#[test]
#[ignore]
fn sweep_colors() {
    let seeds = std::env::var("RUSTOMIUM_FUZZ_SEEDS").unwrap_or_default();
    let (first, last) = seeds.split_once("..").unwrap_or(("1000", "1200"));
    for seed in first.parse().expect("seed")..last.parse().expect("seed") {
        recolor(seed, 100);
    }
}

/// Form controls in a shadow tree are the same boxes as elsewhere, and stay
/// so when they move out of it. (Fuzz seed 5110.)
#[test]
fn form_controls_in_a_shadow_tree() {
    const CONTROLS: &str = "<div id=d><textarea></textarea><input><select><option>one</select>\
                            <input type=checkbox><button>b</button></div>";
    let mut p = Page::new(&format!(
        "<!doctype html><body><div id=light>{CONTROLS}</div><div id=host></div><p id=to></p></body>"
    ));
    p.engine.partial_box_trees = true;
    let host = p.id("host");
    let root = p.dom.attach_shadow_root(
        host,
        rustomium_dom::ShadowRootData::new(host, rustomium_dom::ShadowRootMode::Open),
    );
    let frag = rustomium_dom::parse_fragment(&mut p.dom, host, CONTROLS);
    let div = p.dom.first_child(frag).expect("the controls");
    p.dom.append_child(root, div).expect("append");
    p.check("shadow tree attached");
    let light = p.id("light");
    let light = p.dom.first_child(light).expect("the controls");
    let sizes = |p: &Page, of: NodeId| -> Vec<rustomium_layout::Rect> {
        let layout = p.engine.last_layout().expect("a layout");
        p.dom
            .children(of)
            .map(|n| layout.bounding_box(n).expect("a box"))
            .map(|r| rustomium_layout::Rect { y: 0.0, ..r })
            .collect()
    };
    let expected = sizes(&p, light);
    assert_eq!(sizes(&p, div), expected);
    let to = p.id("to");
    p.dom.append_child(to, div).expect("move");
    p.check("moved out of the shadow tree");
    assert_eq!(sizes(&p, div), expected);
    p.dom.append_child(root, div).expect("move");
    p.check("and back");
    assert_eq!(sizes(&p, div), expected);
}
