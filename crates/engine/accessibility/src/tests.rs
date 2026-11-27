//! Tests over parsed documents with a simple style model: `hidden` and
//! inline `display: none` / `visibility: hidden` styles, block-level HTML
//! elements by tag.

use rustomium_dom::{Dom, NodeId, ParseOptions, parse_document};

use crate::protocol::{AxLive, AxRole, AxToggle};
use crate::serialize::Serializer;
use crate::tree::{Built, build, key_node, node_key};
use crate::{AxDisplay, AxSource, AxStyle, computed_label, computed_role};

struct Doc {
    dom: Dom,
    doc: NodeId,
    focused: Option<NodeId>,
}

const BLOCKS: &[&str] = &[
    "html",
    "body",
    "div",
    "p",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "ul",
    "ol",
    "li",
    "table",
    "tr",
    "td",
    "th",
    "section",
    "nav",
    "main",
    "header",
    "footer",
    "article",
    "aside",
    "form",
    "fieldset",
    "legend",
    "figure",
    "figcaption",
    "caption",
    "dl",
    "dt",
    "dd",
    "blockquote",
    "details",
    "summary",
    "dialog",
    "tbody",
    "thead",
];

impl Doc {
    fn new(html: &str) -> Doc {
        let mut dom = Dom::new();
        let doc = parse_document(&mut dom, html, ParseOptions::default());
        Doc {
            dom,
            doc,
            focused: None,
        }
    }

    fn by_id(&self, id: &str) -> NodeId {
        self.dom
            .descendants(self.doc)
            .find(|&n| self.dom.get_attribute(n, "id") == Some(id))
            .unwrap_or_else(|| panic!("no #{id}"))
    }

    fn role(&self, id: &str) -> String {
        computed_role(self, self.by_id(id))
    }

    fn label(&self, id: &str) -> String {
        computed_label(self, self.by_id(id))
    }

    fn tree(&self) -> Built {
        build(self, self.doc, 10_000)
    }
}

impl AxSource for Doc {
    fn dom(&self) -> &Dom {
        &self.dom
    }

    fn style(&self, el: NodeId) -> Option<AxStyle> {
        let e = self.dom.element(el)?;
        let inline = self
            .dom
            .get_attribute(el, "style")
            .unwrap_or("")
            .replace(' ', "");
        let display = if self.dom.has_attribute(el, "hidden") || inline.contains("display:none") {
            AxDisplay::None
        } else if inline.contains("display:contents") {
            AxDisplay::Contents
        } else if inline.contains("display:block") || BLOCKS.contains(&&*e.local_name) {
            AxDisplay::Block
        } else {
            AxDisplay::Inline
        };
        // `visibility` inherits.
        let hidden_here = inline.contains("visibility:hidden");
        let visible_here = inline.contains("visibility:visible");
        let visible = if hidden_here {
            false
        } else if visible_here {
            true
        } else {
            self.dom
                .parent_element(el)
                .and_then(|p| self.style(p))
                .is_none_or(|s| s.visible)
        };
        Some(AxStyle {
            display,
            visible,
            before: None,
            after: None,
            scrollable: false,
        })
    }

    fn focused(&self) -> Option<NodeId> {
        self.focused
    }
}

fn find(t: &Built, role: AxRole) -> Vec<&crate::AxNode> {
    let mut v: Vec<_> = t.nodes.values().filter(|n| n.role == Some(role)).collect();
    v.sort_by_key(|n| n.id);
    v
}

#[test]
fn implicit_roles() {
    let d = Doc::new(
        r#"<header id=h>h</header><main><header id=h2>x</header></main>
        <nav id=n></nav><a id=a href=x>l</a><a id=a2>x</a><img id=i alt=""><img id=i2 alt=pic>
        <input id=t><input id=c type=checkbox><input id=r type=range><input id=s type=search>
        <input id=l list=x><select id=sel><option>a</select><select id=lb multiple></select>
        <section id=sec></section><section id=sec2 aria-label=x></section>
        <table><tr><th id=th1>a</th><th id=th2>b</th></tr><tr><th id=th3>r</th><td id=td>c</td></tr></table>
        <ul id=ul><li id=li>x</li></ul><h3 id=h3>x</h3><div id=d></div><p id=p>p</p>
        <button id=b role="bogus button">x</button><div id=pres role=presentation tabindex=0></div>"#,
    );
    for (id, role) in [
        ("h", "banner"),
        ("h2", "generic"),
        ("n", "navigation"),
        ("a", "link"),
        ("a2", "generic"),
        ("i", "none"),
        ("i2", "image"),
        ("t", "textbox"),
        ("c", "checkbox"),
        ("r", "slider"),
        ("s", "searchbox"),
        ("l", "combobox"),
        ("sel", "combobox"),
        ("lb", "listbox"),
        ("sec", "generic"),
        ("sec2", "region"),
        ("th1", "columnheader"),
        ("th3", "rowheader"),
        ("td", "cell"),
        ("ul", "list"),
        ("li", "listitem"),
        ("h3", "heading"),
        ("d", "generic"),
        ("p", "paragraph"),
        ("b", "button"),
        ("pres", "generic"),
    ] {
        assert_eq!(d.role(id), role, "#{id}");
    }
}

#[test]
fn accname_cases() {
    let d = Doc::new(
        r#"<label for=t1>Name</label><input id=t1>
        <label>Wrapped <input id=t2></label>
        <input id=t3 aria-label="Direct" title=tip>
        <span id=x1>Hello</span><span id=x2>World</span><button id=b1 aria-labelledby="x1 x2">no</button>
        <button id=b2>Click <span aria-hidden=true>hidden</span><b>me</b></button>
        <a id=a1 href=#><img alt="Logo"> Home</a>
        <input id=t4 title="Tooltip">
        <input id=t5 placeholder="Search here">
        <input id=sub type=submit><input id=btn type=button value="Go">
        <fieldset id=f><legend>Group</legend></fieldset>
        <table id=tab><caption>Caps</caption></table>
        <section id=lab aria-labelledby=hid></section><div id=hid hidden>Secret <span>text</span></div>
        <button id=b3 aria-labelledby="b3 x1">Self</button>
        <label for=t6>Pick <select id=sel><option>One<option selected>Two</select></label><input id=t6>
        <h2 id=h>Title <span style="display:none">gone</span> here</h2>
        <div id=p role=paragraph aria-label=nope>x</div>
        <img id=img2 alt="" title=ignored>"#,
    );
    for (id, name) in [
        ("t1", "Name"),
        ("t2", "Wrapped"),
        ("t3", "Direct"),
        ("b1", "Hello World"),
        ("b2", "Click me"),
        ("a1", "Logo Home"),
        ("t4", "Tooltip"),
        ("t5", "Search here"),
        ("sub", "Submit"),
        ("btn", "Go"),
        ("f", "Group"),
        ("tab", "Caps"),
        ("lab", "Secret text"),
        ("b3", "Self Hello"),
        ("t6", "Pick Two"),
        ("h", "Title here"),
        ("p", ""),
    ] {
        assert_eq!(d.label(id), name, "#{id}");
    }
}

#[test]
fn tree_shape_states_and_hidden_content() {
    let mut d = Doc::new(
        r#"<title>Doc</title><body><div><div><h1>Head</h1></div></div>
        <p aria-hidden=true>gone</p><p hidden>gone</p>
        <p style="visibility:hidden">x<span style="visibility:visible">back</span></p>
        <input id=c type=checkbox checked><input id=m type=checkbox>
        <button id=pr aria-pressed=mixed>P</button><details open><summary id=s>S</summary>d</details>
        <input id=req required aria-invalid=true><input id=pw type=password value=abc>
        <input id=rg type=range min=0 max=10 value=3><progress id=pg value=0.5></progress>
        <a id=lk href="https://example.com/">Ex</a><a id=js href="javascript:void(0)">J</a>
        <ul><li>one<li>two</ul></body>"#,
    );
    let m = d.by_id("m");
    rustomium_forms::value::set_checked(&mut d.dom, m, false);
    let el = d.dom.element(m).is_some();
    assert!(el);
    let t = d.tree();
    let root = &t.nodes[&t.root];
    assert_eq!(root.role, Some(AxRole::RootWebArea));
    assert_eq!(root.name.as_deref(), Some("Doc"));
    // `div`s are ignored: the heading hangs off the root.
    let h = find(&t, AxRole::Heading);
    assert_eq!(h.len(), 1);
    assert_eq!(h[0].level, Some(1));
    assert_eq!(h[0].name.as_deref(), Some("Head"));
    assert!(root.children.contains(&h[0].id));
    let texts: Vec<&str> = find(&t, AxRole::StaticText)
        .iter()
        .filter_map(|n| n.name.as_deref())
        .collect();
    assert!(!texts.contains(&"gone"), "{texts:?}");
    assert!(!texts.contains(&"x"), "{texts:?}");
    assert!(texts.contains(&"back"), "{texts:?}");
    let node = |id: &str| &t.nodes[&node_key(d.by_id(id))];
    assert_eq!(node("c").checked, Some(AxToggle::True));
    assert_eq!(node("m").checked, Some(AxToggle::False));
    assert_eq!(node("pr").pressed, Some(AxToggle::Mixed));
    assert_eq!(node("s").expanded, Some(true));
    assert!(node("req").flags.has(crate::AxFlags::REQUIRED));
    assert!(node("req").flags.has(crate::AxFlags::INVALID));
    assert_eq!(
        node("pw").value.as_deref(),
        Some("\u{2022}\u{2022}\u{2022}")
    );
    let rg = node("rg").numeric.unwrap();
    assert_eq!(
        (rg.value, rg.min, rg.max),
        (Some(3.0), Some(0.0), Some(10.0))
    );
    assert_eq!(node("pg").numeric.unwrap().value, Some(0.5));
    assert_eq!(node("lk").url.as_deref(), Some("https://example.com/"));
    assert_eq!(node("js").url, None);
    assert_eq!(find(&t, AxRole::ListItem).len(), 2);
}

#[test]
fn tables_get_indices_and_counts() {
    let d = Doc::new(
        r#"<table id=t><tr><th>a</th><th colspan=2>b</th></tr>
        <tr><td rowspan=2>x</td><td id=c1>y</td><td>z</td></tr><tr><td id=c2>w</td></tr></table>"#,
    );
    let t = d.tree();
    let table = &t.nodes[&node_key(d.by_id("t"))];
    let info = table.table.unwrap();
    assert_eq!((info.row_count, info.col_count), (Some(3), Some(3)));
    let c1 = t.nodes[&node_key(d.by_id("c1"))].table.unwrap();
    assert_eq!((c1.row_index, c1.col_index), (Some(1), Some(1)));
    let c2 = t.nodes[&node_key(d.by_id("c2"))].table.unwrap();
    assert_eq!(
        (c2.row_index, c2.col_index),
        (Some(2), Some(1)),
        "after the row span"
    );
}

#[test]
fn serializer_sends_only_changes_and_announces_live_text() {
    let mut d = Doc::new(
        r#"<h1>T</h1><div id=live aria-live=polite><span id=msg>Ready</span></div>
        <div role=alert id=al></div>"#,
    );
    let mut s = Serializer::new();
    let first = s.update(d.tree()).unwrap();
    assert!(first.reset);
    assert!(first.nodes.len() >= 5);
    assert!(s.update(d.tree()).is_none(), "nothing changed");
    // Change the live text.
    let msg = d.by_id("msg");
    let text = d.dom.first_child(msg).unwrap();
    *d.dom.character_data_mut(text).unwrap() = "Saved 3 items".into();
    let u = s.update(d.tree()).unwrap();
    assert!(!u.reset);
    assert_eq!(u.nodes.len(), 1, "{:?}", u.nodes);
    assert_eq!(u.announcements.len(), 1);
    assert_eq!(u.announcements[0].text, "Saved 3 items");
    assert_eq!(u.announcements[0].live, AxLive::Polite);
    // Text added to an (atomic) alert is announced assertively.
    let al = d.by_id("al");
    let doc = d.doc;
    let t = d.dom.create_text(doc, "Error!");
    d.dom.append_child(al, t).unwrap();
    let u = s.update(d.tree()).unwrap();
    assert_eq!(u.announcements.len(), 1);
    assert_eq!(u.announcements[0].text, "Error!");
    assert_eq!(u.announcements[0].live, AxLive::Assertive);
    // Focus moves.
    d.focused = Some(d.by_id("al"));
    let u = s.update(d.tree()).unwrap();
    assert_eq!(u.focus.map(key_node), Some(d.by_id("al")));
}

#[test]
fn serialized_updates_rebuild_the_tree_in_a_mirror() {
    let mut d = Doc::new("<ul><li>a<li>b</ul><button id=b>x</button>");
    let mut s = Serializer::new();
    let mut m = crate::mirror::Mirror::new();
    m.apply(s.update(d.tree()).unwrap()).unwrap();
    let b = d.by_id("b");
    d.dom.remove(b);
    let u = s.update(d.tree()).unwrap();
    m.apply(u).unwrap();
    let t = d.tree();
    assert_eq!(m.len(), t.nodes.len());
    for (id, n) in &t.nodes {
        assert_eq!(m.node(*id), Some(n));
    }
}
