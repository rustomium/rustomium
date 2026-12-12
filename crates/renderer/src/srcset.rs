//! `srcset` / `sizes` parsing and image candidate selection.
//!
//! <https://html.spec.whatwg.org/multipage/images.html#parsing-a-srcset-attribute>
//! <https://html.spec.whatwg.org/multipage/images.html#parsing-a-sizes-attribute>
//!
//! Selection picks the candidate with the smallest density that is at least
//! the device pixel ratio, or the densest one if none is.

use rustomium_style::media::{MediaContext, MediaQueryList};

/// One image candidate.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    /// The URL as written.
    pub url: String,
    /// The descriptor.
    pub descriptor: Descriptor,
}

/// A candidate's descriptor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Descriptor {
    /// No descriptor (density 1).
    None,
    /// `Nx`.
    Density(f32),
    /// `Nw`.
    Width(u32),
}

fn is_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\x0C' | '\r')
}

/// Parses a `srcset` attribute.
pub fn parse_srcset(input: &str) -> Vec<Candidate> {
    let mut out = Vec::new();
    let mut rest = input;
    loop {
        rest = rest.trim_start_matches(|c| is_ws(c) || c == ',');
        if rest.is_empty() || out.len() >= 64 {
            return out;
        }
        let end = rest.find(is_ws).unwrap_or(rest.len());
        let mut url = &rest[..end];
        rest = &rest[end..];
        let mut descriptors = Vec::new();
        if url.ends_with(',') {
            url = url.trim_end_matches(',');
        } else {
            // Collect descriptors up to the next top-level comma.
            let mut depth = 0usize;
            let mut current = String::new();
            let mut consumed = rest.len();
            for (i, c) in rest.char_indices() {
                match c {
                    '(' => {
                        depth += 1;
                        current.push(c);
                    }
                    ')' => {
                        depth = depth.saturating_sub(1);
                        current.push(c);
                    }
                    ',' if depth == 0 => {
                        consumed = i + 1;
                        break;
                    }
                    c if is_ws(c) && depth == 0 => {
                        if !current.is_empty() {
                            descriptors.push(std::mem::take(&mut current));
                        }
                    }
                    c => current.push(c),
                }
            }
            if !current.is_empty() {
                descriptors.push(current);
            }
            rest = &rest[consumed.min(rest.len())..];
        }
        if url.is_empty() {
            continue;
        }
        let mut descriptor = Descriptor::None;
        let mut error = false;
        for d in &descriptors {
            let (num, unit) = d.split_at(d.len().saturating_sub(1));
            match (unit, descriptor) {
                ("w", Descriptor::None) => match num.parse::<u32>() {
                    Ok(w) if w > 0 => descriptor = Descriptor::Width(w),
                    _ => error = true,
                },
                ("x", Descriptor::None) => match num.parse::<f32>() {
                    Ok(x) if x.is_finite() && x >= 0.0 => descriptor = Descriptor::Density(x),
                    _ => error = true,
                },
                // Height descriptors are allowed (with a width) but unused.
                ("h", _) => {}
                _ => error = true,
            }
        }
        if !error {
            out.push(Candidate {
                url: url.to_owned(),
                descriptor,
            });
        }
    }
}

/// Parses a `sizes` attribute and returns the source size in CSS px.
pub fn parse_sizes(input: &str, media: &MediaContext) -> f32 {
    let vw = media.device.viewport_width;
    for entry in input.split(',').take(64) {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        // The length is the last component; anything before it is the condition.
        let (condition, length) = match entry.rfind(|c: char| is_ws(c) || c == ')') {
            Some(i) if entry[..=i].trim_end().ends_with(')') => {
                let i = entry[..=i].trim_end().len();
                (&entry[..i], entry[i..].trim())
            }
            _ => ("", entry),
        };
        let Some(px) = parse_length(length, vw) else {
            continue;
        };
        if condition.is_empty() || MediaQueryList::parse_str(condition).evaluate(media) {
            return px;
        }
    }
    vw
}

fn parse_length(s: &str, vw: f32) -> Option<f32> {
    let s = s.trim();
    if s == "0" {
        return Some(0.0);
    }
    let units: [(&str, f32); 5] = [
        ("px", 1.0),
        ("vw", vw / 100.0),
        ("em", 16.0),
        ("rem", 16.0),
        ("vmin", vw / 100.0),
    ];
    for (unit, factor) in units {
        if let Some(num) = s.strip_suffix(unit)
            && let Ok(v) = num.parse::<f32>()
            && v.is_finite()
            && v >= 0.0
        {
            return Some(v * factor);
        }
    }
    None
}

/// The chosen image: its URL and the density used to compute its natural size.
#[derive(Debug, Clone, PartialEq)]
pub struct Selected {
    /// The URL as written.
    pub url: String,
    /// Image pixels per CSS px.
    pub density: f32,
}

/// Selects an image from `srcset` candidates plus an optional `src`
/// (density 1), for device pixel ratio `dpr` and source size `source_size`.
pub fn select(
    candidates: &[Candidate],
    src: Option<&str>,
    dpr: f32,
    source_size: f32,
) -> Option<Selected> {
    let mut list: Vec<Selected> = candidates
        .iter()
        .map(|c| Selected {
            url: c.url.clone(),
            density: match c.descriptor {
                Descriptor::None => 1.0,
                Descriptor::Density(x) => x,
                Descriptor::Width(w) => w as f32 / source_size.max(1.0),
            },
        })
        .filter(|s| s.density > 0.0 && s.density.is_finite())
        .collect();
    if let Some(src) = src.filter(|s| !s.trim().is_empty())
        && !list.iter().any(|s| (s.density - 1.0).abs() < f32::EPSILON)
    {
        list.push(Selected {
            url: src.trim().to_owned(),
            density: 1.0,
        });
    }
    let dpr = if dpr.is_finite() && dpr > 0.0 {
        dpr
    } else {
        1.0
    };
    let best_above = list
        .iter()
        .filter(|s| s.density >= dpr - 0.01)
        .min_by(|a, b| a.density.total_cmp(&b.density));
    best_above
        .or_else(|| list.iter().max_by(|a, b| a.density.total_cmp(&b.density)))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustomium_style::computed::{ColorScheme, Device};

    fn media(width: f32) -> MediaContext {
        MediaContext {
            device: Device {
                viewport_width: width,
                viewport_height: 600.0,
                device_pixel_ratio: 1.0,
                color_scheme: ColorScheme::Light,
            },
            scripting: false,
            screen: None,
            print: false,
        }
    }

    #[test]
    fn parses_candidates() {
        let c = parse_srcset("a.png 1x, b.png 2x,c.png 640w , d.png, e,f.png 1.5x");
        let urls: Vec<_> = c.iter().map(|c| c.url.as_str()).collect();
        // A comma inside a URL does not split it.
        assert_eq!(urls, ["a.png", "b.png", "c.png", "d.png", "e,f.png"]);
        assert_eq!(c[1].descriptor, Descriptor::Density(2.0));
        assert_eq!(c[2].descriptor, Descriptor::Width(640));
        assert_eq!(c[3].descriptor, Descriptor::None);
        assert_eq!(c[4].descriptor, Descriptor::Density(1.5));
        // Invalid descriptors drop the candidate.
        assert!(parse_srcset("a.png 2q").is_empty());
        assert!(parse_srcset("a.png 1x 2x").is_empty());
        // Wikipedia-style URLs with commas inside are kept whole.
        let c = parse_srcset("//upload.example/x,y.png 1.5x, //upload.example/z.png 2x");
        assert_eq!(c[0].url, "//upload.example/x,y.png");
    }

    #[test]
    fn selects_by_density() {
        let c = parse_srcset("b.png 2x, c.png 3x");
        assert_eq!(
            select(&c, Some("a.png"), 1.0, 100.0).map(|s| s.url),
            Some("a.png".into())
        );
        assert_eq!(
            select(&c, Some("a.png"), 2.0, 100.0).map(|s| s.url),
            Some("b.png".into())
        );
        assert_eq!(
            select(&c, Some("a.png"), 1.25, 100.0).map(|s| s.url),
            Some("b.png".into())
        );
        assert_eq!(
            select(&c, None, 4.0, 100.0).map(|s| s.url),
            Some("c.png".into())
        );
        assert_eq!(select(&[], None, 1.0, 100.0), None);
        let w = parse_srcset("s.png 400w, m.png 800w, l.png 1600w");
        let pick = select(&w, None, 1.0, 600.0).expect("candidate");
        assert_eq!(pick.url, "m.png");
        assert!((pick.density - 800.0 / 600.0).abs() < 1e-4);
    }

    #[test]
    fn parses_sizes() {
        let m = media(1000.0);
        assert_eq!(parse_sizes("50vw", &m), 500.0);
        assert_eq!(parse_sizes("(max-width: 600px) 100vw, 300px", &m), 300.0);
        assert_eq!(
            parse_sizes("(max-width: 600px) 100vw, 300px", &media(500.0)),
            500.0
        );
        assert_eq!(parse_sizes("bogus", &m), 1000.0);
        assert_eq!(parse_sizes("", &m), 1000.0);
    }
}
