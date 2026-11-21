//! Style scoping across shadow trees (CSS Scoping): tree-scoped rules,
//! `:host`, `:host()`, `:host-context()`, `::slotted()`, the shadow
//! cascade order and inheritance through the flat tree.

use rustomium_dom::{Dom, NodeId, ParseOptions, ShadowRootData, ShadowRootMode};
use rustomium_style::Stylist;
use rustomium_style::computed::{ColorScheme, Device, StyleLookup};

fn device() -> Device {
    Device {
        viewport_width: 800.0,
        viewport_height: 600.0,
        device_pixel_ratio: 1.0,
        color_scheme: ColorScheme::Light,
    }
}

fn by_id(dom: &Dom, doc: NodeId, id: &str) -> NodeId {
    dom.descendants(doc)
        .chain(
            dom.shadow_including_descendants(doc)
                .into_iter()
                .filter(|&n| dom.in_shadow_tree(n)),
        )
        .find(|&n| dom.get_attribute(n, "id") == Some(id))
        .unwrap_or_else(|| panic!("no #{id}"))
}

/// Builds a document from `light` and attaches a shadow root with
/// `shadow` markup to `#host`.
fn setup(light: &str, shadow: &str) -> (Dom, NodeId) {
    let (mut dom, doc) = Dom::parse_html(light, ParseOptions::default());
    let host = by_id(&dom, doc, "host");
    let root = dom.attach_shadow_root(host, ShadowRootData::new(host, ShadowRootMode::Open));
    let frag = rustomium_dom::parse_fragment(&mut dom, host, shadow);
    let kids: Vec<NodeId> = dom.children(frag).collect();
    for k in kids {
        dom.append_child(root, k).expect("append");
    }
    (dom, doc)
}

fn red(dom: &Dom, doc: NodeId, styles: &impl StyleLookup, id: &str) -> f32 {
    let n = by_id(dom, doc, id);
    styles
        .element_styles(n)
        .unwrap_or_else(|| panic!("#{id} not styled"))
        .primary
        .color
        .r
}

#[test]
fn scoping_host_slotted_and_inheritance() {
    let (dom, doc) = setup(
        r#"<style>
            p { color: rgb(255, 0, 0) }
            #host { color: rgb(10, 0, 0) }
            #lit { color: rgb(20, 0, 0) }
          </style>
          <div class=theme><div id=host><span id=lit slot=a>x</span><em id=plain>y</em></div></div>"#,
        r#"<style>
            :host { color: rgb(200, 0, 0); border-left: 3px solid }
            :host(.nope) { color: rgb(1, 0, 0) }
            :host-context(.theme) b { color: rgb(30, 0, 0) }
            p { color: rgb(40, 0, 0) }
            ::slotted(span) { color: rgb(50, 0, 0); font-weight: bold }
            ::slotted(em) { color: rgb(60, 0, 0) !important }
          </style>
          <p id=sp><slot name=a></slot></p><b id=sb>b</b><i id=si>i</i><slot id=def></slot>"#,
    );
    let mut stylist = Stylist::new();
    let styles = stylist.resolve(&dom, doc, &device());
    let v = |id: &str| (red(&dom, doc, &styles, id) * 255.0).round() as i32;
    // The document's `#host` rule beats the shadow tree's `:host` rule.
    assert_eq!(v("host"), 10);
    // Shadow-tree `p` rule applies; the document's `p` rule does not.
    assert_eq!(v("sp"), 40);
    assert_eq!(v("sb"), 30);
    // Inherited from the host through the flat tree.
    assert_eq!(v("si"), 10);
    // The light tree's rule beats `::slotted()` (normal declarations).
    assert_eq!(v("lit"), 20);
    // `!important` in the inner tree wins; otherwise the slotted element
    // inherits from its slot.
    assert_eq!(v("plain"), 60);
    let lit = by_id(&dom, doc, "lit");
    let fw = styles.element_styles(lit).map(|s| s.primary.font.weight);
    assert_eq!(fw, Some(700.0));
}

#[test]
fn unassigned_light_children_are_not_styled() {
    let (dom, doc) = setup(
        r#"<div id=host><span id=gone>x</span></div>"#,
        r#"<p id=only>shadow</p>"#,
    );
    let mut stylist = Stylist::new();
    let styles = stylist.resolve(&dom, doc, &device());
    assert!(styles.element_styles(by_id(&dom, doc, "gone")).is_none());
    assert!(styles.element_styles(by_id(&dom, doc, "only")).is_some());
}
