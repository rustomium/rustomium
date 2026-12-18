//! The style sharing cache and per-sheet rule maps: resolves with sharing
//! (and with rule maps merged from cached per-sheet maps) must give
//! exactly the styles of resolves without.

use rustomium_dom::{Dom, NodeId, ParseOptions, ShadowRootData, ShadowRootMode, parse_document};

use crate::computed::{ColorScheme, Device, StyleLookup};
use crate::matching::ElementStateProvider;
use crate::{ComputedStyles, ResolveOptions, Stylist};

const DEVICE: Device = Device {
    viewport_width: 800.0,
    viewport_height: 600.0,
    device_pixel_ratio: 1.0,
    color_scheme: ColorScheme::Light,
};

/// Every element (shadow trees included).
fn all_elements(dom: &Dom, d: NodeId) -> Vec<NodeId> {
    dom.shadow_including_descendants(d)
        .into_iter()
        .filter(|&n| dom.element(n).is_some())
        .collect()
}

/// Asserts that `a` and `b` style every element of `d` alike.
fn assert_same(dom: &Dom, d: NodeId, a: &ComputedStyles, b: &ComputedStyles, what: &str) {
    for n in all_elements(dom, d) {
        let (x, y) = (a.element_styles(n), b.element_styles(n));
        if x != y {
            let diff = match (x, y) {
                (Some(x), Some(y)) => {
                    format!(
                        "{:?}",
                        crate::verify::value_differences(&x.primary, &y.primary)
                    )
                }
                _ => format!("styled: {} / {}", x.is_some(), y.is_some()),
            };
            panic!(
                "{what}: {} differs: {diff}",
                crate::verify::element_label(dom, n)
            );
        }
    }
}

/// Resolves `html` with and without sharing (and `state`); returns how
/// many elements shared.
fn check_with(html: &str, state: &dyn ElementStateProvider) -> u64 {
    let mut dom = Dom::new();
    let d = parse_document(&mut dom, html, ParseOptions::default());
    check_dom(&dom, d, state, html)
}

fn check_dom(dom: &Dom, d: NodeId, state: &dyn ElementStateProvider, what: &str) -> u64 {
    let before = crate::stylist::shared_styles();
    let shared = Stylist::new().resolve_with(
        dom,
        d,
        &DEVICE,
        ResolveOptions {
            state,
            ..ResolveOptions::default()
        },
    );
    let hits = crate::stylist::shared_styles() - before;
    let full = Stylist::new().resolve_with(
        dom,
        d,
        &DEVICE,
        ResolveOptions {
            state,
            no_style_sharing: true,
            ..ResolveOptions::default()
        },
    );
    assert_same(dom, d, &shared, &full, what);
    hits
}

fn check(html: &str) -> u64 {
    check_with(html, &crate::matching::NoElementState)
}

#[test]
fn siblings_share() {
    let items = "<li class=item><span class=t>x</span></li>".repeat(40);
    let hits = check(&format!(
        "<style>.item {{ color: red }} .item .t {{ margin-left: 3px }}</style><ul>{items}</ul>"
    ));
    // The items and their spans (cousins) after the first.
    assert!(hits >= 70, "{hits} shared");
}

#[test]
fn siblings_differing_in_what_rules_read_do_not_share_wrongly() {
    let cases = [
        // Attributes.
        "<style>[data-x] { color: red } [data-x=\"2\"] { color: blue }</style>\
         <div><p></p><p data-x=1></p><p data-x=2></p><p></p><p data-x=2></p></div>",
        // Attributes of ancestors only.
        "<style>[data-x=\"1\"] .y { color: red }</style>\
         <div><section data-x=1><p class=y></p></section><section data-x=2><p class=y></p></section>\
         <section><p class=y></p></section></div>",
        "<style>:not([hidden]) > .y { color: red }</style>\
         <div><p><b class=y></b></p><p hidden><b class=y></b></p><p><b class=y></b></p></div>",
        // Positions.
        "<style>li:nth-child(2n) { color: red } li:first-child { margin: 1px }\
         li:last-child { padding: 2px } li:nth-last-of-type(3) { width: 3px }</style>\
         <ul><li></li><li></li><li></li><li></li><li></li><li></li></ul>",
        "<style>li:nth-child(odd) b { color: red }</style>\
         <ul><li><b></b></li><li><b></b></li><li><b></b></li></ul>",
        // Siblings.
        "<style>.a + p { color: red } .a ~ p i { margin: 1px }</style>\
         <div><p></p><p class=a></p><p><i></i></p><p><i></i></p></div>",
        // `:has()`.
        "<style>p:has(> b) { color: red } p:has(+ .z) { margin: 2px } div:has(.q) p { padding: 1px }</style>\
         <div><p></p><p><b></b></p><p></p><p></p><span class=z></span><p></p></div>\
         <div><p></p><i class=q></i></div><div><p></p></div>",
        // `:empty`, `:lang()`, `:dir()`, `:root`, `:scope`.
        "<style>p:empty { color: red } :lang(fr) { margin: 1px } :dir(rtl) { padding: 1px }\
         :root > body > div > p { width: 1px }</style>\
         <div><p></p><p>t</p><p lang=fr></p><p dir=rtl></p><p></p></div>",
        // Inline styles and presentational hints.
        "<style>p { color: red }</style><div><p></p><p style=\"color: blue\"></p>\
         <p style=\"color: blue\"></p><p></p></div>\
         <table><tr><td align=right></td><td></td><td align=right></td><td align=left></td></tr></table>\
         <div><font color=red>a</font><font>b</font><font color=blue>c</font></div>",
        // `attr()` in generated content.
        "<style>p::before { content: attr(data-t) }</style>\
         <div><p data-t=a></p><p data-t=b></p><p></p></div>",
        // Form state.
        "<style>input:checked { color: red } input:disabled { margin: 1px } input[type=text] { width: 9px }\
         option:checked { color: blue } input:placeholder-shown { padding: 1px }</style>\
         <form><input type=checkbox><input type=checkbox checked><input disabled><input>\
         <input type=text placeholder=x><input type=text></form>\
         <select multiple><option>a<option selected>b<option>c</select>",
        // Links.
        "<style>a:any-link { color: red }</style><p><a>x</a><a href=#>y</a><a>z</a></p>",
        // Parents with the same style from different rules.
        "<style>.a, .b { color: blue } .a p { margin: 1px }</style>\
         <div class=a><p></p></div><div class=b><p></p></div><div class=a><p></p></div>",
        // Parents that share, with different children.
        "<style>section p { color: red } section > p > i { margin: 2px }</style>\
         <section><p><i></i></p></section><section><p><b></b></p></section><section><p><i></i></p></section>",
        // IDs.
        "<style>#k { color: red } #k > p { margin: 1px }</style>\
         <div><div id=k><p></p></div><div><p></p></div></div>",
        // Custom properties.
        "<style>p { --v: 1 } .w { --v: 2 } i { margin-left: calc(var(--v) * 1px) }</style>\
         <div><p><i></i></p><p class=w><i></i></p><p><i></i></p></div>",
        // Pseudo-elements with pseudo-classes.
        "<style>p:first-child::before { content: \"a\" } p:nth-child(3)::after { content: \"b\" }\
         li:nth-child(2)::marker { color: red }</style>\
         <div><p></p><p></p><p></p></div><ul><li></li><li></li><li></li></ul>",
        // `@container`.
        "<style>.c { container-type: inline-size; width: 300px } .c2 { container-type: inline-size; width: 100px }\
         @container (min-width: 200px) { p { color: red } }</style>\
         <div class=c><p></p><p></p></div><div class=c2><p></p><p></p></div>",
        // Display contents and blockification.
        "<style>.f { display: flex } .k { display: contents } span { color: red }</style>\
         <div class=f><span></span><div class=k><span></span></div><span></span></div>",
        // Quirky class case.
        "<style>.A { color: red }</style><div><p class=a></p><p class=A></p><p class=a></p></div>",
    ];
    for html in cases {
        check(html);
    }
}

#[test]
fn quirks_mode_classes() {
    check(
        "<style>.A { color: red } .a span { margin: 1px }</style><div><p class=a><span></span></p><p class=A><span></span></p></div>",
    );
}

#[derive(Debug)]
struct State {
    hovered: Option<NodeId>,
    focused: Option<NodeId>,
}

impl ElementStateProvider for State {
    fn hovered(&self) -> Option<NodeId> {
        self.hovered
    }
    fn focused(&self) -> Option<NodeId> {
        self.focused
    }
}

#[test]
fn state_differences_do_not_share() {
    let html = "<style>p:hover { color: red } div:hover > p { margin: 1px } p:focus { padding: 1px }\
                div:focus-within i { width: 2px }</style>\
                <div><p><i></i></p><p><i></i></p><p><i></i></p></div><div><p><i></i></p><p><i></i></p></div>";
    let mut dom = Dom::new();
    let d = parse_document(&mut dom, html, ParseOptions::default());
    let ps: Vec<NodeId> = dom
        .descendants(d)
        .filter(|&n| dom.element(n).is_some_and(|e| &*e.local_name == "p"))
        .collect();
    for (h, f) in [(1, 0), (0, 4), (3, 2)] {
        let state = State {
            hovered: Some(ps[h]),
            focused: Some(ps[f]),
        };
        check_dom(&dom, d, &state, html);
    }
}

#[test]
fn shadow_hosts_and_slotted_elements() {
    let light = "<style>.h { color: red } .h > span { margin: 1px }</style>\
                 <div><div class=h id=h1><span class=s>a</span><span class=s>b</span></div>\
                 <div class=h id=h2><span class=s>c</span><span class=s>d</span></div>\
                 <div class=h><span class=s>e</span></div></div>";
    let shadow = "<style>:host { padding: 1px } ::slotted(.s) { color: blue } p { margin: 2px }\
                  p:first-child { width: 3px }</style><p></p><p></p><slot></slot><p></p>";
    let (mut dom, doc) = Dom::parse_html(light, ParseOptions::default());
    for id in ["h1", "h2"] {
        let host = dom
            .descendants(doc)
            .find(|&n| dom.get_attribute(n, "id") == Some(id))
            .expect("host");
        let root = dom.attach_shadow_root(host, ShadowRootData::new(host, ShadowRootMode::Open));
        let frag = rustomium_dom::parse_fragment(&mut dom, host, shadow);
        let kids: Vec<NodeId> = dom.children(frag).collect();
        for k in kids {
            dom.append_child(root, k).expect("append");
        }
    }
    let hits = check_dom(&dom, doc, &crate::matching::NoElementState, "shadow");
    assert!(hits > 0, "nothing shared");
}

#[test]
fn unique_ids_no_selector_mentions_share() {
    let items: String = (0..30)
        .map(|i| format!("<li id=item-{i} class=item><span id=t-{i}>x</span></li>"))
        .collect();
    let hits = check(&format!(
        "<style>.item {{ color: red }} .item span {{ margin: 1px }}</style><ul>{items}</ul>"
    ));
    assert!(hits >= 50, "{hits} shared");
    // IDs that selectors mention, in any place.
    for css in [
        "#item-3 { color: blue }",
        "#t-4 { color: blue }",
        ":is(#item-5, .z) span { color: blue }",
        "li:not(#item-6) { color: blue }",
        "#item-7 > span { color: blue }",
        "li:has(#t-8) { color: blue }",
        "li:nth-child(1 of #item-9, #item-10) { color: blue }",
        "[id=item-11] { color: blue }",
        "[id^=item-1] span { color: blue }",
    ] {
        check(&format!(
            "<style>.item {{ color: red }} {css}</style><ul>{items}</ul>"
        ));
    }
}

#[test]
fn shadow_trees_with_the_same_sheets_share() {
    // A list of components (as TodoMVC's web components): each item's
    // shadow root adopts the same sheets; what depends on the host is
    // in `:host()` selectors.
    let items: String = (0..12)
        .map(|i| {
            let class = if i % 3 == 0 { " class=done" } else { "" };
            format!("<todo-item{class}></todo-item>")
        })
        .collect();
    let light = format!(
        "<style>todo-item {{ margin: 1px }}</style><ul id=list>{items}</ul><todo-item></todo-item>"
    );
    let shared_sheets = vec![
        "*, *::before, *::after { box-sizing: border-box } button { color: green }".to_owned(),
        ":host { display: block } :host(.done) .text { color: gray }          :host(:last-child) > .item { border-bottom: 0 } .item { padding: 2px }          .item .text::before { content: 'x' } .toggle:checked + .text { color: red }"
            .to_owned(),
    ];
    let tree = "<div class=item><input class=toggle type=checkbox><span class=text>t</span>                <button>b</button></div>";
    let (mut dom, doc) = Dom::parse_html(&light, ParseOptions::default());
    let hosts: Vec<NodeId> = dom
        .descendants(doc)
        .filter(|&n| {
            dom.element(n)
                .is_some_and(|e| &*e.local_name == "todo-item")
        })
        .collect();
    for (n, &host) in hosts.iter().enumerate() {
        let root = dom.attach_shadow_root(host, ShadowRootData::new(host, ShadowRootMode::Open));
        let frag = rustomium_dom::parse_fragment(&mut dom, host, tree);
        let kids: Vec<NodeId> = dom.children(frag).collect();
        for k in kids {
            dom.append_child(root, k).expect("append");
        }
        // The last host has other sheets (it must not share with the
        // others' trees).
        let sheets = if n + 1 == hosts.len() {
            vec![".item { padding: 7px } .text { color: blue }".to_owned()]
        } else {
            shared_sheets.clone()
        };
        dom.set_adopted_style_sheets(root, sheets);
    }
    // A checked box in one item.
    let toggle = dom
        .shadow_including_descendants(doc)
        .into_iter()
        .filter(|&n| dom.get_attribute(n, "class") == Some("toggle"))
        .nth(4)
        .expect("toggle");
    dom.set_attribute(toggle, "checked", "");
    let hits = check_dom(&dom, doc, &crate::matching::NoElementState, "same sheets");
    // Most hosts and most of their trees' elements.
    assert!(hits >= 30, "{hits} shared");
}

// ---------------------------------------------------------------------
// Rule maps merged from per-sheet maps: sheets inserted and removed in
// the middle of the list, changed through the CSSOM, with layers,
// `@keyframes` and `@font-face` across sheets.
// ---------------------------------------------------------------------

fn style_element(dom: &mut Dom, d: NodeId, css: &str) -> NodeId {
    let el = dom.create_element(
        d,
        Some(rustomium_dom::Namespace::Html),
        None,
        "style",
        Vec::new(),
    );
    let t = dom.create_text(d, css);
    let _ = dom.append_child(el, t);
    el
}

#[test]
fn sheets_removed_inside_other_nodes() {
    // The sheet list is kept while no removed node held a sheet owner:
    // removed text, wrappers holding `<style>` elements, a wrapper too
    // big to look through, and an owner moved out of a removed wrapper.
    let html = "<!doctype html><body><div id=w1><style>.x { color: red }</style></div>\
                <p class=\"x y z\">text</p></body>";
    let mut dom = Dom::new();
    let d = parse_document(&mut dom, html, ParseOptions::default());
    let find = |dom: &Dom, name: &str| {
        dom.descendants(d)
            .find(|&n| dom.element(n).is_some_and(|e| &*e.local_name == name))
            .expect(name)
    };
    let body = find(&dom, "body");
    let p = find(&dom, "p");
    let w1 = find(&dom, "div");
    let div = |dom: &mut Dom| {
        dom.create_element(
            d,
            Some(rustomium_dom::Namespace::Html),
            None,
            "div",
            Vec::new(),
        )
    };
    // A wrapper with more nodes than are looked through, its `<style>` last.
    let w2 = div(&mut dom);
    for _ in 0..1100 {
        let c = div(&mut dom);
        let _ = dom.append_child(w2, c);
    }
    let s2 = style_element(&mut dom, d, ".y { margin-top: 3px }");
    let _ = dom.append_child(w2, s2);
    let _ = dom.append_child(body, w2);
    let w3 = div(&mut dom);
    let s3 = style_element(&mut dom, d, ".z { padding-left: 2px }");
    let _ = dom.append_child(w3, s3);
    let _ = dom.append_child(body, w3);
    // (A long list: answered by what the removed nodes hold first.)
    for i in 0..20 {
        let s = style_element(&mut dom, d, &format!(".u{i} {{ color: blue }}"));
        let _ = dom.append_child(body, s);
    }
    let mut stylist = Stylist::new();
    let check = |dom: &Dom, stylist: &mut Stylist, what: &str| {
        let styles = stylist.resolve(dom, d, &DEVICE);
        let full = Stylist::new().resolve_unshared(dom, d, &DEVICE);
        assert_same(dom, d, &styles, &full, what);
    };
    check(&dom, &mut stylist, "start");
    let text = dom.first_child(p).expect("text");
    let _ = dom.remove_child(p, text);
    check(&dom, &mut stylist, "text removed");
    let _ = dom.remove_child(body, w1);
    check(&dom, &mut stylist, "wrapper removed");
    let _ = dom.append_child(body, w1);
    check(&dom, &mut stylist, "wrapper inserted again");
    let _ = dom.remove_child(body, w2);
    check(&dom, &mut stylist, "big wrapper removed");
    // Removed, then its `<style>` moved out of it into a detached node.
    let _ = dom.remove_child(body, w3);
    let elsewhere = div(&mut dom);
    let _ = dom.remove_child(w3, s3);
    let _ = dom.append_child(elsewhere, s3);
    check(&dom, &mut stylist, "owner moved out of a removed wrapper");
    let _ = dom.remove_child(body, w1);
    check(&dom, &mut stylist, "wrapper removed again");
}

#[test]
fn sheets_inserted_and_removed_mid_list() {
    let html = "<!doctype html><head><style>@layer b, a; .x { color: red } @keyframes k { to { margin-left: 1px } }\
                @font-face { font-family: f1; src: url(a.woff) }</style>\
                <style>@layer a { .x { margin-top: 1px } } .y { animation: k 1s }</style></head>\
                <body><p class=x></p><p class=y></p><p class=\"x y\"></p></body>";
    let mut dom = Dom::new();
    let d = parse_document(&mut dom, html, ParseOptions::default());
    let head = dom
        .descendants(d)
        .find(|&n| dom.element(n).is_some_and(|e| &*e.local_name == "head"))
        .expect("head");
    let mut stylist = Stylist::new();
    let sheets = [
        "@layer c { .x { color: green } } @layer b { .x { color: blue; padding: 1px } }",
        "@keyframes k { to { margin-left: 2px } } .x { width: 5px }\
         @font-face { font-family: f2; src: url(b.woff) }",
        "@layer a.inner { .y { color: purple } } @layer a { .y { color: gray } }",
        "@import url(missing.css) layer(z); @layer z { .x { height: 1px } } .x { color: olive }",
        "@layer { .y { margin: 3px } } @layer b.c { .x { border-top: 1px solid } }",
        "@font-face { font-family: f1; src: url(c.woff) }",
    ];
    let mut inserted: Vec<NodeId> = Vec::new();
    let mut seed = 7u64;
    for step in 0..60 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let r = (seed >> 33) as usize;
        if inserted.len() > 3 || (!inserted.is_empty() && r.is_multiple_of(3)) {
            let el = inserted.remove(r % inserted.len());
            let _ = dom.remove_child(head, el);
        } else {
            let el = style_element(&mut dom, d, sheets[r % sheets.len()]);
            let kids: Vec<NodeId> = dom.element_children(head).collect();
            let at = kids.get((r / 7) % (kids.len() + 1)).copied();
            let _ = dom.insert_before(head, el, at);
            inserted.push(el);
        }
        if step % 4 == 0
            && let Some(&el) = inserted.first()
        {
            // A sheet changed through the CSSOM.
            let text: String = dom
                .children(el)
                .filter_map(|c| dom.character_data(c).map(str::to_owned))
                .collect();
            dom.set_style_cssom_text(
                el,
                Some((text.clone(), format!("{text} .y {{ color: teal }}"))),
            );
        }
        let styles = stylist.resolve(&dom, d, &DEVICE);
        let full = Stylist::new().resolve_unshared(&dom, d, &DEVICE);
        assert_same(&dom, d, &styles, &full, &format!("step {step}"));
        let faces = |s: &mut Stylist| {
            s.font_faces(&dom, d, &DEVICE)
                .iter()
                .map(|f| format!("{f:?}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            faces(&mut stylist),
            faces(&mut Stylist::new()),
            "step {step}"
        );
    }
}

/// SVG shapes at their own positions share the rest of their styles; their
/// geometry attributes still give their values, below author rules.
#[test]
fn svg_shapes_with_their_own_geometry_share() {
    let shapes: String = (0..20)
        .map(|i| format!("<rect x='{i}' y='{}' width='3' height='{i}.5' fill='red'/><circle cx='{i}' cy='2' r='1'/>", 2 * i))
        .collect();
    let html = format!(
        "<style>.k {{ x: 9px; r: 4px }}</style><svg>{shapes}\
         <rect id=a x='3' width='2' height='1em'/><rect id=b style='x:3px;width:2px;height:1em'/>\
         <rect id=c class=k x='1'/><rect id=d style='x:9px;r:4px'/>\
         <circle id=e class=k r='1' cx='5%'/><circle id=f style='x:9px;r:4px;cx:5%'/>\
         <circle id=g1 cx='7' cy='7' r='3'/><circle id=g2 cx='7' cy='7' r='3'/><circle id=h cx='7' cy='7' r='4'/></svg>"
    );
    let hits = check_with(&html, &crate::matching::NoElementState);
    assert!(hits >= 30, "{hits} shared");
    let mut dom = Dom::new();
    let d = parse_document(&mut dom, &html, ParseOptions::default());
    let styles = Stylist::new().resolve(&dom, d, &DEVICE);
    let by_id = |id: &str| {
        let n = dom
            .descendants(d)
            .find(|&n| dom.get_attribute(n, "id") == Some(id))
            .expect("element");
        styles.element_styles(n).expect("styled").primary.clone()
    };
    for (a, b) in [("a", "b"), ("c", "d"), ("e", "f")] {
        let (x, y) = (by_id(a), by_id(b));
        let (diffs, _) = crate::verify::value_differences(&x, &y);
        assert!(diffs.is_empty(), "#{a} and #{b}: {diffs:?}");
    }
    // Shapes alike share the style with their geometry too; others do not.
    let (g1, g2, h) = (by_id("g1"), by_id("g2"), by_id("h"));
    assert!(std::sync::Arc::ptr_eq(&g1, &g2), "alike shapes share");
    assert!(!std::sync::Arc::ptr_eq(&g1, &h));
    assert!(!crate::verify::value_differences(&g1, &h).0.is_empty());
}
