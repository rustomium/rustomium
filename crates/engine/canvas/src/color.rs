//! Colours of the 2D context: CSS `<color>` parsing and the canvas
//! serialization (HTML §4.12.5.1.10, "serialization of a color").

use rustomium_style::color::{SpecifiedColor, parse_color_str};
use rustomium_style::computed::{ColorScheme, Rgba as StyleRgba};

/// A colour as the context stores it: 8-bit sRGB, non-premultiplied.
pub type Rgba8 = [u8; 4];

fn to8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Parses a CSS colour; `current` resolves `currentcolor`.
pub fn parse_color(s: &str, current: Rgba8) -> Option<Rgba8> {
    parse_color_serialized(s, current).map(|(c, _)| c)
}

/// Texts in the colour cache (per thread) before it starts over.
const CACHE_ENTRIES: usize = 1024;

/// Texts longer than this are parsed each time (not kept).
const CACHE_TEXT: usize = 128;

/// A parsed colour and its canvas serialization.
type Parsed = Option<(Rgba8, std::rc::Rc<str>)>;

/// The parses of a text, by the `currentcolor` they were resolved with.
type Variants = Vec<(Rgba8, Parsed)>;

thread_local! {
    /// Colours parsed before (by text, then by the `currentcolor` they
    /// were resolved with): pages set `fillStyle` and `strokeStyle` to a
    /// few strings again and again.
    static CACHE: std::cell::RefCell<std::collections::HashMap<Box<str>, Variants>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// [`parse_color`] and the colour's [`serialize_color`], from a cache of
/// the texts parsed before.
pub fn parse_color_serialized(s: &str, current: Rgba8) -> Parsed {
    let parse = || parse_uncached(s, current).map(|c| (c, std::rc::Rc::from(serialize_color(c))));
    if s.len() > CACHE_TEXT {
        return parse();
    }
    let hit = CACHE.with_borrow(|c| {
        c.get(s)
            .and_then(|v| v.iter().find(|(cur, _)| *cur == current))
            .map(|(_, p)| p.clone())
    });
    if let Some(hit) = hit {
        return hit;
    }
    let out = parse();
    CACHE.with_borrow_mut(|c| {
        if c.len() >= CACHE_ENTRIES {
            c.clear();
        }
        let v = c.entry(s.into()).or_default();
        if v.len() >= 8 {
            v.clear();
        }
        v.push((current, out.clone()));
    });
    out
}

fn parse_uncached(s: &str, current: Rgba8) -> Option<Rgba8> {
    let c = parse_color_str(s.trim())?;
    let cur = StyleRgba {
        r: f32::from(current[0]) / 255.0,
        g: f32::from(current[1]) / 255.0,
        b: f32::from(current[2]) / 255.0,
        a: f32::from(current[3]) / 255.0,
    };
    let rgba = match &c {
        SpecifiedColor::CurrentColor => cur,
        c => c.to_rgba(cur, ColorScheme::Light),
    };
    Some([to8(rgba.r), to8(rgba.g), to8(rgba.b), to8(rgba.a)])
}

/// The canvas serialization: `#rrggbb` when opaque, else `rgba(r, g, b, a)`.
pub fn serialize_color(c: Rgba8) -> String {
    if c[3] == 255 {
        format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
    } else {
        format!(
            "rgba({}, {}, {}, {})",
            c[0],
            c[1],
            c[2],
            serialize_alpha(c[3])
        )
    }
}

/// The shortest decimal that maps back to the same 8-bit alpha.
fn serialize_alpha(a: u8) -> String {
    if a == 0 {
        return "0".into();
    }
    let v = f64::from(a) / 255.0;
    let two = (v * 100.0).round() / 100.0;
    let pick = if (two * 255.0).round() as u8 == a {
        two
    } else {
        (v * 1000.0).round() / 1000.0
    };
    let s = format!("{pick}");
    s
}

/// The colour as drawing components (0–1).
pub fn to_f32(c: Rgba8) -> [f32; 4] {
    [
        f32::from(c[0]) / 255.0,
        f32::from(c[1]) / 255.0,
        f32::from(c[2]) / 255.0,
        f32::from(c[3]) / 255.0,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_serialize() {
        let p = |s: &str| parse_color(s, [0, 0, 0, 255]).map(serialize_color);
        assert_eq!(p("#0f0").as_deref(), Some("#00ff00"));
        assert_eq!(p("red").as_deref(), Some("#ff0000"));
        assert_eq!(
            p("rgba(255, 0, 0, 0.5)").as_deref(),
            Some("rgba(255, 0, 0, 0.5)")
        );
        assert_eq!(p("transparent").as_deref(), Some("rgba(0, 0, 0, 0)"));
        assert_eq!(p("rgba(0,0,0,0.2)").as_deref(), Some("rgba(0, 0, 0, 0.2)"));
        assert_eq!(p("bogus"), None);
        assert_eq!(p("currentColor").as_deref(), Some("#000000"));
    }
}
