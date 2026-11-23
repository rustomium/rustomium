//! Text of the 2D context: the text preparation algorithm (HTML
//! §4.12.5.1.8), shaping with the engine's text stack and `TextMetrics`.

use rustomium_gfx::{Glyph, GlyphRun, Point};
use rustomium_text::FontContext;
use rustomium_text::bidi::BaseDirection;
use skrifa::MetadataProvider as _;
use skrifa::instance::{LocationRef, NormalizedCoord, Size};

use crate::font::FontSpec;

/// `textAlign`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub enum TextAlign {
    #[default]
    Start,
    End,
    Left,
    Right,
    Center,
}

impl TextAlign {
    /// Parses the keyword.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "start" => Self::Start,
            "end" => Self::End,
            "left" => Self::Left,
            "right" => Self::Right,
            "center" => Self::Center,
            _ => return None,
        })
    }
}

/// `textBaseline`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[allow(missing_docs)]
pub enum TextBaseline {
    Top,
    Hanging,
    Middle,
    #[default]
    Alphabetic,
    Ideographic,
    Bottom,
}

impl TextBaseline {
    /// Parses the keyword.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "top" => Self::Top,
            "hanging" => Self::Hanging,
            "middle" => Self::Middle,
            "alphabetic" => Self::Alphabetic,
            "ideographic" => Self::Ideographic,
            "bottom" => Self::Bottom,
            _ => return None,
        })
    }
}

/// `TextMetrics`.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
#[allow(missing_docs)]
pub struct TextMetrics {
    pub width: f64,
    pub actual_left: f64,
    pub actual_right: f64,
    pub font_ascent: f64,
    pub font_descent: f64,
    pub actual_ascent: f64,
    pub actual_descent: f64,
    pub em_ascent: f64,
    pub em_descent: f64,
    pub hanging: f64,
    pub alphabetic: f64,
    pub ideographic: f64,
}

/// Text laid out at the origin: glyph runs positioned relative to the
/// anchor point (alignment and baseline applied).
#[derive(Clone, Debug, Default)]
pub struct LaidText {
    /// The glyph runs.
    pub runs: Vec<GlyphRun>,
    /// The advance width.
    pub width: f64,
    /// Metrics relative to the anchor.
    pub metrics: TextMetrics,
}

/// Replaces ASCII whitespace with spaces (text preparation step 2).
fn prepare(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\t' | '\n' | '\x0c' | '\r' => ' ',
            c => c,
        })
        .collect()
}

/// Lays out `text` with `font`, aligned by `align` / `baseline` in
/// direction `rtl`, with `letter_spacing` px between characters and
/// `word_spacing` px added to each space.
#[allow(clippy::too_many_arguments)]
pub fn layout(
    fonts: &mut FontContext,
    text: &str,
    font: &FontSpec,
    align: TextAlign,
    baseline: TextBaseline,
    rtl: bool,
    letter_spacing: f64,
    word_spacing: f64,
) -> LaidText {
    let text = prepare(text);
    // Word spacing needs glyphs that map one-to-one onto characters (the
    // common case); other text is laid out without it.
    let spaces: Vec<bool> = text.chars().map(|c| c == ' ').collect();
    let style = font.text_style();
    let shaped = fonts.shape_with_direction(
        &text,
        &style,
        if rtl {
            BaseDirection::Rtl
        } else {
            BaseDirection::Ltr
        },
    );
    let size = f64::from(style.size);
    // Font extents: the primary font's metrics.
    let primary = fonts.resolve(&style).into_iter().next();
    let (ascent, descent) = match &primary {
        Some(f) => {
            let m = f.metrics(style.size);
            (f64::from(m.ascent), f64::from(m.descent))
        }
        None => (f64::from(shaped.ascent), f64::from(shaped.descent)),
    };
    let (em_ascent, em_descent) = if ascent + descent > 0.0 {
        (
            size * ascent / (ascent + descent),
            size * descent / (ascent + descent),
        )
    } else {
        (size * 0.8, size * 0.2)
    };
    let hanging = ascent * 0.8;
    let ideographic = -descent;

    let glyph_count: usize = shaped.runs.iter().map(|r| r.glyphs.len()).sum();
    let word_spacing = if glyph_count == spaces.len() && !rtl {
        word_spacing
    } else {
        0.0
    };
    let mut runs = Vec::new();
    let mut n = 0usize;
    let mut extra = 0.0f64;
    let (mut min_x, mut max_x) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut max_up, mut max_down) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for run in &shaped.runs {
        let mut glyphs = Vec::with_capacity(run.glyphs.len());
        let bounds = GlyphBounds::new(&run.font, run.size);
        for (id, x, y) in run.positioned_glyphs() {
            let x = f64::from(x) + letter_spacing * n as f64 + extra;
            if spaces.get(n).copied().unwrap_or(false) {
                extra += word_spacing;
            }
            n += 1;
            glyphs.push(Glyph { id, x: x as f32, y });
            if let Some((x0, y0, x1, y1)) = bounds.as_ref().and_then(|b| b.bounds(id)) {
                min_x = min_x.min(x + x0);
                max_x = max_x.max(x + x1);
                max_up = max_up.max(y1 - f64::from(y));
                max_down = max_down.max(-y0 + f64::from(y));
            }
        }
        runs.push(GlyphRun {
            font: run.font.clone(),
            size: run.size,
            origin: Point::ZERO,
            glyphs,
            brush: rustomium_gfx::Brush::Solid(rustomium_gfx::Color::BLACK),
        });
    }
    let width = f64::from(shaped.width) + letter_spacing * n as f64 + extra;
    let dx = match (align, rtl) {
        (TextAlign::Left, _) | (TextAlign::Start, false) | (TextAlign::End, true) => 0.0,
        (TextAlign::Right, _) | (TextAlign::End, false) | (TextAlign::Start, true) => -width,
        (TextAlign::Center, _) => -width / 2.0,
    };
    // How far the alphabetic baseline lies below the anchor.
    let dy = match baseline {
        TextBaseline::Alphabetic => 0.0,
        TextBaseline::Top => em_ascent,
        TextBaseline::Hanging => hanging,
        TextBaseline::Middle => (em_ascent - em_descent) / 2.0,
        TextBaseline::Ideographic => ideographic,
        TextBaseline::Bottom => -em_descent,
    };
    for r in &mut runs {
        r.origin = Point::new(dx as f32, dy as f32);
    }
    let (actual_left, actual_right) = if min_x.is_finite() {
        (-(min_x + dx), max_x + dx)
    } else {
        (-dx, dx)
    };
    let (up, down) = if max_up.is_finite() {
        (max_up, max_down)
    } else {
        (0.0, 0.0)
    };
    let metrics = TextMetrics {
        width,
        actual_left,
        actual_right,
        font_ascent: ascent - dy,
        font_descent: descent + dy,
        actual_ascent: up - dy,
        actual_descent: down + dy,
        em_ascent: em_ascent - dy,
        em_descent: em_descent + dy,
        hanging: hanging - dy,
        alphabetic: -dy,
        ideographic: ideographic - dy,
    };
    LaidText {
        runs,
        width,
        metrics,
    }
}

/// Glyph outline bounds of one font at one size (y up).
struct GlyphBounds<'a> {
    font: skrifa::FontRef<'a>,
    coords: Vec<NormalizedCoord>,
    size: f32,
}

impl<'a> GlyphBounds<'a> {
    fn new(font: &'a rustomium_text::Font, size: f32) -> Option<Self> {
        let f = skrifa::FontRef::from_index(font.blob().as_ref(), font.index()).ok()?;
        Some(GlyphBounds {
            font: f,
            coords: font
                .normalized_coords()
                .iter()
                .map(|&c| NormalizedCoord::from_bits(c))
                .collect(),
            size,
        })
    }

    fn bounds(&self, id: u32) -> Option<(f64, f64, f64, f64)> {
        let gm = self
            .font
            .glyph_metrics(Size::new(self.size), LocationRef::new(&self.coords));
        let b = gm.bounds(skrifa::GlyphId::new(id))?;
        Some((
            f64::from(b.x_min),
            f64::from(b.y_min),
            f64::from(b.x_max),
            f64::from(b.y_max),
        ))
    }
}
