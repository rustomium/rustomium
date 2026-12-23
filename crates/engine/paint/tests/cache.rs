//! Display items of stacking contexts kept between paints
//! (`rustomium_paint::PaintCache`): a cached paint is the paint without
//! the cache, and kept contexts are reused only while what they painted
//! still holds.

use std::cell::RefCell;

use rustomium_dom::{Dom, NodeId};
use rustomium_gfx::{DisplayList, Image, RgbaImage};
use rustomium_layout::{FragmentTree, Size, layout};
use rustomium_paint::{ImageProvider, PaintCache, PaintOptions, paint_cached, paint_with_options};
use rustomium_style::Stylist;
use rustomium_style::computed::{ColorScheme, Device};
use rustomium_text::FontContext;

fn device() -> Device {
    Device {
        viewport_width: 400.0,
        viewport_height: 300.0,
        device_pixel_ratio: 1.0,
        color_scheme: ColorScheme::Light,
    }
}

fn tree_of(dom: &Dom, doc: NodeId) -> FragmentTree {
    let styles = Stylist::new().resolve(dom, doc, &device());
    let mut fonts = FontContext::bundled_only();
    layout(dom, doc, &styles, &mut fonts, Size::new(400.0, 300.0))
}

/// Images by node: an `<img>`'s pixels can change between paints.
#[derive(Default)]
struct Images(RefCell<Option<Image>>);

impl ImageProvider for Images {
    fn image(&self, _node: NodeId) -> Option<Image> {
        self.0.borrow().clone()
    }
}

fn image(v: u8) -> Image {
    let mut img = RgbaImage::new(4, 4);
    img.data.fill(v);
    Image::from_rgba(img)
}

/// Paints with the cache and checks the list against a paint without it.
fn check(tree: &FragmentTree, images: &Images, cache: &mut PaintCache) -> DisplayList {
    let options = PaintOptions {
        images: Some(images),
        ..PaintOptions::default()
    };
    let cached = paint_cached(tree, options, cache);
    let fresh = paint_with_options(tree, options);
    if let Some(d) = rustomium_paint::first_difference(&cached, &fresh) {
        panic!("cached paint differs: {d}");
    }
    assert_eq!(cached.depth(), 0);
    cached
}

/// Stacking contexts with enough items to be kept (see
/// `rustomium_paint::PaintCache`): each `.c` paints a background and text.
const PAGE: &str = "<style>
    .t { transform: rotate(10deg); width: 60px; background: red }
    .z { position: relative; z-index: 1; opacity: 0.5 }
    .r { position: relative }
    .abs { position: absolute; top: 5px; left: 3px; background: blue }
    .c { background: #eee; margin: 0 }
    img { width: 8px; height: 8px }
  </style>
  <div class=t id=a>a <span>b</span><p class=c>1<p class=c>2<p class=c>3<p class=c>4
    <p class=c>5<p class=c>6<p class=c>7<p class=c>8<p class=c>9</div>
  <div class=z id=z><p>x</p><p class=c>1<p class=c>2<p class=c>3<p class=c>4
    <div class=t id=b>y<img id=i><p class=c>1<p class=c>2<p class=c>3<p class=c>4
      <p class=c>5<p class=c>6<p class=c>7<p class=c>8<p class=c>9</div></div>
  <div class=r><div class=abs>q</div></div>";

#[test]
fn kept_contexts_are_reused_while_they_paint_the_same() {
    let (mut dom, doc) = Dom::parse_html(PAGE, Default::default());
    let images = Images::default();
    let mut cache = PaintCache::new();
    let tree = tree_of(&dom, doc);
    check(&tree, &images, &mut cache);
    let first = cache.stats();
    assert_eq!(first.hits, 0);
    assert!(first.misses >= 3, "{first:?}");
    // The same tree: every kept context reused.
    check(&tree, &images, &mut cache);
    let second = cache.stats();
    assert!(second.hits >= 2, "{second:?}");
    assert_eq!(second.misses, first.misses, "{second:?}");
    // The image of `#i` changes: its contexts paint again.
    *images.0.borrow_mut() = Some(image(7));
    check(&tree, &images, &mut cache);
    let third = cache.stats();
    assert!(third.misses > second.misses, "{third:?}");
    check(&tree, &images, &mut cache);
    // A new layout of the same document (new fragment lists).
    let tree = tree_of(&dom, doc);
    check(&tree, &images, &mut cache);
    // Another transform only: the content of `#a` is reused.
    let a = dom
        .descendants(doc)
        .find(|&n| {
            dom.element(n)
                .is_some_and(|e| e.attribute("id") == Some("a"))
        })
        .expect("#a");
    dom.set_attribute(a, "style", "transform: rotate(20deg)");
    let tree = tree_of(&dom, doc);
    check(&tree, &images, &mut cache);
    // And a change of its content.
    dom.set_attribute(a, "style", "transform: rotate(20deg); background: green");
    let tree = tree_of(&dom, doc);
    check(&tree, &images, &mut cache);
    *images.0.borrow_mut() = None;
    check(&tree, &images, &mut cache);
}

#[test]
fn contexts_that_keep_changing_rest() {
    let (mut dom, doc) = Dom::parse_html(PAGE, Default::default());
    let images = Images::default();
    let mut cache = PaintCache::new();
    let b = dom
        .descendants(doc)
        .find(|&n| {
            dom.element(n)
                .is_some_and(|e| e.attribute("id") == Some("b"))
        })
        .expect("#b");
    for i in 0..40 {
        dom.set_attribute(b, "style", &format!("background: rgb({i}, 0, 0)"));
        let tree = tree_of(&dom, doc);
        check(&tree, &images, &mut cache);
    }
    assert!(cache.stats().not_kept > 0, "{:?}", cache.stats());
}

/// A sticky box that stays where it is (at the end of its container)
/// while its scroller scrolls: what the compositor moves it by is new.
#[test]
fn sticky_boxes_at_their_limit_paint_again_when_scrolled() {
    let (dom, doc) = Dom::parse_html(
        "<style>
            #s { position: relative; z-index: 0; overflow: scroll; height: 100px }
            .in { height: 60px }
            .top { position: sticky; top: 0; height: 20px }
            .top b { display: inline-block; width: 5px; height: 5px; background: red }
            .far { height: 2000px }
         </style>
         <div id=s><div class=in><div class=top><b></b><b></b><b></b><b></b><b></b><b></b><b></b>
         <b></b><b></b><b></b></div></div><div class=far></div></div>",
        Default::default(),
    );
    let s = dom
        .descendants(doc)
        .find(|&n| {
            dom.element(n)
                .is_some_and(|e| e.attribute("id") == Some("s"))
        })
        .expect("#s");
    let images = Images::default();
    let mut cache = PaintCache::new();
    let mut tree = tree_of(&dom, doc);
    for y in [0.0, 100.0, 140.0, 150.0, 20.0] {
        rustomium_layout::apply_scroll_offsets(&mut tree, &[(s, (0.0, y))].into());
        rustomium_layout::apply_sticky_offsets(&mut tree, rustomium_layout::Point::ZERO);
        check(&tree, &images, &mut cache);
        check(&tree, &images, &mut cache);
    }
    // Moving at every paint (what is in it is not kept meanwhile), then
    // at rest.
    for y in [1.0, 5.0, 9.0, 13.0, 17.0, 21.0, 21.0, 21.0] {
        rustomium_layout::apply_scroll_offsets(&mut tree, &[(s, (0.0, y))].into());
        rustomium_layout::apply_sticky_offsets(&mut tree, rustomium_layout::Point::ZERO);
        check(&tree, &images, &mut cache);
    }
}

/// A paint of a page that changed all over keeps a sample only; the next
/// one keeps the rest, if the page stays.
#[test]
fn a_page_that_changes_all_over_is_not_kept() {
    let page: String = (0..3500).map(|i| format!("<p>{}", i % 10)).collect();
    let (mut dom, doc) = Dom::parse_html(&format!("<body>{page}"), Default::default());
    let images = Images::default();
    let mut cache = PaintCache::new();
    let body = dom
        .descendants(doc)
        .find(|&n| dom.is_html_element(n, "body"))
        .expect("body");
    let tree = tree_of(&dom, doc);
    check(&tree, &images, &mut cache);
    let all = cache.kept_flow();
    assert!(all > 100, "{all}");
    let mut before = all;
    // (Longer than the time between two sweeps.)
    for i in 0..40 {
        dom.set_attribute(body, "style", &format!("color: rgb(0, 0, {i})"));
        let tree = tree_of(&dom, doc);
        check(&tree, &images, &mut cache);
        let now = cache.kept_flow();
        assert!(now <= before + 40, "paint {i} kept {}", now - before);
        before = now;
    }
    assert!(before < all, "what is not used goes: {before} of {all}");
    let tree = tree_of(&dom, doc);
    check(&tree, &images, &mut cache);
    check(&tree, &images, &mut cache);
    assert!(cache.kept_flow() >= all, "{} of {all}", cache.kept_flow());
}
