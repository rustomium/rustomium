//! Attribute micro-syntaxes: numbers, lengths, lists, `transform`,
//! `viewBox` and `preserveAspectRatio`.

use rustomium_gfx::{Affine, Rect};

/// Largest coordinate magnitude accepted (larger values are clamped), so
/// hostile input cannot overflow the rasterizer.
pub(crate) const MAX_COORD: f32 = 1.0e7;

/// Clamps a parsed value to a finite, sane range.
pub(crate) fn sane(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-MAX_COORD, MAX_COORD)
    } else {
        0.0
    }
}

/// A cursor over number lists (path data, `points`, `viewBox`, …).
pub(crate) struct Lexer<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> Lexer<'a> {
    pub(crate) fn new(s: &'a str) -> Self {
        Lexer {
            s: s.as_bytes(),
            i: 0,
        }
    }

    pub(crate) fn skip_ws(&mut self) {
        while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }

    pub(crate) fn skip_sep(&mut self) {
        self.skip_ws();
        if self.i < self.s.len() && self.s[self.i] == b',' {
            self.i += 1;
            self.skip_ws();
        }
    }

    /// The next number (after optional whitespace and one comma).
    pub(crate) fn number(&mut self) -> Option<f32> {
        self.skip_sep();
        let start = self.i;
        let s = self.s;
        let mut i = self.i;
        if i < s.len() && (s[i] == b'+' || s[i] == b'-') {
            i += 1;
        }
        let mut digits = false;
        while i < s.len() && s[i].is_ascii_digit() {
            i += 1;
            digits = true;
        }
        if i < s.len() && s[i] == b'.' {
            i += 1;
            // Digits must follow the point ("23." is an error).
            digits = false;
            while i < s.len() && s[i].is_ascii_digit() {
                i += 1;
                digits = true;
            }
        }
        if !digits {
            return None;
        }
        if i < s.len() && (s[i] == b'e' || s[i] == b'E') {
            let mut j = i + 1;
            if j < s.len() && (s[j] == b'+' || s[j] == b'-') {
                j += 1;
            }
            if j < s.len() && s[j].is_ascii_digit() {
                while j < s.len() && s[j].is_ascii_digit() {
                    j += 1;
                }
                i = j;
            }
        }
        self.i = i;
        let v: f32 = std::str::from_utf8(&s[start..i]).ok()?.parse().ok()?;
        Some(sane(v))
    }

    /// An arc flag: a single `0` or `1`, possibly not separated.
    pub(crate) fn flag(&mut self) -> Option<bool> {
        self.skip_sep();
        let c = *self.s.get(self.i)?;
        let v = match c {
            b'0' => false,
            b'1' => true,
            _ => return None,
        };
        self.i += 1;
        Some(v)
    }

    /// A path command letter.
    pub(crate) fn command(&mut self) -> Option<u8> {
        self.skip_ws();
        let c = *self.s.get(self.i)?;
        if c.is_ascii_alphabetic() && c != b'e' && c != b'E' {
            self.i += 1;
            Some(c)
        } else {
            None
        }
    }

    pub(crate) fn at_end(&mut self) -> bool {
        self.skip_ws();
        self.i >= self.s.len()
    }

    pub(crate) fn pos(&self) -> usize {
        self.i
    }

    pub(crate) fn bump(&mut self) {
        self.i = (self.i + 1).min(self.s.len());
    }

    /// The unparsed rest (after whitespace).
    pub(crate) fn rest(&mut self) -> &'a str {
        self.skip_ws();
        std::str::from_utf8(&self.s[self.i..]).unwrap_or("")
    }
}

/// A list of numbers separated by whitespace and/or commas. Stops at the
/// first error (keeping what was parsed), at most `limit` values.
pub(crate) fn numbers(s: &str, limit: usize) -> Vec<f32> {
    let mut out = Vec::new();
    let mut lx = Lexer::new(s);
    while out.len() < limit {
        match lx.number() {
            Some(n) => out.push(n),
            None => break,
        }
    }
    out
}

/// A list of numbers that must cover the whole string (comma or
/// whitespace separated, no leading, trailing or doubled commas).
pub(crate) fn strict_numbers(s: &str, limit: usize) -> Option<Vec<f32>> {
    let b = s.as_bytes();
    let mut lx = Lexer::new(s);
    let mut out = Vec::new();
    let mut comma = false;
    loop {
        lx.skip_ws();
        if lx.at_end() {
            if comma {
                return None;
            }
            break;
        }
        if b.get(lx.pos()) == Some(&b',') {
            return None;
        }
        let n = lx.number()?;
        out.push(n);
        if out.len() > limit {
            return None;
        }
        lx.skip_ws();
        comma = false;
        if b.get(lx.pos()) == Some(&b',') {
            comma = true;
            lx.bump();
        }
        // Anything else must start the next number.
        if let Some(&c) = b.get(lx.pos())
            && !(c.is_ascii_digit() || matches!(c, b'+' | b'-' | b'.') || c.is_ascii_whitespace())
        {
            return None;
        }
    }
    Some(out)
}

/// A plain number (`1.5`, `-2e3`), the whole string.
pub(crate) fn number(s: &str) -> Option<f32> {
    let mut lx = Lexer::new(s);
    let v = lx.number()?;
    lx.at_end().then_some(v)
}

/// A unit of an SVG `<length>`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Unit {
    /// User units / px (also absolute units, converted).
    Px,
    /// `em` (font size).
    Em,
    /// `ex` (half the font size).
    Ex,
    /// `%`.
    Percent,
}

/// A parsed `<length>` attribute value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Length {
    pub(crate) value: f32,
    pub(crate) unit: Unit,
}

impl Length {
    pub(crate) const ZERO: Length = Length {
        value: 0.0,
        unit: Unit::Px,
    };

    #[cfg(test)]
    pub(crate) fn px(v: f32) -> Length {
        Length {
            value: v,
            unit: Unit::Px,
        }
    }

    pub(crate) fn percent(v: f32) -> Length {
        Length {
            value: v,
            unit: Unit::Percent,
        }
    }

    /// Resolves against a percentage `basis` and `font_size`.
    pub(crate) fn resolve(self, basis: f32, font_size: f32) -> f32 {
        sane(match self.unit {
            Unit::Px => self.value,
            Unit::Em => self.value * font_size,
            Unit::Ex => self.value * font_size / 2.0,
            Unit::Percent => self.value / 100.0 * basis,
        })
    }
}

/// Parses an SVG `<length>` / `<length-percentage>` attribute.
pub(crate) fn length(s: &str) -> Option<Length> {
    let mut lx = Lexer::new(s);
    let v = lx.number()?;
    let unit = lx.rest().trim();
    let (unit, factor) = match unit.to_ascii_lowercase().as_str() {
        "" | "px" => (Unit::Px, 1.0),
        "%" => (Unit::Percent, 1.0),
        "em" => (Unit::Em, 1.0),
        "ex" => (Unit::Ex, 1.0),
        "in" => (Unit::Px, 96.0),
        "cm" => (Unit::Px, 96.0 / 2.54),
        "mm" => (Unit::Px, 96.0 / 25.4),
        "pt" => (Unit::Px, 4.0 / 3.0),
        "pc" => (Unit::Px, 16.0),
        "q" => (Unit::Px, 96.0 / 101.6),
        _ => return None,
    };
    Some(Length {
        value: sane(v * factor),
        unit,
    })
}

/// Parses a list of lengths (`x`, `dx` on text).
pub(crate) fn length_list(s: &str, limit: usize) -> Vec<Length> {
    s.split(|c: char| c == ',' || c.is_ascii_whitespace())
        .filter(|t| !t.is_empty())
        .take(limit)
        .map_while(length)
        .collect()
}

/// Parses an SVG `transform` attribute (SVG 1.1 grammar, also accepting
/// units-free CSS-like separators). Invalid lists yield the identity.
pub(crate) fn transform(s: &str) -> Affine {
    transform_checked(s).unwrap_or(Affine::IDENTITY)
}

/// [`transform`], `None` on a syntax error.
fn transform_checked(s: &str) -> Option<Affine> {
    let mut out = Affine::IDENTITY;
    let mut rest = s.trim();
    let mut guard = 0;
    while !rest.is_empty() && guard < 256 {
        guard += 1;
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
        if rest.is_empty() {
            break;
        }
        let open = rest.find('(')?;
        let name = rest[..open].trim();
        let close = rest[open..].find(')')?;
        let args = strict_numbers(&rest[open + 1..open + close], 7)?;
        let a = |i: usize| f64::from(args.get(i).copied().unwrap_or(0.0));
        let t = match (name, args.len()) {
            ("matrix", 6) => Affine([a(0), a(1), a(2), a(3), a(4), a(5)]),
            ("translate", 1) => Affine([1.0, 0.0, 0.0, 1.0, a(0), 0.0]),
            ("translate", 2) => Affine([1.0, 0.0, 0.0, 1.0, a(0), a(1)]),
            ("scale", 1) => Affine([a(0), 0.0, 0.0, a(0), 0.0, 0.0]),
            ("scale", 2) => Affine([a(0), 0.0, 0.0, a(1), 0.0, 0.0]),
            ("rotate", 1 | 3) => {
                let (s, c) = a(0).to_radians().sin_cos();
                let r = Affine([c, s, -s, c, 0.0, 0.0]);
                if args.len() == 3 {
                    let (cx, cy) = (a(1), a(2));
                    Affine([1.0, 0.0, 0.0, 1.0, cx, cy])
                        * r
                        * Affine([1.0, 0.0, 0.0, 1.0, -cx, -cy])
                } else {
                    r
                }
            }
            ("skewX", 1) => Affine([1.0, 0.0, a(0).to_radians().tan(), 1.0, 0.0, 0.0]),
            ("skewY", 1) => Affine([1.0, a(0).to_radians().tan(), 0.0, 1.0, 0.0, 0.0]),
            _ => return None,
        };
        out = out * t;
        rest = &rest[open + close + 1..];
    }
    out.0.iter().all(|v| v.is_finite()).then(|| snap(out))
}

/// Snaps rounding noise (e.g. of `rotate(90)`) so exact transforms render
/// identically to their untransformed equivalents.
pub(crate) fn snap(t: Affine) -> Affine {
    let s = |v: f64, eps: f64| {
        let r = v.round();
        if (v - r).abs() < eps { r } else { v }
    };
    let [a, b, c, d, e, f] = t.0;
    Affine([
        s(a, 1e-5),
        s(b, 1e-5),
        s(c, 1e-5),
        s(d, 1e-5),
        s(e, 1e-3),
        s(f, 1e-3),
    ])
}

/// A `transform` attribute, `None` when empty or invalid.
pub(crate) fn transform_opt(s: &str) -> Option<Affine> {
    if s.trim().is_empty() {
        return None;
    }
    transform_checked(s)
}

/// A `viewBox`: x, y, width, height (width and height positive).
pub(crate) fn view_box(s: &str) -> Option<Rect> {
    let n = numbers(s, 5);
    (n.len() == 4 && n[2] > 0.0 && n[3] > 0.0)
        .then(|| Rect::new(n[0], n[1], n[0] + n[2], n[1] + n[3]))
}

/// Whether a `viewBox` value has a zero width or height, which disables
/// rendering of the element (SVG 2 §8.7).
pub(crate) fn view_box_disabled(s: Option<&str>) -> bool {
    let Some(s) = s else { return false };
    let n = numbers(s, 5);
    n.len() == 4 && n[2] >= 0.0 && n[3] >= 0.0 && (n[2] == 0.0 || n[3] == 0.0)
}

/// Alignment of `preserveAspectRatio` along one axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Align {
    Min,
    Mid,
    Max,
}

/// A parsed `preserveAspectRatio`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AspectRatio {
    /// `None` for `none` (stretch).
    pub(crate) align: Option<(Align, Align)>,
    /// `slice` (cover) instead of `meet` (contain).
    pub(crate) slice: bool,
}

impl Default for AspectRatio {
    fn default() -> Self {
        AspectRatio {
            align: Some((Align::Mid, Align::Mid)),
            slice: false,
        }
    }
}

/// Parses `preserveAspectRatio` (invalid values give the default).
pub(crate) fn aspect_ratio(s: &str) -> AspectRatio {
    let mut words = s.split_ascii_whitespace();
    let mut first = words.next().unwrap_or("");
    if first == "defer" {
        first = words.next().unwrap_or("");
    }
    let align = match first {
        "none" => None,
        "xMinYMin" => Some((Align::Min, Align::Min)),
        "xMidYMin" => Some((Align::Mid, Align::Min)),
        "xMaxYMin" => Some((Align::Max, Align::Min)),
        "xMinYMid" => Some((Align::Min, Align::Mid)),
        "xMidYMid" => Some((Align::Mid, Align::Mid)),
        "xMaxYMid" => Some((Align::Max, Align::Mid)),
        "xMinYMax" => Some((Align::Min, Align::Max)),
        "xMidYMax" => Some((Align::Mid, Align::Max)),
        "xMaxYMax" => Some((Align::Max, Align::Max)),
        _ => return AspectRatio::default(),
    };
    let slice = match words.next() {
        None | Some("meet") => false,
        Some("slice") => true,
        Some(_) => return AspectRatio::default(),
    };
    if words.next().is_some() {
        return AspectRatio::default();
    }
    AspectRatio { align, slice }
}

/// The transform mapping `view_box` into the viewport `port`
/// (SVG 2 §8.2 "equivalent transform of an SVG viewport").
pub(crate) fn view_box_transform(view_box: Rect, ar: AspectRatio, port: Rect) -> Affine {
    let (vw, vh) = (view_box.width(), view_box.height());
    if !(vw > 0.0 && vh > 0.0) {
        return Affine::translate(port.x0, port.y0);
    }
    let mut sx = port.width() / vw;
    let mut sy = port.height() / vh;
    let Some((ax, ay)) = ar.align else {
        return Affine::translate(port.x0, port.y0)
            * Affine::scale_non_uniform(sx, sy)
            * Affine::translate(-view_box.x0, -view_box.y0);
    };
    let s = if ar.slice { sx.max(sy) } else { sx.min(sy) };
    sx = s;
    sy = s;
    let mut tx = port.x0 - view_box.x0 * sx;
    let mut ty = port.y0 - view_box.y0 * sy;
    let extra_w = port.width() - vw * sx;
    let extra_h = port.height() - vh * sy;
    match ax {
        Align::Min => {}
        Align::Mid => tx += extra_w / 2.0,
        Align::Max => tx += extra_w,
    }
    match ay {
        Align::Min => {}
        Align::Mid => ty += extra_h / 2.0,
        Align::Max => ty += extra_h,
    }
    Affine::translate(tx, ty) * Affine::scale_non_uniform(sx, sy)
}

/// The URL fragment of a `url(#id)` / `href="#id"` reference. A reference
/// to another document (anything before `#` other than `document_url`) is
/// not followed.
pub(crate) fn fragment<'a>(reference: &'a str, document_url: Option<&str>) -> Option<&'a str> {
    let r = reference.trim();
    let (before, id) = r.split_once('#')?;
    if !before.is_empty() {
        let doc = document_url?;
        let doc = doc.split('#').next().unwrap_or(doc);
        if before != doc {
            return None;
        }
    }
    (!id.is_empty()).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: Affine, b: [f64; 6]) -> bool {
        a.0.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-4)
    }

    #[test]
    fn numbers_and_lengths() {
        assert_eq!(numbers("1,2 3-4.5.5e1", 10), vec![1.0, 2.0, 3.0, -4.5, 5.0]);
        assert_eq!(numbers("1 2 x 3", 10), vec![1.0, 2.0]);
        assert_eq!(number(" 2.5 "), Some(2.5));
        assert_eq!(number("2.5px"), None);
        assert_eq!(length("10"), Some(Length::px(10.0)));
        assert_eq!(length("50%"), Some(Length::percent(50.0)));
        assert_eq!(length("1in").map(|l| l.value), Some(96.0));
        assert_eq!(length("2em").map(|l| l.resolve(0.0, 10.0)), Some(20.0));
        assert_eq!(length("bogus"), None);
        assert_eq!(number("1e999"), Some(0.0));
        assert_eq!(length_list("1 2,3%", 10).len(), 3);
    }

    #[test]
    fn transforms() {
        assert!(close(
            transform("translate(10)"),
            [1.0, 0.0, 0.0, 1.0, 10.0, 0.0]
        ));
        assert!(close(
            transform("translate(10 20) scale(2)"),
            [2.0, 0.0, 0.0, 2.0, 10.0, 20.0]
        ));
        assert!(close(
            transform("rotate(90)"),
            [0.0, 1.0, -1.0, 0.0, 0.0, 0.0]
        ));
        let r = transform("rotate(90 10 10)");
        let p = r.apply(rustomium_gfx::Point::new(10.0, 0.0));
        assert!((p.x - 20.0).abs() < 1e-4 && (p.y - 10.0).abs() < 1e-4);
        assert!(close(
            transform("matrix(1 2 3 4 5 6)"),
            [1.0, 2.0, 3.0, 4.0, 5.0, 6.0]
        ));
        assert!(close(
            transform("skewX(45)"),
            [1.0, 0.0, 1.0, 1.0, 0.0, 0.0]
        ));
        // Errors give the identity.
        assert!(close(
            transform("scale(1 2 3)"),
            [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]
        ));
        assert!(close(transform("foo(1)"), [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]));
        assert!(close(
            transform("translate(1"),
            [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]
        ));
        // CSS units, trailing commas and junk invalidate the list.
        for bad in [
            "translate(10px 10px)",
            "rotate(90,)",
            "rotate(90,invalid,invalid)",
            "scale(,2)",
            "scale(1,,2)",
        ] {
            assert!(
                close(transform(bad), [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]),
                "{bad}"
            );
        }
        assert!(close(
            transform("translate(1-2)"),
            [1.0, 0.0, 0.0, 1.0, 1.0, -2.0]
        ));
        assert!(close(
            transform("translate(1,2)scale(2)"),
            [2.0, 0.0, 0.0, 2.0, 1.0, 2.0]
        ));
    }

    #[test]
    fn preserve_aspect_ratio_cases() {
        let vb = Rect::new(0.0, 0.0, 10.0, 10.0);
        let port = Rect::new(0.0, 0.0, 200.0, 100.0);
        // meet, centred horizontally.
        let t = view_box_transform(vb, aspect_ratio("xMidYMid meet"), port);
        assert!(close(t, [10.0, 0.0, 0.0, 10.0, 50.0, 0.0]));
        let t = view_box_transform(vb, aspect_ratio("xMinYMin"), port);
        assert!(close(t, [10.0, 0.0, 0.0, 10.0, 0.0, 0.0]));
        let t = view_box_transform(vb, aspect_ratio("xMaxYMax meet"), port);
        assert!(close(t, [10.0, 0.0, 0.0, 10.0, 100.0, 0.0]));
        // slice covers.
        let t = view_box_transform(vb, aspect_ratio("xMidYMid slice"), port);
        assert!(close(t, [20.0, 0.0, 0.0, 20.0, 0.0, -50.0]));
        let t = view_box_transform(vb, aspect_ratio("xMinYMax slice"), port);
        assert!(close(t, [20.0, 0.0, 0.0, 20.0, 0.0, -100.0]));
        // none stretches.
        let t = view_box_transform(vb, aspect_ratio("none"), port);
        assert!(close(t, [20.0, 0.0, 0.0, 10.0, 0.0, 0.0]));
        // Offsets of the viewBox origin.
        let t = view_box_transform(Rect::new(5.0, 5.0, 15.0, 15.0), aspect_ratio("none"), port);
        assert!(close(t, [20.0, 0.0, 0.0, 10.0, -100.0, -50.0]));
        assert_eq!(aspect_ratio("bogus"), AspectRatio::default());
        assert!(aspect_ratio("defer xMinYMin slice").slice);
        assert!(view_box("0 0 0 10").is_none());
        assert!(view_box("0 0 10").is_none());
        assert!(view_box_disabled(Some("0 0 0 10")));
        assert!(!view_box_disabled(Some("0 0 -1 10")));
        assert!(!view_box_disabled(Some("0 0 5 10")));
        assert!(!view_box_disabled(None));
    }

    #[test]
    fn fragments() {
        assert_eq!(fragment("#a", None), Some("a"));
        assert_eq!(fragment(" #a ", None), Some("a"));
        assert_eq!(fragment("other.svg#a", None), None);
        assert_eq!(fragment("doc.html#a", Some("doc.html")), Some("a"));
        assert_eq!(fragment("a", None), None);
    }
}
