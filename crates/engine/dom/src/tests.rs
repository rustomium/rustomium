use crate::testing::{dump, tree_construction};
use crate::{
    DocumentMode, Dom, DomException, Namespace, NodeData, NodeId, NodeType, ParseOptions,
    parse_document, parse_fragment, serialize_children, serialize_node,
};

fn doc(input: &str) -> String {
    tree_construction(input, None, false)
}

fn frag(context: &str, input: &str) -> String {
    tree_construction(input, Some(context), false)
}

fn lines(expected: &[&str]) -> String {
    expected
        .iter()
        .map(|l| format!("| {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

// ----------------------------------------------------------------------
// Tree construction
// ----------------------------------------------------------------------

#[test]
fn adoption_agency_misnested_b_and_p() {
    assert_eq!(
        doc("<b>1<p>2</b>3</p>"),
        lines(&[
            "<html>",
            "  <head>",
            "  <body>",
            "    <b>",
            "      \"1\"",
            "    <p>",
            "      <b>",
            "        \"2\"",
            "      \"3\"",
        ])
    );
}

#[test]
fn adoption_agency_nested_anchors() {
    assert_eq!(
        doc("<a><p>X<a>Y</a>Z</p></a>"),
        lines(&[
            "<html>",
            "  <head>",
            "  <body>",
            "    <a>",
            "    <p>",
            "      <a>",
            "        \"X\"",
            "      <a>",
            "        \"Y\"",
            "      \"Z\"",
        ])
    );
}

#[test]
fn noahs_ark_keeps_three_identical_formatting_elements() {
    assert_eq!(
        doc("<p><b><b><b><b>x</p><p>y"),
        lines(&[
            "<html>",
            "  <head>",
            "  <body>",
            "    <p>",
            "      <b>",
            "        <b>",
            "          <b>",
            "            <b>",
            "              \"x\"",
            "    <p>",
            "      <b>",
            "        <b>",
            "          <b>",
            "            \"y\"",
        ])
    );
}

#[test]
fn foster_parenting_merges_text_before_the_table() {
    assert_eq!(
        doc("A<table>B<tr>C</tr>D</table>"),
        lines(&[
            "<html>",
            "  <head>",
            "  <body>",
            "    \"ABCD\"",
            "    <table>",
            "      <tbody>",
            "        <tr>",
        ])
    );
    assert_eq!(
        doc("<table><tr><div>x</div></tr></table>"),
        lines(&[
            "<html>",
            "  <head>",
            "  <body>",
            "    <div>",
            "      \"x\"",
            "    <table>",
            "      <tbody>",
            "        <tr>",
        ])
    );
}

#[test]
fn template_contents_live_in_a_separate_fragment() {
    assert_eq!(
        doc("<template><td>x</td></template>"),
        lines(&[
            "<html>",
            "  <head>",
            "    <template>",
            "      content",
            "        <td>",
            "          \"x\"",
            "  <body>",
        ])
    );
    let (dom, document) = Dom::parse_html("<template><p>x</p></template>", ParseOptions::default());
    let template = dom
        .descendants(document)
        .find(|&n| dom.is_html_element(n, "template"))
        .expect("template");
    assert!(!dom.has_children(template));
    let contents = dom.template_contents(template).expect("contents");
    assert_eq!(dom.node_type(contents), NodeType::DocumentFragment);
    assert!(
        matches!(dom.data(contents), NodeData::DocumentFragment { host: Some(h) } if *h == template)
    );
    assert_ne!(dom.node_document(contents), document);
    let p = dom.first_child(contents).expect("p");
    assert_eq!(dom.node_document(p), dom.node_document(contents));
    assert_eq!(serialize_children(&dom, template), "<p>x</p>");
}

#[test]
fn fragment_parsing_uses_the_context_element() {
    assert_eq!(frag("tr", "<td>x"), lines(&["<td>", "  \"x\""]));
    assert_eq!(
        frag("select", "<option>a<input>b"),
        lines(&["<option>", "  \"ab\""])
    );
    assert_eq!(frag("textarea", "<b>x</b>"), lines(&["\"<b>x</b>\""]));
    assert_eq!(frag("template", "<td>x"), lines(&["<td>", "  \"x\""]));
    assert_eq!(
        frag("svg svg", "<path/><div>"),
        lines(&["<svg path>", "<div>"])
    );
    assert_eq!(frag("body", "</html><!--c-->"), lines(&["<!-- c -->"]));
}

/// Text without markup in a context that inserts it as it comes is one
/// text node (no parser); other contexts still parse it.
#[test]
fn plain_text_fragments() {
    for context in ["div", "p", "textarea", "style", "pre", "span"] {
        for input in ["a b", "  ", "x\ny", "\u{e9}\u{1F600}"] {
            assert_eq!(
                frag(context, input),
                lines(&[&format!("\"{input}\"")]),
                "{context} {input:?}"
            );
        }
        assert_eq!(frag(context, ""), "", "{context}");
    }
    assert_eq!(frag("body", "x"), lines(&["\"x\""]));
    // Character references and carriage returns: the parser.
    assert_eq!(frag("p", "a&amp;b"), lines(&["\"a&b\""]));
    assert_eq!(frag("p", "a\r\nb"), lines(&["\"a\nb\""]));
    let mut dom = Dom::new();
    let document = dom.create_document();
    let div = dom.create_html_element(document, "div");
    let before = dom.len();
    let fragment = parse_fragment(&mut dom, div, "text");
    assert_eq!(dom.node_document(fragment), document);
    let text = dom.first_child(fragment).expect("text");
    assert_eq!(dom.node_document(text), document);
    assert_eq!(dom.len(), before + 2);
}

#[test]
fn fragment_result_belongs_to_the_context_document() {
    let mut dom = Dom::new();
    let document = dom.create_document();
    let div = dom.create_html_element(document, "div");
    let before = dom.len();
    let fragment = parse_fragment(&mut dom, div, "<p>a</p><template><b></b></template>");
    assert_eq!(dom.node_document(fragment), document);
    let p = dom.first_child(fragment).expect("p");
    assert_eq!(dom.node_document(p), document);
    assert_eq!(
        serialize_children(&dom, fragment),
        "<p>a</p><template><b></b></template>"
    );
    // fragment, p, "a", template, its contents and b; the temporary
    // document and root are freed; plus the template contents owner doc.
    assert_eq!(dom.len(), before + 7);
}

#[test]
fn quirks_mode_is_determined_from_the_doctype() {
    let mode = |input: &str| {
        let (dom, d) = Dom::parse_html(input, ParseOptions::default());
        dom.document_mode(d)
    };
    assert_eq!(mode("<!DOCTYPE html>"), DocumentMode::NoQuirks);
    assert_eq!(mode("<p>no doctype"), DocumentMode::Quirks);
    assert_eq!(
        mode("<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Transitional//EN\">"),
        DocumentMode::LimitedQuirks
    );
    assert_eq!(
        mode("<!DOCTYPE html PUBLIC \"-//W3C//DTD HTML 3.2 Final//EN\">"),
        DocumentMode::Quirks
    );
    // In quirks mode <table> does not close an open <p>.
    assert_eq!(
        doc("<p><table>"),
        lines(&["<html>", "  <head>", "  <body>", "    <p>", "      <table>"])
    );
    assert_eq!(
        doc("<!DOCTYPE html><p><table>"),
        lines(&[
            "<!DOCTYPE html>",
            "<html>",
            "  <head>",
            "  <body>",
            "    <p>",
            "    <table>"
        ])
    );
}

#[test]
fn scripting_flag_controls_noscript() {
    assert_eq!(
        tree_construction("<noscript><p>x</p></noscript>", None, true),
        lines(&[
            "<html>",
            "  <head>",
            "    <noscript>",
            "      \"<p>x</p>\"",
            "  <body>"
        ])
    );
    assert_eq!(
        tree_construction("<noscript><p>x</p></noscript>", None, false),
        lines(&[
            "<html>",
            "  <head>",
            "    <noscript>",
            "  <body>",
            "    <p>",
            "      \"x\""
        ])
    );
}

#[test]
fn foreign_content_name_and_attribute_adjustments() {
    assert_eq!(
        doc(
            "<svg viewbox=1 xlink:href=a><foreignobject><p>x</p></foreignobject></svg><math definitionurl=u></math>"
        ),
        lines(&[
            "<html>",
            "  <head>",
            "  <body>",
            "    <svg svg>",
            "      viewBox=\"1\"",
            "      xlink href=\"a\"",
            "      <svg foreignObject>",
            "        <p>",
            "          \"x\"",
            "    <math math>",
            "      definitionURL=\"u\"",
        ])
    );
}

#[test]
fn processing_instructions_and_comments_before_html() {
    assert_eq!(
        doc("<?x y><!--c--><p>"),
        lines(&[
            "<?x y?>",
            "<!-- c -->",
            "<html>",
            "  <head>",
            "  <body>",
            "    <p>"
        ])
    );
}

#[test]
fn deep_nesting_does_not_overflow_the_stack() {
    let input = "<div>".repeat(50_000);
    let (dom, document) = Dom::parse_html(&input, ParseOptions::default());
    let html = serialize_children(&dom, document);
    assert!(html.starts_with("<html><head></head><body><div><div>"));
    assert_eq!(dump(&dom, document).lines().count(), 50_003);
    drop(dom);
    let svg = format!("<svg>{}", "<g>".repeat(20_000));
    assert!(doc(&svg).ends_with("<svg g>"));
}

#[test]
fn never_panics_on_odd_input() {
    for input in [
        "",
        "\0",
        "<",
        "</",
        "<!",
        "<?",
        "<table><td><table></td>",
        "<frameset></frameset><noframes>",
        "<template><frameset>",
        "<math><annotation-xml encoding=text/html><svg><desc><td>",
        "<select><select><option><optgroup><hr>",
        "</br></p><body><html>",
        "<a><table><a>",
        "<b><table><td></b><i></table>x",
    ] {
        let _ = doc(input);
        for context in [
            "td", "table", "select", "svg svg", "math mi", "template", "html", "frameset",
        ] {
            let _ = frag(context, input);
        }
    }
}

// ----------------------------------------------------------------------
// DOM core
// ----------------------------------------------------------------------

#[test]
fn mutation_algorithms() {
    let mut dom = Dom::new();
    let d = dom.create_document();
    let html = dom.create_html_element(d, "html");
    dom.append_child(d, html).unwrap();
    let a = dom.create_html_element(d, "a");
    let b = dom.create_html_element(d, "b");
    let c = dom.create_html_element(d, "c");
    dom.append_child(html, a).unwrap();
    dom.append_child(html, c).unwrap();
    dom.insert_before(html, b, Some(c)).unwrap();
    assert_eq!(dom.children(html).collect::<Vec<_>>(), vec![a, b, c]);
    assert_eq!(dom.children(html).rev().collect::<Vec<_>>(), vec![c, b, a]);
    assert_eq!(dom.index(c), 2);

    // Inserting a node before itself is a no-op move.
    dom.insert_before(html, b, Some(b)).unwrap();
    assert_eq!(dom.children(html).collect::<Vec<_>>(), vec![a, b, c]);

    let x = dom.create_text(d, "x");
    assert_eq!(dom.replace_child(html, x, b), Ok(b));
    assert_eq!(dom.parent(b), None);
    assert_eq!(dom.children(html).collect::<Vec<_>>(), vec![a, x, c]);
    assert_eq!(dom.remove_child(html, a), Ok(a));
    assert_eq!(dom.remove_child(html, a), Err(DomException::NotFoundError));

    // A fragment's children move, the fragment is left empty.
    let f = dom.create_document_fragment(d);
    let f1 = dom.create_comment(d, "1");
    let f2 = dom.create_comment(d, "2");
    dom.append_child(f, f1).unwrap();
    dom.append_child(f, f2).unwrap();
    dom.insert_before(html, f, Some(c)).unwrap();
    assert!(!dom.has_children(f));
    assert_eq!(dom.children(html).collect::<Vec<_>>(), vec![x, f1, f2, c]);
}

#[test]
fn pre_insert_validity() {
    let mut dom = Dom::new();
    let d = dom.create_document();
    let html = dom.create_html_element(d, "html");
    dom.append_child(d, html).unwrap();
    let body = dom.create_html_element(d, "body");
    dom.append_child(html, body).unwrap();
    let text = dom.create_text(d, "t");
    let other = dom.create_html_element(d, "div");
    let doctype = dom.create_document_type(d, "html", "", "");
    let d2 = dom.create_document();

    use DomException::{HierarchyRequestError, NotFoundError};
    assert_eq!(dom.append_child(d, text), Err(HierarchyRequestError));
    assert_eq!(dom.append_child(d, other), Err(HierarchyRequestError));
    assert_eq!(dom.append_child(body, html), Err(HierarchyRequestError));
    assert_eq!(dom.append_child(body, body), Err(HierarchyRequestError));
    assert_eq!(dom.append_child(body, d2), Err(HierarchyRequestError));
    assert_eq!(dom.append_child(body, doctype), Err(HierarchyRequestError));
    assert_eq!(dom.append_child(text, other), Err(HierarchyRequestError));
    assert_eq!(
        dom.insert_before(html, other, Some(text)),
        Err(NotFoundError)
    );
    // A doctype may not follow the document element...
    assert_eq!(dom.append_child(d, doctype), Err(HierarchyRequestError));
    // ...but may precede it.
    assert_eq!(dom.insert_before(d, doctype, Some(html)), Ok(doctype));
    assert_eq!(dom.doctype(d), Some(doctype));
    assert_eq!(dom.document_element(d), Some(html));
    // An element may not be inserted before the doctype.
    dom.remove(html);
    assert_eq!(
        dom.insert_before(d, html, Some(doctype)),
        Err(HierarchyRequestError)
    );
    assert_eq!(dom.append_child(d, html), Ok(html));
}

#[test]
fn template_contents_are_host_including_ancestors() {
    let (mut dom, document) =
        Dom::parse_html("<template><div></div></template>", ParseOptions::default());
    let template = dom
        .descendants(document)
        .find(|&n| dom.is_html_element(n, "template"))
        .unwrap();
    let contents = dom.template_contents(template).unwrap();
    let div = dom.first_child(contents).unwrap();
    assert!(dom.is_host_including_inclusive_ancestor(template, div));
    assert_eq!(
        dom.append_child(div, template),
        Err(DomException::HierarchyRequestError)
    );
}

#[test]
fn adopt_moves_nodes_between_documents() {
    let mut dom = Dom::new();
    let d1 = dom.create_document();
    let d2 = dom.create_document();
    let div = dom.create_html_element(d1, "div");
    let template = dom.create_html_element(d1, "template");
    let inner = dom.create_text(d1, "x");
    dom.append_child(div, template).unwrap();
    let contents = dom.template_contents(template).unwrap();
    dom.append_child(contents, inner).unwrap();
    let body = dom.create_html_element(d2, "body");
    dom.append_child(body, div).unwrap();
    assert_eq!(dom.node_document(div), d2);
    assert_eq!(dom.node_document(template), d2);
    let owner2 = dom.template_contents_owner_document(d2);
    assert_eq!(dom.node_document(contents), owner2);
    assert_eq!(dom.node_document(inner), owner2);
}

#[test]
fn traversal_iterators() {
    let (dom, document) = Dom::parse_html("<p>a<b>c</b></p><i>", ParseOptions::default());
    let names: Vec<String> = dom
        .descendants(document)
        .map(|n| match dom.data(n) {
            NodeData::Element(e) => e.local_name.to_string(),
            NodeData::Text(t) => format!("#{t}"),
            NodeData::Document(_) => "#document".to_owned(),
            other => format!("{:?}", other.node_type()),
        })
        .collect();
    assert_eq!(
        names,
        [
            "#document",
            "html",
            "head",
            "body",
            "p",
            "#a",
            "b",
            "#c",
            "i"
        ]
    );
    let c = dom
        .descendants(document)
        .find(|&n| dom.character_data(n) == Some("c"))
        .unwrap();
    let ancestors: Vec<_> = dom.ancestors(c).collect();
    assert_eq!(ancestors.len(), 5);
    assert_eq!(dom.root(c), document);
    let body = dom
        .parent(dom.parent(dom.parent(c).unwrap()).unwrap())
        .unwrap();
    assert_eq!(dom.text_content(body).as_deref(), Some("ac"));
    assert_eq!(dom.element_children(body).count(), 2);
}

#[test]
fn attributes() {
    let mut dom = Dom::new();
    let d = dom.create_document();
    let e = dom.create_html_element(d, "div");
    assert!(dom.set_attribute(e, "ID", "a"));
    assert_eq!(dom.get_attribute(e, "id"), Some("a"));
    dom.set_attribute(e, "id", "b");
    assert_eq!(dom.element(e).unwrap().attributes.len(), 1);
    dom.set_attribute_ns(e, Some(Namespace::XLink), Some("xlink"), "href", "#x");
    assert_eq!(dom.get_attribute(e, "xlink:href"), Some("#x"));
    assert_eq!(
        dom.element(e)
            .unwrap()
            .attribute_ns(Some(&Namespace::XLink), "href"),
        Some("#x")
    );
    assert_eq!(dom.remove_attribute(e, "id").as_deref(), Some("b"));
    assert!(!dom.has_attribute(e, "id"));
}

#[test]
fn serializer() {
    let (dom, document) = Dom::parse_html(
        "<!DOCTYPE html><p title='a\"&amp;<>\u{a0}'>x &amp; y &lt; z\u{a0}<br><img src=i></p>\
         <script>a<b && c</script><!--c--><svg><a xlink:href=u xml:lang=en></a></svg>\
         <template><b>t</b></template><textarea>&lt;</textarea>",
        ParseOptions::default(),
    );
    assert_eq!(
        serialize_children(&dom, document),
        "<!DOCTYPE html><html><head></head><body>\
         <p title=\"a&quot;&amp;&lt;&gt;&nbsp;\">x &amp; y &lt; z&nbsp;<br><img src=\"i\"></p>\
         <script>a<b && c</script><!--c--><svg><a xlink:href=\"u\" xml:lang=\"en\"></a></svg>\
         <template><b>t</b></template><textarea>&lt;</textarea></body></html>"
    );
    let p = dom
        .descendants(document)
        .find(|&n| dom.is_html_element(n, "p"))
        .unwrap();
    assert!(serialize_node(&dom, p).starts_with("<p title="));
    let br = dom
        .descendants(document)
        .find(|&n| dom.is_html_element(n, "br"))
        .unwrap();
    assert_eq!(serialize_children(&dom, br), "");

    let mut dom = Dom::new();
    let d = dom.create_document();
    let pi = dom.create_processing_instruction(d, "xml-stylesheet", "href=a");
    let f = dom.create_document_fragment(d);
    dom.append_child(f, pi).unwrap();
    assert_eq!(serialize_children(&dom, f), "<?xml-stylesheet href=a?>");
}

#[test]
fn clone_node_copies_subtrees_and_template_contents() {
    let (mut dom, document) = Dom::parse_html(
        "<div id=a>x<template><i>t</i></template></div>",
        ParseOptions::default(),
    );
    let div = dom
        .descendants(document)
        .find(|&n| dom.is_html_element(n, "div"))
        .unwrap();
    let shallow = dom.clone_node(div, false);
    assert!(!dom.has_children(shallow));
    assert_eq!(dom.get_attribute(shallow, "id"), Some("a"));
    let deep = dom.clone_node(div, true);
    assert_eq!(serialize_node(&dom, deep), serialize_node(&dom, div));
    assert_eq!(dom.parent(deep), None);
}

#[test]
fn garbage_collection_frees_unreachable_nodes() {
    let mut dom = Dom::new();
    let document = parse_document(&mut dom, "<p>a</p><div>b</div>", ParseOptions::default());
    let total = dom.len();
    let div = dom
        .descendants(document)
        .find(|&n| dom.is_html_element(n, "div"))
        .unwrap();
    let b = dom.first_child(div).unwrap();
    dom.remove(div);
    // Nothing is freed while the detached subtree is still a root.
    assert_eq!(dom.collect_garbage([document, div]), 0);
    assert_eq!(dom.collect_garbage([document]), 2);
    assert!(!dom.contains(div) && !dom.contains(b));
    assert_eq!(dom.len(), total - 2);
    // A reflector keeps a node alive.
    let span = dom.create_html_element(document, "span");
    dom.set_reflector(span, Some(crate::Reflector(7)));
    assert_eq!(dom.collect_garbage([document]), 0);
    let mut edges = Vec::new();
    dom.trace_node(span, &mut |n| edges.push(n));
    assert_eq!(edges, vec![document]);
}

#[test]
fn freed_slots_are_reused_lowest_index_first() {
    let mut dom = Dom::new();
    let document = dom.create_document();
    let body = dom.create_html_element(document, "body");
    dom.append_child(document, body).unwrap();
    let garbage: Vec<NodeId> = (0..100)
        .map(|_| dom.create_html_element(document, "div"))
        .collect();
    let lowest = garbage.iter().map(|n| n.index()).min().unwrap();
    let slots = dom.slot_count();
    assert_eq!(dom.collect_garbage([document]), 100);
    // New nodes take the lowest free indices (not the most recently freed
    // ones), so live indices stay compact and the arena does not grow.
    let fresh: Vec<NodeId> = (0..10)
        .map(|_| dom.create_html_element(document, "p"))
        .collect();
    let indices: Vec<u32> = fresh.iter().map(|n| n.index()).collect();
    assert_eq!(indices, (lowest..lowest + 10).collect::<Vec<_>>());
    assert_eq!(dom.slot_count(), slots);
    assert!(dom.allocated() >= 112);
}

#[test]
fn html_image_count_follows_creation_and_collection() {
    let mut dom = Dom::new();
    let document = parse_document(&mut dom, "<img><svg><g/></svg>", ParseOptions::default());
    assert_eq!(dom.html_image_count(), 1);
    let detached = dom.create_html_element(document, "img");
    assert_eq!(dom.html_image_count(), 2);
    dom.collect_garbage([document]);
    assert!(!dom.contains(detached));
    assert_eq!(dom.html_image_count(), 1);
}

mod ranges {
    use crate::range::{BoundaryPoint, RangeBounds};
    use crate::{Dom, ParseOptions, parse_document};
    use std::cmp::Ordering;

    fn doc(html: &str) -> (Dom, crate::NodeId) {
        let mut dom = Dom::new();
        let d = parse_document(&mut dom, html, ParseOptions::default());
        (dom, d)
    }

    fn by_id(dom: &Dom, root: crate::NodeId, id: &str) -> crate::NodeId {
        dom.descendants(root)
            .find(|&n| dom.get_attribute(n, "id") == Some(id))
            .expect("element")
    }

    #[test]
    fn boundary_point_order_and_live_updates() {
        let (mut dom, d) = doc("<p id=p>ab<b id=b>cd</b>ef</p>");
        let p = by_id(&dom, d, "p");
        let b = by_id(&dom, d, "b");
        let t1 = dom.first_child(p).expect("text");
        let t2 = dom.first_child(b).expect("text");
        assert_eq!(
            dom.compare_points(BoundaryPoint::new(t1, 1), BoundaryPoint::new(t2, 0)),
            Ordering::Less
        );
        assert_eq!(
            dom.compare_points(BoundaryPoint::new(p, 2), BoundaryPoint::new(t2, 1)),
            Ordering::Greater
        );
        let r = dom.create_live_range(RangeBounds {
            start: BoundaryPoint::new(t1, 1),
            end: BoundaryPoint::new(p, 3),
        });
        // Inserting before the end's child index shifts it.
        let x = dom.create_html_element(d, "i");
        dom.insert(x, p, Some(b));
        assert_eq!(r.get().end, BoundaryPoint::new(p, 4));
        // Removing a node containing the start moves it to the parent.
        dom.remove(b);
        assert_eq!(r.get().end, BoundaryPoint::new(p, 3));
        // Replacing data adjusts offsets after the change.
        dom.replace_data(t1, 0, 0, "XYZ");
        assert_eq!(r.get().start, BoundaryPoint::new(t1, 4));
        dom.replace_data(t1, 2, 3, "");
        assert_eq!(r.get().start, BoundaryPoint::new(t1, 2));
        // A removed subtree pulls the start out with it.
        dom.remove(t1);
        assert_eq!(r.get().start, BoundaryPoint::new(p, 0));
    }

    #[test]
    fn serialize_range_and_selection() {
        let (mut dom, d) = doc("<p id=p>ab<b id=b>c&amp;d</b>ef</p>");
        let p = by_id(&dom, d, "p");
        let b = by_id(&dom, d, "b");
        let t1 = dom.first_child(p).expect("text");
        let t3 = dom.last_child(p).expect("text");
        let bounds = RangeBounds {
            start: BoundaryPoint::new(t1, 1),
            end: BoundaryPoint::new(t3, 1),
        };
        assert_eq!(dom.serialize_range(&bounds), "b<b id=\"b\">c&amp;d</b>e");
        dom.set_selection(d, Some(bounds), crate::SelectionDirection::Backwards);
        let s = dom.selection(d).expect("selection");
        assert_eq!(s.anchor(), Some(BoundaryPoint::new(t3, 1)));
        assert_eq!(s.focus(), Some(BoundaryPoint::new(t1, 1)));
        assert_eq!(dom.node_length(b), 1);
    }

    #[test]
    fn top_layer_and_inertness() {
        let (mut dom, d) = doc(
            "<div id=x inert><span id=s>a</span></div><dialog id=g open>b</dialog><p id=o>c</p>",
        );
        let s = by_id(&dom, d, "s");
        let g = by_id(&dom, d, "g");
        let o = by_id(&dom, d, "o");
        assert!(dom.is_inert(s));
        assert!(!dom.is_inert(o));
        dom.top_layer_add(g);
        dom.set_modal(g, true);
        assert!(dom.is_modal(g) && dom.in_top_layer(g));
        assert!(dom.is_inert(o) && !dom.is_inert(g));
        // Removing `open` closes the modal state.
        dom.remove_attribute(g, "open");
        assert!(!dom.is_modal(g) && !dom.is_inert(o));
    }
}

#[test]
fn a_full_change_log_forgets_only_its_older_half() {
    let mut dom = Dom::new();
    let document = dom.create_document();
    let e = dom.create_element(document, Some(Namespace::Html), None, "div", Vec::new());
    dom.append_child(document, e).expect("appended");
    let start = dom.version();
    let mut recent = start;
    for i in 0..120_000u32 {
        if i == 110_000 {
            recent = dom.version();
        }
        dom.set_attribute(e, "data-n", &i.to_string());
    }
    // The oldest changes are gone, but a consumer that caught up recently
    // still sees exactly what changed since (no full restyle).
    assert!(dom.changes_since(start).is_none());
    let since_recent = dom.changes_since(recent).expect("recent changes kept");
    assert_eq!(since_recent.len(), 10_000);
    assert!(
        dom.changes_since(dom.version())
            .is_some_and(<[_]>::is_empty)
    );
}

/// The fragment parser builds its nodes in a temporary document nobody
/// else knows: the log holds only what the fragment's children become
/// once they leave it (here, their insertion), not each node and
/// attribute of the parse.
#[test]
fn fragment_parsing_logs_only_what_leaves_the_parser() {
    use crate::DomChange;
    let mut dom = Dom::new();
    let document = parse_document(
        &mut dom,
        "<!DOCTYPE html><body><ul id=list></ul></body>",
        ParseOptions::default(),
    );
    let list = dom
        .descendants(document)
        .find(|&n| dom.get_attribute(n, "id") == Some("list"))
        .expect("list");
    let start = dom.version();
    let markup = "<li class=a><div><input type=checkbox><label>one</label></div></li>\
                  <li class=b><template><p>t</p></template></li>";
    let frag = parse_fragment(&mut dom, list, markup);
    assert!(dom.version() > start, "the version still moves on");
    let log: Vec<DomChange> = dom
        .changes_since(start)
        .expect("logged")
        .iter()
        .map(|&(_, c)| c)
        .collect();
    // (The context document gets a template contents owner document for
    // the template moved into the fragment: a change of it.)
    assert!(
        log.iter().all(|&c| c == DomChange::Data(document)),
        "nothing of the parse is logged: {log:?}"
    );
    let items: Vec<NodeId> = dom.children(frag).collect();
    assert_eq!(items.len(), 2);
    // Inserting the fragment logs the fragment's emptying and the
    // insertions; the subtrees came with their nodes and attributes.
    let before = dom.version();
    dom.append_child(list, frag).expect("inserted");
    let log: Vec<DomChange> = dom
        .changes_since(before)
        .expect("logged")
        .iter()
        .map(|&(_, c)| c)
        .collect();
    for &item in &items {
        assert!(log.contains(&DomChange::Inserted(item)), "{log:?}");
        assert_eq!(dom.parent(item), Some(list));
    }
    assert_eq!(dom.get_attribute(items[0], "class"), Some("a"));
    assert!(
        dom.descendants(items[0])
            .any(|n| dom.get_attribute(n, "type") == Some("checkbox"))
    );
    // A fragment the caller keeps out of the log: emptying it is not
    // logged, the insertions are.
    let frag = parse_fragment(&mut dom, list, "<li>x</li><li>y</li>");
    let items: Vec<NodeId> = dom.children(frag).collect();
    let before = dom.version();
    dom.stop_logging(frag);
    dom.replace_all(Some(frag), list);
    dom.resume_logging(frag);
    let log: Vec<DomChange> = dom
        .changes_since(before)
        .expect("logged")
        .iter()
        .map(|&(_, c)| c)
        .collect();
    assert!(!log.iter().any(|c| matches!(c, DomChange::Children(p) | DomChange::Removed { parent: p, .. } if *p == frag)), "{log:?}");
    for &item in &items {
        assert!(log.contains(&DomChange::Inserted(item)), "{log:?}");
    }
    // Logging resumed: later changes of the fragment are logged.
    let before = dom.version();
    let e = dom.create_element(document, Some(Namespace::Html), None, "p", Vec::new());
    dom.append_child(frag, e).expect("appended");
    assert!(
        dom.changes_since(before)
            .expect("logged")
            .iter()
            .any(|&(_, c)| c == DomChange::Children(frag))
    );
}

#[test]
fn style_attribute_changes_are_told_apart() {
    let mut dom = Dom::new();
    let document = dom.create_document();
    let e = dom.create_element(document, Some(Namespace::Html), None, "div", Vec::new());
    dom.append_child(document, e).expect("appended");
    let start = dom.version();
    dom.style_attribute_mut(e)
        .expect("element")
        .attributes
        .push(crate::Attribute::new("style", "color: red"));
    dom.set_attribute(e, "class", "a");
    dom.style_attribute_mut(e).expect("element").attributes[0].value = "color: blue".into();
    let log: Vec<(u64, bool)> = dom
        .changes_since(start)
        .expect("logged")
        .iter()
        .map(|&(v, c)| {
            assert_eq!(c, crate::DomChange::Data(e));
            (v, dom.is_style_attribute_change(v))
        })
        .collect();
    assert_eq!(
        log.iter().map(|l| l.1).collect::<Vec<_>>(),
        [true, false, true]
    );
    assert_eq!(dom.get_attribute(e, "style"), Some("color: blue"));
    // The parsed style kept with the element goes with it.
    dom.set_inline_style(e, Some(std::sync::Arc::new(5u32)));
    assert!(dom.inline_style(e).is_some_and(|s| s.is::<u32>()));
    assert!(dom.take_inline_style(e).is_some() && dom.inline_style(e).is_none());
    dom.set_inline_style(e, Some(std::sync::Arc::new(5u32)));
    dom.remove_child(document, e).expect("removed");
    dom.free_subtree(e);
    let f = dom.create_element(document, Some(Namespace::Html), None, "div", Vec::new());
    assert!(dom.inline_style(f).is_none());
    // Forgotten with the log.
    dom.bump_version();
    assert!(!log.iter().any(|&(v, _)| dom.is_style_attribute_change(v)));
}

// ----------------------------------------------------------------------
// Cached sibling indices and tree order
// ----------------------------------------------------------------------

/// The index by walking the previous siblings (the definition).
fn naive_index(dom: &Dom, n: crate::NodeId) -> usize {
    let mut i = 0;
    let mut cur = dom.previous_sibling(n);
    while let Some(c) = cur {
        i += 1;
        cur = dom.previous_sibling(c);
    }
    i
}

#[test]
fn cached_indices_follow_every_kind_of_mutation() {
    let mut dom = Dom::new();
    let d = dom.create_document();
    let a = dom.create_html_element(d, "div");
    let b = dom.create_html_element(d, "div");
    dom.append_child(d, a).unwrap();
    dom.append_child(a, b).unwrap();
    let mut nodes = Vec::new();
    // A deterministic pseudo-random mix of appends, inserts, removals and
    // moves between two parents, checking every index after each step.
    let mut seed = 0x2545_f491u32;
    let mut rnd = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as usize % n.max(1)
    };
    for step in 0..2000 {
        let parent = if rnd(3) == 0 { b } else { a };
        match rnd(5) {
            0 | 1 => {
                let t = dom.create_text(d, "x");
                dom.append_child(parent, t).unwrap();
                nodes.push(t);
            }
            2 => {
                let t = dom.create_text(d, "y");
                let kids: Vec<_> = dom.children(parent).collect();
                let before = (!kids.is_empty()).then(|| kids[rnd(kids.len())]);
                dom.insert_before(parent, t, before).unwrap();
                nodes.push(t);
            }
            3 if !nodes.is_empty() => {
                let n = nodes[rnd(nodes.len())];
                dom.remove(n);
            }
            _ if !nodes.is_empty() => {
                // Move a node (possibly to the other parent).
                let n = nodes[rnd(nodes.len())];
                dom.append_child(parent, n).unwrap();
            }
            _ => {}
        }
        for &n in &nodes {
            assert_eq!(dom.index(n), naive_index(&dom, n), "step {step}");
        }
        assert_eq!(dom.child_count(a), dom.children(a).count());
        assert_eq!(dom.child_count(b), dom.children(b).count());
    }
}

#[test]
fn sibling_index_is_constant_time_amortized() {
    // Appending N children and asking each new child's index (what live
    // range bookkeeping and Range offsets do) must not walk the siblings
    // every time.
    const N: usize = 20_000;
    let mut dom = Dom::new();
    let d = dom.create_document();
    let list = dom.create_html_element(d, "ul");
    dom.append_child(d, list).unwrap();
    let mut items = Vec::new();
    for i in 0..N {
        let li = dom.create_html_element(d, "li");
        dom.append_child(list, li).unwrap();
        assert_eq!(dom.index(li), i);
        assert_eq!(dom.child_count(list), i + 1);
        items.push(li);
    }
    // Removing from the end keeps the cache too.
    for _ in 0..N / 2 {
        let last = items.pop().unwrap();
        dom.remove(last);
        assert_eq!(dom.index(*items.last().unwrap()), items.len() - 1);
    }
    // One insertion at the front invalidates the cache once: the next
    // queries cost one pass over the children, then O(1) each.
    let first = dom.create_html_element(d, "li");
    dom.insert_before(list, first, Some(items[0])).unwrap();
    for (i, &li) in items.iter().enumerate() {
        assert_eq!(dom.index(li), i + 1);
    }
    assert!(
        dom.index_work() < 4 * N as u64,
        "sibling index work {} for {N} children",
        dom.index_work()
    );
}

#[test]
fn tree_order_is_cheap_on_long_sibling_lists() {
    const N: usize = 20_000;
    let mut dom = Dom::new();
    let d = dom.create_document();
    let root = dom.create_html_element(d, "div");
    dom.append_child(d, root).unwrap();
    let mut texts = Vec::new();
    for _ in 0..N {
        let line = dom.create_html_element(d, "div");
        let t = dom.create_text(d, "line");
        dom.append_child(line, t).unwrap();
        dom.append_child(root, line).unwrap();
        texts.push(t);
    }
    let work0 = dom.index_work();
    // Comparing every text node with the first and the last (what range
    // geometry does per text box) was quadratic with sibling walks.
    let (first, last) = (texts[0], texts[N - 1]);
    for &t in &texts[1..N - 1] {
        assert_eq!(dom.tree_order(first, t), std::cmp::Ordering::Less);
        assert_eq!(dom.tree_order(t, last), std::cmp::Ordering::Less);
        let p = crate::BoundaryPoint::new(t, 0);
        assert_eq!(
            dom.compare_points(crate::BoundaryPoint::new(root, 0), p),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            dom.compare_points(crate::BoundaryPoint::new(root, N as u32), p),
            std::cmp::Ordering::Greater
        );
    }
    assert!(
        dom.index_work() - work0 <= 2 * N as u64,
        "tree order work {}",
        dom.index_work() - work0
    );
    // Ancestors first; different trees are consistent.
    assert_eq!(dom.tree_order(root, first), std::cmp::Ordering::Less);
    assert_eq!(dom.tree_order(first, root), std::cmp::Ordering::Greater);
    let other = dom.create_html_element(d, "p");
    let o = dom.tree_order(other, first);
    assert_ne!(o, std::cmp::Ordering::Equal);
    assert_eq!(dom.tree_order(first, other), o.reverse());
}

#[test]
fn live_range_bookkeeping_does_not_walk_long_child_lists() {
    // A selection in a long list, and children inserted before the last one
    // and removed (an editor rendering lines): each insertion and removal
    // used to find the child's index by walking its previous siblings.
    const N: usize = 20_000;
    let mut dom = Dom::new();
    let d = dom.create_document();
    let list = dom.create_html_element(d, "div");
    dom.append_child(d, list).unwrap();
    let end = dom.create_html_element(d, "span");
    dom.append_child(list, end).unwrap();
    let range = dom.create_live_range(crate::RangeBounds {
        start: crate::BoundaryPoint::new(list, 0),
        end: crate::BoundaryPoint::new(list, 1),
    });
    let work = dom.index_work();
    let mut kids = Vec::new();
    for _ in 0..N {
        let line = dom.create_html_element(d, "div");
        dom.insert_before(list, line, Some(end)).unwrap();
        kids.push(line);
    }
    // The range's end (after the span) moved with every insertion.
    assert_eq!(range.get().end.offset, N as u32 + 1);
    assert_eq!(range.get().start.offset, 0);
    for &k in kids.iter().rev() {
        dom.remove(k);
    }
    assert_eq!(range.get().end.offset, 1);
    assert!(
        dom.index_work() - work < 4 * N as u64,
        "index work {}",
        dom.index_work() - work
    );
    // A point inside a removed node moves to the parent at its index.
    let a = dom.create_html_element(d, "b");
    let b = dom.create_html_element(d, "i");
    let t = dom.create_text(d, "text");
    dom.insert_before(list, a, Some(end)).unwrap();
    dom.insert_before(list, b, Some(end)).unwrap();
    dom.append_child(b, t).unwrap();
    let r2 = dom.create_live_range(crate::RangeBounds::collapsed_at(crate::BoundaryPoint::new(
        t, 2,
    )));
    dom.remove(b);
    assert_eq!(r2.get().start, crate::BoundaryPoint::new(list, 1));
}

#[test]
fn document_versions_count_the_changes_of_one_document() {
    let mut dom = Dom::new();
    let a = parse_document(&mut dom, "<p id=p>one</p>", ParseOptions::default());
    let b = parse_document(
        &mut dom,
        "<div id=d><span>two</span></div>",
        ParseOptions::default(),
    );
    let find = |dom: &Dom, doc: NodeId, name: &str| {
        dom.descendants(doc)
            .find(|&n| dom.element(n).is_some_and(|e| &*e.local_name == name))
            .expect("element")
    };
    let (p, d, span) = (
        find(&dom, a, "p"),
        find(&dom, b, "div"),
        find(&dom, b, "span"),
    );
    let versions = |dom: &Dom| (dom.document_version(a), dom.document_version(b));

    // Attributes, text, insertions and removals count for their document.
    let (va, vb) = versions(&dom);
    let global = dom.version();
    dom.set_attribute(d, "class", "x");
    let text = dom.first_child(span).expect("text");
    dom.replace_data(text, 0, 1, "T");
    let extra = dom.create_html_element(b, "b");
    dom.append_child(d, extra).expect("append");
    dom.remove(extra);
    assert_eq!(dom.document_version(a), va);
    assert_ne!(dom.document_version(b), vb);
    assert_ne!(dom.version(), global);
    // Changes of disconnected nodes count for their node document too.
    let (va, vb) = versions(&dom);
    dom.set_attribute(extra, "class", "y");
    assert_eq!(dom.document_version(a), va);
    assert_ne!(dom.document_version(b), vb);
    // And back to the first document.
    let (va, vb) = versions(&dom);
    dom.set_attribute(p, "class", "x");
    assert_ne!(dom.document_version(a), va);
    assert_eq!(dom.document_version(b), vb);

    // Adoption counts for both documents, whether the node was in a tree
    // or not.
    let (va, vb) = versions(&dom);
    dom.append_child(p, span).expect("append");
    assert_eq!(dom.node_document(span), a);
    assert_eq!(dom.node_document(text), a);
    assert_ne!(dom.document_version(a), va);
    assert_ne!(dom.document_version(b), vb);
    let (va, vb) = versions(&dom);
    dom.adopt(extra, a);
    assert_ne!(dom.document_version(a), va);
    assert_ne!(dom.document_version(b), vb);
    // Afterwards its changes count for the new document only.
    let (va, vb) = versions(&dom);
    dom.set_attribute(extra, "class", "z");
    dom.set_attribute(span, "class", "z");
    assert_ne!(dom.document_version(a), va);
    assert_eq!(dom.document_version(b), vb);

    // Form state and shadow trees.
    let (va, vb) = versions(&dom);
    dom.control_state_mut(d);
    assert_ne!(dom.document_version(b), vb);
    let vb = dom.document_version(b);
    let root = dom.attach_shadow_root(
        d,
        crate::ShadowRootData::new(d, crate::ShadowRootMode::Open),
    );
    assert_ne!(dom.document_version(b), vb);
    let vb = dom.document_version(b);
    let inside = dom.create_html_element(b, "i");
    dom.append_child(root, inside).expect("append");
    assert_eq!(dom.node_document(inside), b);
    assert_ne!(dom.document_version(b), vb);
    assert_eq!(dom.document_version(a), va);

    // Changes the arena cannot attribute count for every document.
    let (va, vb) = versions(&dom);
    dom.bump_version();
    assert_ne!(dom.document_version(a), va);
    assert_ne!(dom.document_version(b), vb);

    // Versions never repeat for a document.
    let mut seen = std::collections::HashSet::new();
    for i in 0..50 {
        let target = if i % 3 == 0 { p } else { d };
        dom.set_attribute(target, "data-i", &i.to_string());
        if i % 7 == 0 {
            dom.bump_version();
        }
        assert!(seen.insert(versions(&dom)));
    }
}

#[test]
fn class_words_follow_the_class_attribute() {
    use crate::class_token_bits as bits;
    let mut dom = Dom::new();
    let document = dom.create_document();
    let e = dom.create_element(document, Some(Namespace::Html), None, "div", Vec::new());
    let word = |dom: &Dom| dom.element(e).expect("element").class_word();
    assert_eq!(word(&dom), 0);
    dom.set_attribute(e, "class", " a\tB ");
    assert_eq!(word(&dom), bits(b"a") | bits(b"b"));
    // (Case-folded: one word for quirks mode too.)
    assert_eq!(bits(b"B"), bits(b"b"));
    dom.element_mut(e).expect("element").attributes[0].value = "c".into();
    assert_eq!(word(&dom), bits(b"c"));
    if let crate::NodeData::Element(el) = dom.data_mut(e) {
        el.attributes.clear();
    }
    assert_eq!(word(&dom), 0);
    dom.set_attribute(e, "class", "d");
    let copy = dom.element(e).expect("element").clone();
    assert_eq!(copy.class_word(), bits(b"d"));
    dom.remove_attribute(e, "class");
    assert_eq!(word(&dom), 0);
}

#[test]
fn attribute_words_follow_the_attributes() {
    use crate::class_token_bits as bits;
    let mut dom = Dom::new();
    let document = dom.create_document();
    let e = dom.create_element(document, Some(Namespace::Html), None, "div", Vec::new());
    let word = |dom: &Dom| dom.element(e).expect("element").attribute_word();
    assert_eq!(word(&dom), 0);
    dom.set_attribute(e, "data-id", "1");
    assert_eq!(word(&dom), bits(b"data-id"));
    dom.set_attribute(e, "data-id", "2");
    dom.set_attribute(e, "title", "t");
    assert_eq!(word(&dom), bits(b"data-id") | bits(b"title"));
    dom.remove_attribute(e, "data-id");
    assert_eq!(word(&dom), bits(b"title"));
    let copy = dom.element(e).expect("element").clone();
    assert_eq!(copy.attribute_word(), bits(b"title"));
    dom.element_mut(e).expect("element").attributes.clear();
    assert_eq!(word(&dom), 0);
}

/// [`Dom::descendant_elements`] gives the elements of
/// [`Dom::descendants`], without the root, from any node of the tree.
#[test]
fn descendant_elements_are_the_element_descendants() {
    let mut dom = Dom::new();
    crate::parse_document(
        &mut dom,
        "<!doctype html><title>t</title><div>a<p><b>x</b>y</p><!--c--><ul><li>1<li>2</ul></div><i></i>",
        Default::default(),
    );
    let mut nodes = 0;
    for root in dom.all_nodes().collect::<Vec<_>>() {
        nodes += 1;
        let want: Vec<_> = dom
            .descendants(root)
            .skip(1)
            .filter(|&n| dom.element(n).is_some())
            .collect();
        let mut it = dom.descendant_elements(root);
        let got: Vec<_> = it.by_ref().map(|(n, _)| n).collect();
        assert_eq!(got, want);
        assert!(it.next().is_none());
    }
    assert!(nodes > 12);
}

/// The id index follows id changes, insertions, removals and scopes, and
/// answers with the first element in tree order.
#[test]
fn elements_by_id() {
    let mut dom = Dom::new();
    let document = parse_document(
        &mut dom,
        "<div id=a></div><p><span id=b></span><i id=a></i></p>",
        ParseOptions::default(),
    );
    let body = dom
        .descendant_elements(document)
        .find(|&(_, e)| &*e.local_name == "body")
        .unwrap()
        .0;
    let div = dom.first_child(body).unwrap();
    let p = dom.next_sibling(div).unwrap();
    let span = dom.first_child(p).unwrap();
    let i = dom.next_sibling(span).unwrap();
    assert_eq!(dom.first_element_with_id(document, "a"), Some(div));
    assert_eq!(dom.elements_with_id(document, "a"), vec![div, i]);
    assert_eq!(dom.first_element_with_id(p, "a"), Some(i));
    assert_eq!(dom.first_element_with_id(document, "A"), None);
    assert_eq!(dom.first_element_with_id(document, ""), None);
    // The scope itself is not below itself.
    assert_eq!(dom.first_element_with_id(span, "b"), None);
    // Id changes.
    dom.set_attribute(div, "id", "c");
    assert_eq!(dom.first_element_with_id(document, "a"), Some(i));
    assert_eq!(dom.first_element_with_id(document, "c"), Some(div));
    dom.remove_attribute(div, "id");
    assert_eq!(dom.first_element_with_id(document, "c"), None);
    // Moves: the first in tree order wins.
    dom.set_attribute(div, "id", "b");
    assert_eq!(dom.first_element_with_id(document, "b"), Some(div));
    dom.remove(div);
    assert_eq!(dom.first_element_with_id(document, "b"), Some(span));
    assert_eq!(dom.first_element_with_id(div, "b"), None);
    dom.append_child(body, div).unwrap();
    assert_eq!(dom.first_element_with_id(document, "b"), Some(span));
    assert_eq!(dom.elements_with_id(document, "b"), vec![span, div]);
    // Detached subtrees are scopes of their own.
    let frag = dom.create_document_fragment(document);
    let x = dom.create_html_element(document, "b");
    dom.set_attribute(x, "id", "a");
    dom.append_child(frag, x).unwrap();
    assert_eq!(dom.first_element_with_id(frag, "a"), Some(x));
    assert_eq!(dom.elements_with_id(document, "a"), vec![i]);
    // Clones carry their ids.
    let copy = dom.clone_node(i, false);
    dom.append_child(frag, copy).unwrap();
    assert_eq!(dom.elements_with_id(frag, "a"), vec![x, copy]);
    // A namespaced `id` is not the id.
    let y = dom.create_html_element(document, "b");
    dom.set_attribute_ns(y, Some(Namespace::Xml), Some("xml"), "id", "z");
    dom.append_child(body, y).unwrap();
    assert_eq!(dom.first_element_with_id(document, "z"), None);
}
