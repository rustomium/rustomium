//! Renders an HTML file's inline `<svg>` roots and prints their display lists.
fn main() {
    let path = std::env::args().nth(1).expect("html file");
    let html = std::fs::read_to_string(path).expect("read");
    let (dom, doc) = rustomium_dom::Dom::parse_html(&html, rustomium_dom::ParseOptions::default());
    let device = rustomium_style::computed::Device {
        viewport_width: 800.0,
        viewport_height: 600.0,
        device_pixel_ratio: 1.0,
        color_scheme: rustomium_style::computed::ColorScheme::Light,
    };
    let styles = rustomium_style::Stylist::new().resolve(&dom, doc, &device);
    let ids = rustomium_svg::IdMap::build(&dom, doc);
    for n in dom.descendants(doc) {
        if dom.element(n).is_some_and(|e| &*e.local_name == "svg") {
            let list = rustomium_svg::render_inline(
                &dom,
                n,
                &styles,
                &ids,
                400.0,
                300.0,
                &Default::default(),
            );
            for item in list.items() {
                println!("{item:?}");
            }
        }
    }
}
