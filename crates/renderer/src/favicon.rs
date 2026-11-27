//! Page icons for the browser's tab strip.
//!
//! The document picks its icon ([`best_icon_link`]: the `<link rel=icon>`
//! whose `sizes` suit a tab best, else `/favicon.ico` once the document is
//! parsed); the renderer fetches it like an image of the page, decodes it
//! here (in the sandboxed renderer, never in the browser) and sends the
//! browser at most [`FAVICON_SIZE`]² RGBA pixels
//! ([`crate::protocol::FromRenderer::Favicon`]).

use rustomium_gfx::RgbaImage;

use crate::image_decode;

/// The largest side of the icon sent to the browser (16 CSS px at 2×).
pub(crate) const FAVICON_SIZE: u32 = 32;

/// An icon link of the document: its `href`, `sizes` and `type`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IconLink {
    pub(crate) href: String,
    pub(crate) sizes: Option<String>,
    pub(crate) mime: Option<String>,
}

/// How well an icon suits a tab (higher is better); `None` for a type we
/// cannot decode.
fn score(link: &IconLink) -> Option<u32> {
    if let Some(mime) = link.mime.as_deref().map(str::trim)
        && !mime.is_empty()
        && !image_decode::is_supported_mime_type(mime)
    {
        return None;
    }
    let Some(sizes) = link.sizes.as_deref() else {
        return Some(500);
    };
    let mut best = None;
    for token in sizes.split_ascii_whitespace() {
        let s = if token.eq_ignore_ascii_case("any") {
            // Scalable (SVG): fits any size.
            1000
        } else {
            let Some((w, h)) = token
                .to_ascii_lowercase()
                .split_once('x')
                .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
            else {
                continue;
            };
            let side = w.max(h);
            if side >= FAVICON_SIZE {
                // Closest above the size we draw.
                900 - (side - FAVICON_SIZE).min(800)
            } else {
                side
            }
        };
        best = best.max(Some(s));
    }
    Some(best.unwrap_or(500))
}

/// The icon link to use: the best [`score`], the last of equals (as
/// Chrome takes the last icon link).
pub(crate) fn best_icon_link(links: &[IconLink]) -> Option<&IconLink> {
    let mut best: Option<(u32, &IconLink)> = None;
    for l in links {
        if let Some(s) = score(l)
            && best.is_none_or(|(b, _)| s >= b)
        {
            best = Some((s, l));
        }
    }
    best.map(|(_, l)| l)
}

/// Decodes an icon to at most [`FAVICON_SIZE`] pixels per side: SVG
/// rasterized at that size, the icon file image closest to it, other
/// formats scaled down.
pub(crate) fn decode(bytes: &[u8]) -> Option<RgbaImage> {
    let image = if image_decode::sniff(bytes).is_none() && crate::svg::sniff(bytes) {
        crate::svg::rasterize_fit(bytes, FAVICON_SIZE)?
    } else if image_decode::is_icon(bytes) {
        image_decode::decode_icon(bytes, FAVICON_SIZE).ok()?
    } else {
        image_decode::decode(bytes).ok()?
    };
    Some(fit(&image, FAVICON_SIZE))
}

/// `image` scaled down (area average) to at most `size` pixels per side.
fn fit(image: &RgbaImage, size: u32) -> RgbaImage {
    let (w, h) = (image.width, image.height);
    if w <= size && h <= size {
        return image.clone();
    }
    let scale = size as f64 / w.max(h) as f64;
    let nw = ((w as f64 * scale).round() as u32).clamp(1, size);
    let nh = ((h as f64 * scale).round() as u32).clamp(1, size);
    let mut data = Vec::with_capacity((nw * nh * 4) as usize);
    for y in 0..nh {
        let y0 = (y * h / nh) as usize;
        let y1 = (((y + 1) * h).div_ceil(nh) as usize).max(y0 + 1);
        for x in 0..nw {
            let x0 = (x * w / nw) as usize;
            let x1 = (((x + 1) * w).div_ceil(nw) as usize).max(x0 + 1);
            // Premultiplied sums, so transparent pixels add no colour.
            let mut sum = [0u64; 4];
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let i = (sy * w as usize + sx) * 4;
                    let p = &image.data[i..i + 4];
                    let a = u64::from(p[3]);
                    sum[0] += u64::from(p[0]) * a;
                    sum[1] += u64::from(p[1]) * a;
                    sum[2] += u64::from(p[2]) * a;
                    sum[3] += a;
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u64;
            match std::num::NonZeroU64::new(sum[3]) {
                None => data.extend([0, 0, 0, 0]),
                Some(a) => data.extend([
                    (sum[0] / a) as u8,
                    (sum[1] / a) as u8,
                    (sum[2] / a) as u8,
                    ((a.get() + n / 2) / n) as u8,
                ]),
            }
        }
    }
    RgbaImage {
        width: nw,
        height: nh,
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(href: &str, sizes: Option<&str>, mime: Option<&str>) -> IconLink {
        IconLink {
            href: href.into(),
            sizes: sizes.map(Into::into),
            mime: mime.map(Into::into),
        }
    }

    #[test]
    fn picks_the_icon_that_suits_a_tab() {
        let links = [
            link("a.png", Some("16x16"), None),
            link("b.png", Some("32x32"), None),
            link("c.png", Some("192x192"), None),
        ];
        assert_eq!(best_icon_link(&links).unwrap().href, "b.png");
        // Scalable wins; unknown sizes beat small ones; last of equals.
        let links = [
            link("a.svg", Some("any"), Some("image/svg+xml")),
            link("b.png", Some("48x48"), None),
        ];
        assert_eq!(best_icon_link(&links).unwrap().href, "a.svg");
        let links = [link("a.ico", None, None), link("b.ico", None, None)];
        assert_eq!(best_icon_link(&links).unwrap().href, "b.ico");
        let links = [
            link("x.tiff", None, Some("image/tiff")),
            link("a.png", Some("16x16"), None),
        ];
        assert_eq!(best_icon_link(&links).unwrap().href, "a.png");
        assert!(best_icon_link(&[link("x", None, Some("text/html"))]).is_none());
    }

    #[test]
    fn large_icons_are_scaled_down() {
        // 64×32: left half opaque red, right half transparent.
        let mut data = Vec::new();
        for _ in 0..32 {
            for x in 0..64 {
                data.extend(if x < 32 {
                    [255, 0, 0, 255]
                } else {
                    [0, 0, 0, 0]
                });
            }
        }
        let out = fit(
            &RgbaImage {
                width: 64,
                height: 32,
                data,
            },
            32,
        );
        assert_eq!((out.width, out.height), (32, 16));
        assert_eq!(&out.data[..4], &[255, 0, 0, 255]);
        assert_eq!(&out.data[31 * 4..32 * 4], &[0, 0, 0, 0]);
        // Small icons are kept as they are.
        let small = RgbaImage {
            width: 16,
            height: 16,
            data: vec![7; 16 * 16 * 4],
        };
        assert_eq!(fit(&small, 32), small);
    }

    #[test]
    fn decodes_svg_and_png_icons() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect width="10" height="10" fill="#00f"/></svg>"##;
        let img = decode(svg).unwrap();
        assert_eq!((img.width, img.height), (32, 32));
        assert_eq!(&img.data[..4], &[0, 0, 255, 255]);
        let mut png = Vec::new();
        {
            let mut e = png::Encoder::new(&mut png, 100, 50);
            e.set_color(png::ColorType::Rgba);
            e.write_header()
                .unwrap()
                .write_image_data(&[200; 100 * 50 * 4])
                .unwrap();
        }
        let img = decode(&png).unwrap();
        assert_eq!((img.width, img.height), (32, 16));
        assert!(decode(b"not an image").is_none());
    }
}
