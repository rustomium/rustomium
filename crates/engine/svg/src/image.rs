//! SVG documents used as images, and the `<image>` element.

use rustomium_dom::{Dom, ElementData, Namespace, NodeId, parse_xml_document};
use rustomium_gfx::{Affine, Color, CpuRenderer, DisplayList, Rect, RgbaImage, Shape};
use rustomium_style::computed::{ColorScheme, Device, StyleLookup};
use rustomium_style::{ComputedStyles, Stylist};

use crate::parse;
use crate::render::{Renderer, State, Style, size_or};
use crate::{IdMap, NaturalSize, RenderOptions};

/// Largest input accepted (bytes).
const MAX_BYTES: usize = 32 * 1024 * 1024;
/// Largest rasterized width or height (device pixels).
const MAX_RASTER: u32 = 4096;

/// Whether `bytes` look like an SVG document.
pub fn sniff(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(4096)];
    let text = String::from_utf8_lossy(head);
    let t = text.trim_start_matches('\u{feff}').trim_start();
    (t.starts_with("<?xml")
        || t.starts_with("<svg")
        || t.starts_with("<!--")
        || t.starts_with("<!DOCTYPE"))
        && text.contains("<svg")
}

/// A parsed and styled SVG document (an SVG image).
#[derive(Debug)]
pub struct SvgImage {
    dom: Dom,
    root: NodeId,
    styles: ComputedStyles,
    ids: IdMap,
    natural: NaturalSize,
}

impl SvgImage {
    /// Parses SVG bytes. `None` if they are not a well-formed SVG
    /// document with an `<svg>` root.
    pub fn parse(bytes: &[u8]) -> Option<SvgImage> {
        if bytes.len() > MAX_BYTES {
            return None;
        }
        let text = String::from_utf8_lossy(bytes);
        let text = text.trim_start_matches('\u{feff}');
        let mut dom = Dom::new();
        let (doc, error) = parse_xml_document(&mut dom, text, "image/svg+xml");
        if error.is_some() {
            return None;
        }
        let root = dom.document_element(doc)?;
        let e = dom.element(root)?;
        if e.namespace != Some(Namespace::Svg) || &*e.local_name != "svg" {
            return None;
        }
        let natural = crate::natural_dimensions(e);
        let (w, h) = default_size(natural);
        let device = Device {
            viewport_width: w,
            viewport_height: h,
            device_pixel_ratio: 1.0,
            color_scheme: ColorScheme::Light,
        };
        let styles = Stylist::new().resolve(&dom, doc, &device);
        let ids = IdMap::build(&dom, doc);
        Some(SvgImage {
            dom,
            root,
            styles,
            ids,
            natural,
        })
    }

    /// The natural dimensions (see [`crate::natural_dimensions`]).
    pub fn natural_size(&self) -> NaturalSize {
        self.natural
    }

    /// The size the image is drawn at without other constraints: its
    /// natural size, completed from the ratio, else the `viewBox` size,
    /// else 300×150 (CSS default object size).
    pub fn default_size(&self) -> (f32, f32) {
        default_size(self.natural)
    }

    /// A pixel size for a raster of this image that keeps its natural
    /// size, or for an image with only a ratio, its `viewBox` size (so
    /// the raster has the exact ratio), at most 4096 per side.
    pub fn raster_size(&self) -> (f32, f32) {
        if self.natural.width.is_none()
            && self.natural.height.is_none()
            && let Some(vb) = self
                .dom
                .element(self.root)
                .and_then(|e| e.attribute_ns(None, "viewBox"))
                .and_then(parse::view_box)
        {
            let (w, h) = (vb.width(), vb.height());
            let k = (MAX_RASTER as f32 / w.max(h)).min(1.0);
            if w * k >= 1.0 && h * k >= 1.0 {
                return (w * k, h * k);
            }
        }
        self.default_size()
    }

    /// Renders the image into a `width` × `height` box (the concrete
    /// object size) with its origin at (0, 0).
    pub fn render(&self, width: f32, height: f32, options: &RenderOptions<'_>) -> DisplayList {
        let mut r = Renderer::new(&self.dom, &self.styles, &self.ids, options);
        let list = r.render_root(self.root, width, height);
        // The root's `filter` (no CSS box draws it here).
        let filtered = !list.is_empty()
            && self
                .styles
                .element_styles(self.root)
                .is_some_and(|s| s.primary.svg.filter.is_some());
        if filtered {
            let mut r = Renderer::new(&self.dom, &self.styles, &self.ids, options);
            if let Some(out) = r.filter_html(
                self.root,
                &list,
                rustomium_gfx::Rect::new(0.0, 0.0, width, height),
                rustomium_gfx::Affine::IDENTITY,
            ) {
                return out;
            }
        }
        list
    }

    /// Rasterizes the image rendered at `width` × `height` CSS px, with
    /// `scale` device pixels per CSS px (the output is `width * scale` ×
    /// `height * scale` pixels, capped at 4096 per side).
    pub fn rasterize(
        &self,
        width: f32,
        height: f32,
        scale: f32,
        options: &RenderOptions<'_>,
    ) -> Option<RgbaImage> {
        if !(width > 0.0 && height > 0.0 && scale > 0.0) {
            return None;
        }
        let mut s = scale;
        let longest = width.max(height) * s;
        if longest > MAX_RASTER as f32 {
            s *= MAX_RASTER as f32 / longest;
        }
        let pw = ((width * s).round() as u32).clamp(1, MAX_RASTER);
        let ph = ((height * s).round() as u32).clamp(1, MAX_RASTER);
        // Map the box exactly onto the pixel grid (no partly covered
        // edge rows that would bleed when the raster is scaled back).
        let mut list = DisplayList::new();
        list.push_transform(Affine::scale_non_uniform(
            pw as f32 / width,
            ph as f32 / height,
        ));
        list.push_list(std::sync::Arc::new(self.render(width, height, options)));
        list.pop();
        Some(CpuRenderer::new().render(&list, pw, ph, 1.0, Color::TRANSPARENT))
    }

    /// The computed styles of the document (for tests and tools).
    pub fn styles(&self) -> &dyn StyleLookup {
        &self.styles
    }

    /// The document (for laying out `<foreignObject>` content, see
    /// [`crate::ForeignObjects`]).
    pub fn dom(&self) -> &Dom {
        &self.dom
    }
}

fn default_size(n: NaturalSize) -> (f32, f32) {
    match (n.width, n.height, n.ratio) {
        (Some(w), Some(h), _) => (w, h),
        (Some(w), None, Some(r)) if r > 0.0 => (w, w / r),
        (None, Some(h), Some(r)) => (h * r, h),
        (Some(w), None, _) => (w, 150.0),
        (None, Some(h), _) => (300.0, h),
        (None, None, Some(r)) if r >= 1.0 => (300.0, 300.0 / r),
        (None, None, Some(r)) if r > 0.0 => (150.0 * r, 150.0),
        _ => (300.0, 150.0),
    }
}

/// The `<image>` element's viewport rectangle (`auto` sizes use the image's
/// natural size).
pub(crate) fn image_rect(
    r: &mut Renderer<'_>,
    e: &ElementData,
    style: &Style,
    st: &State,
) -> Option<Rect> {
    let x = st.x(style.svg.x);
    let y = st.y(style.svg.y);
    let natural = || {
        let img = crate::render::href(e).and_then(|h| r.opts.images.and_then(|l| l.image(h)));
        img.map(|i| (i.width() as f32, i.height() as f32))
    };
    let auto = matches!(style.cv.width, rustomium_style::computed::Size::Auto)
        || matches!(style.cv.height, rustomium_style::computed::Size::Auto);
    let nat = if auto { natural() } else { None };
    let (nw, nh) = nat.unwrap_or((0.0, 0.0));
    let w = size_or(style.cv.width, st.vw, nw);
    let h = size_or(style.cv.height, st.vh, nh);
    (w > 0.0 && h > 0.0).then(|| Rect::new(x, y, x + w, y + h))
}

/// Renders an `<image>` element.
pub(crate) fn render_image(r: &mut Renderer<'_>, e: &ElementData, style: &Style, st: &State) {
    if !style.visible {
        return;
    }
    let Some(loader) = r.opts.images else { return };
    let Some(img) = crate::render::href(e).and_then(|h| loader.image(h)) else {
        return;
    };
    let Some(port) = image_rect(r, e, style, st) else {
        return;
    };
    let (iw, ih) = (img.width() as f32, img.height() as f32);
    if !(iw > 0.0 && ih > 0.0) {
        return;
    }
    let ar = parse::aspect_ratio(e.attribute_ns(None, "preserveAspectRatio").unwrap_or(""));
    let t = parse::view_box_transform(Rect::new(0.0, 0.0, iw, ih), ar, port);
    let img = if st.lum {
        img.luminance_to_alpha()
    } else {
        img
    };
    r.list.push_clip(Shape::Rect(port));
    r.list.push_transform(t);
    r.list.image(img, Rect::new(0.0, 0.0, iw, ih));
    r.list.pop();
    r.list.pop();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffing() {
        assert!(sniff(br#"<svg xmlns="http://www.w3.org/2000/svg"/>"#));
        assert!(sniff(b"\xEF\xBB\xBF<?xml version='1.0'?><svg/>"));
        assert!(!sniff(b"\x89PNG"));
        assert!(!sniff(b"<html></html>"));
    }

    #[test]
    fn default_sizes() {
        let n = |w, h, r| NaturalSize {
            width: w,
            height: h,
            ratio: r,
        };
        assert_eq!(default_size(n(Some(10.0), Some(20.0), None)), (10.0, 20.0));
        assert_eq!(default_size(n(Some(10.0), None, Some(2.0))), (10.0, 5.0));
        assert_eq!(default_size(n(None, None, Some(2.0))), (300.0, 150.0));
        assert_eq!(default_size(n(None, None, Some(0.5))), (75.0, 150.0));
        assert_eq!(default_size(n(None, None, None)), (300.0, 150.0));
    }
}
