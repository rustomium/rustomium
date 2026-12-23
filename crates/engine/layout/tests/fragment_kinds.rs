//! What child lists remember about their subtrees
//! ([`rustomium_layout::FragmentList::kinds`]) and the passes that rely
//! on it.

use std::collections::HashMap;

use rustomium_dom::{Dom, NodeId};
use rustomium_layout::testing::SimpleStyler;
use rustomium_layout::{
    Fragment, FragmentKinds, FragmentTree, Point, Size, apply_fixed_offsets, apply_scroll_offsets,
    apply_sticky_offsets, container_sizes, layout, refresh_document_size, scroll_containers,
};
use rustomium_text::FontContext;

fn run(html: &str, css: &str) -> (Dom, FragmentTree) {
    let (dom, doc) = Dom::parse_html(html, Default::default());
    let styles = SimpleStyler::new(&dom, doc, css);
    let mut fonts = FontContext::bundled_only();
    let tree = layout(&dom, doc, &styles, &mut fonts, Size::new(800.0, 600.0));
    (dom, tree)
}

fn node(dom: &Dom, id: &str) -> NodeId {
    dom.all_nodes()
        .find(|&n| dom.get_attribute(n, "id") == Some(id))
        .unwrap_or_else(|| panic!("no element #{id}"))
}

/// The child list of the first box of `node`.
fn list_of(tree: &FragmentTree, node: NodeId) -> &rustomium_layout::FragmentList {
    fn find(f: &Fragment, node: NodeId) -> Option<&rustomium_layout::FragmentList> {
        if let Fragment::Box(b) = f
            && b.node == Some(node)
        {
            return Some(&b.children);
        }
        f.children().iter().find_map(|c| find(c, node))
    }
    tree.root
        .children
        .iter()
        .find_map(|c| find(c, node))
        .expect("a box")
}

const CSS: &str = "body { margin: 0 } div { display: block }
    #st { position: sticky; top: 0; height: 10px }
    #sc { overflow: auto; height: 50px } #long { height: 300px }
    #tr { transform: translate(5px, 5px); height: 10px }
    #cq { container-type: inline-size }
    #bg { background-image: url(a.png); height: 10px }
    #fix { position: fixed; top: 3px; height: 5px; width: 5px }
    #tall { height: 3000px }";

const HTML: &str = r#"<div id=plain><div id=p1><span>text</span></div></div>
    <div id=a><div id=st></div><div id=a2>x</div></div>
    <div id=b><div id=sc><div id=long></div></div></div>
    <div id=c><div id=c2><div id=tr></div></div></div>
    <div id=d><div id=cq><div id=bg></div></div></div>
    <div id=fix></div><div id=tall></div>"#;

#[test]
fn lists_know_the_kinds_below_them() {
    let (dom, tree) = run(HTML, CSS);
    let kinds = |id: &str| list_of(&tree, node(&dom, id)).kinds();
    let has = |id: &str, k: FragmentKinds| list_of(&tree, node(&dom, id)).has(k);
    assert_eq!(kinds("plain"), FragmentKinds::NONE);
    let sticky = FragmentKinds::STICKY.union(FragmentKinds::LAYERS);
    assert_eq!(kinds("a"), sticky);
    assert_eq!(kinds("b"), FragmentKinds::SCROLLS);
    assert_eq!(kinds("sc"), FragmentKinds::NONE);
    assert!(has("a", FragmentKinds::STICKY));
    assert!(!has("a", FragmentKinds::SCROLLS));
    assert!(!has("a2", FragmentKinds::ALL));
    // (The test styler knows no transforms or images: the renderer's
    // incremental tests cover those kinds.)
    assert_eq!(kinds("c"), FragmentKinds::NONE);
    assert_eq!(kinds("d"), FragmentKinds::CONTAINER);
    let all = FragmentKinds::STICKY
        .union(FragmentKinds::SCROLLS)
        .union(FragmentKinds::CONTAINER)
        .union(FragmentKinds::LAYERS);
    assert_eq!(tree.root.children.kinds(), all);
    assert_eq!(tree.stale_fragment_kinds(), None);
    // The passes find their boxes.
    assert_eq!(scroll_containers(&tree).len(), 1);
    assert_eq!(container_sizes(&tree).len(), 1);
}

#[test]
fn lists_forget_when_they_change() {
    let (dom, mut tree) = run(HTML, CSS);
    let all = FragmentKinds::STICKY
        .union(FragmentKinds::SCROLLS)
        .union(FragmentKinds::CONTAINER)
        .union(FragmentKinds::LAYERS);
    assert_eq!(tree.root.children.kinds(), all);
    let (st, sc, long, fix) = (
        node(&dom, "st"),
        node(&dom, "sc"),
        node(&dom, "long"),
        node(&dom, "fix"),
    );
    let top = |tree: &FragmentTree, n: NodeId| tree.bounding_box(n).expect("a box").y;
    // Scrolling a box moves its contents; the lists above know again
    // afterwards (and the same boxes are found by the next passes).
    let offsets = HashMap::from([(sc, (0.0, 120.0))]);
    assert!(apply_scroll_offsets(&mut tree, &offsets));
    assert_eq!(tree.stale_fragment_kinds(), None);
    assert_eq!(top(&tree, long), top(&tree, sc) - 120.0);
    assert_eq!(scroll_containers(&tree)[0].offset, (0.0, 120.0));
    assert!(!apply_scroll_offsets(&mut tree, &offsets));
    // Back: found through the offset it holds.
    assert!(apply_scroll_offsets(&mut tree, &HashMap::new()));
    assert_eq!(top(&tree, long), top(&tree, sc));
    assert_eq!(tree.stale_fragment_kinds(), None);
    // The document scrolls: the sticky and the fixed box move, and back.
    let unstuck = top(&tree, st);
    for y in [700.0, 40.0, 0.0] {
        apply_fixed_offsets(&mut tree, Point::new(0.0, y));
        let pass = apply_sticky_offsets(&mut tree, Point::new(0.0, y));
        assert!(pass.any);
        assert_eq!(tree.stale_fragment_kinds(), None);
        assert_eq!(top(&tree, fix), y + 3.0);
        // (It sticks within its parent, a line higher than the box.)
        assert_eq!(top(&tree, st) > unstuck, y > 0.0);
    }
    assert_eq!(tree.root.children.kinds(), all);
    // A copy shares the lists and what they know; changing one leaves
    // the other alone.
    let copy = tree.clone();
    assert!(apply_scroll_offsets(&mut tree, &offsets));
    assert_eq!(copy.stale_fragment_kinds(), None);
    assert_eq!(tree.stale_fragment_kinds(), None);
    assert_eq!(scroll_containers(&copy)[0].offset, (0.0, 0.0));
    assert_eq!(scroll_containers(&tree)[0].offset, (0.0, 120.0));
}

/// Lists remember the scrollable extent of their subtrees
/// ([`rustomium_layout::FragmentList`]): the document's size computed
/// again after changes is the one computed from scratch, and what the
/// lists remember matches their fragments.
#[test]
fn lists_remember_their_extent() {
    let (dom, mut tree) = run(HTML, CSS);
    let size = tree.document_size;
    // The scroller's content (300px in 50px) does not count, the tall box
    // does.
    assert!(size.height >= 3000.0 && size.height < 3400.0, "{size:?}");
    assert_eq!(tree.stale_fragment_kinds(), None);
    refresh_document_size(&mut tree);
    assert_eq!(tree.document_size, size);
    // Scrolling the inner box and the document changes lists below; the
    // extents those lists remembered are forgotten, the others kept.
    let sc = node(&dom, "sc");
    assert!(apply_scroll_offsets(
        &mut tree,
        &HashMap::from([(sc, (0.0, 120.0))])
    ));
    apply_sticky_offsets(&mut tree, Point::new(0.0, 700.0));
    refresh_document_size(&mut tree);
    assert_eq!(tree.stale_fragment_kinds(), None);
    assert_eq!(tree.document_size, size);
    // A box grows: its list and those above forget, and the size follows.
    let copy = tree.clone();
    fn grow(f: &mut Fragment, node: NodeId) -> bool {
        if let Fragment::Box(b) = f
            && b.node == Some(node)
        {
            b.rect.height += 500.0;
            return true;
        }
        match f {
            Fragment::Box(b) => b.children.iter_mut().any(|c| grow(c, node)),
            _ => false,
        }
    }
    let tall = node(&dom, "tall");
    assert!(tree.root.children.iter_mut().any(|c| grow(c, tall)));
    refresh_document_size(&mut tree);
    assert_eq!(tree.stale_fragment_kinds(), None);
    assert_eq!(tree.document_size.height, size.height + 500.0);
    // The copy shares the lists that did not change and keeps its size.
    let mut copy = copy;
    refresh_document_size(&mut copy);
    assert_eq!(copy.stale_fragment_kinds(), None);
    assert_eq!(copy.document_size, size);
}

#[test]
fn documents_without_such_boxes_are_not_walked() {
    let (_dom, mut tree) = run(
        "<div><p>one</p><p>two <b>bold</b></p></div>",
        "body { margin: 0 }",
    );
    assert_eq!(tree.root.children.kinds(), FragmentKinds::NONE);
    assert!(!apply_sticky_offsets(&mut tree, Point::new(0.0, 10.0)).any);
    assert!(!apply_scroll_offsets(&mut tree, &HashMap::new()));
    assert!(scroll_containers(&tree).is_empty());
    assert!(container_sizes(&tree).is_empty());
    assert_eq!(tree.stale_fragment_kinds(), None);
}

#[test]
fn wheel_scroll_containers_are_the_wheel_scrollable_ones() {
    // A hidden stage around everything (not wheel-scrollable, not
    // measured), inside it a vertical scroller, a horizontal one and a
    // vertical one too short to scroll.
    let (dom, tree) = run(
        "<div id=stage><div id=v><div class=big></div></div>\
         <div id=h><div class=wide></div></div>\
         <div id=short><div class=small></div></div></div>",
        "body { margin: 0 } div { display: block }
         #stage { overflow: hidden; height: 400px }
         #v { overflow: auto; height: 50px } .big { height: 300px }
         #h { overflow-x: scroll; overflow-y: hidden; height: 50px; width: 100px }
         .wide { width: 500px; height: 10px }
         #short { overflow-y: auto; height: 50px } .small { height: 60px }",
    );
    let all = scroll_containers(&tree);
    assert_eq!(all.len(), 4);
    let expected: Vec<_> = all
        .into_iter()
        .filter(rustomium_layout::ScrollContainer::wheel_scrolls_y)
        .collect();
    assert_eq!(expected.len(), 1);
    assert_eq!(expected[0].node, node(&dom, "v"));
    assert_eq!(rustomium_layout::wheel_scroll_containers(&tree), expected);
}

#[test]
fn lists_know_the_boxes_that_paint_apart() {
    // (The painter checks in debug builds that it misses none.)
    let css = "body { margin: 0 } div { display: block } #st { position: sticky }";
    let (dom, tree) = run(
        "<div id=flow><div id=f1><div id=f2></div></div></div>\
         <div id=o><div style='opacity: .5'></div></div>\
         <div id=p><div style='position: relative'></div></div>\
         <div id=z style='display: flex'><div style='z-index: 1'></div></div>\
         <div id=s><div id=st></div></div>",
        css,
    );
    let has = |id: &str| list_of(&tree, node(&dom, id)).has(FragmentKinds::LAYERS);
    assert!(!has("flow"));
    for id in ["o", "p", "z", "s"] {
        assert!(has(id), "{id}");
    }
    assert_eq!(tree.stale_fragment_kinds(), None);
}

#[test]
fn lists_know_replaced_boxes_and_keep_a_mark_until_they_change() {
    let html = "<div id=a><div id=a1><img id=i width=20 height=20></div></div>\
                <div id=b><div id=sc><div id=long></div></div></div>";
    let (dom, mut tree) = run(html, CSS);
    let at = |id: &str| node(&dom, id);
    assert!(list_of(&tree, at("a")).has(FragmentKinds::REPLACED));
    assert!(!list_of(&tree, at("b")).has(FragmentKinds::REPLACED));
    for id in ["a", "a1", "b", "sc"] {
        assert!(!list_of(&tree, at(id)).mark(7), "{id}: not marked yet");
        assert!(list_of(&tree, at(id)).mark(7), "{id}: marked");
    }
    // Another pass's mark is another one.
    assert!(!list_of(&tree, at("a1")).mark(8));
    assert!(!list_of(&tree, at("a1")).mark(7));
    // A change of a fragment below forgets the marks above it only.
    let offsets = HashMap::from([(at("sc"), (0.0, 120.0))]);
    assert!(apply_scroll_offsets(&mut tree, &offsets));
    assert!(!list_of(&tree, at("sc")).mark(7));
    assert!(!list_of(&tree, at("b")).mark(7));
    assert!(list_of(&tree, at("a")).mark(7));
    assert!(list_of(&tree, at("a1")).mark(7));
}
