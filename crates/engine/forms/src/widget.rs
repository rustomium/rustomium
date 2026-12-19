//! Form controls as widgets: which elements the engine draws itself, their
//! natural sizes (HTML Rendering §15.5: `size`, `cols`/`rows`, font
//! metrics), the geometry shared by painting and hit testing (text
//! layout, caret, list rows, range thumb), and painting into a
//! [`DisplayList`].
//!
//! The control's box (border, background, padding) is ordinary CSS from
//! the UA stylesheet, so author CSS restyles it; the widget paints only
//! the inside: text, caret and selection, check marks, the drop-down
//! arrow, list rows, slider, bars. With `appearance: none` the native
//! decorations (check marks, arrows, slider, bars) are not drawn, but text
//! fields and selects still show their text.

use rustomium_dom::forms::TextSelection;
use rustomium_dom::{Dom, NodeId};
use rustomium_gfx::{
    Color, CornerRadii, DisplayList, LineCap, Path, Point, Rect, Shape, StrokeStyle,
};
use rustomium_style::computed::{ColorScheme, ComputedValues, Rgba, TextAlign};
use rustomium_style::ui::Appearance;
use rustomium_text::{FontContext, ShapedText, TextStyle};

use crate::number::{parse_float_lenient, parse_valid_float};
use crate::owner;
use crate::types::{ControlKind, InputType, control_kind, html_name};
use crate::value;

/// What a widget looks like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Widget {
    /// A single-line text field (text-like `input` types; date/time types
    /// are plain text fields for now).
    TextField(InputType),
    /// `<textarea>`.
    TextArea,
    /// `input type=submit|reset|button|image`: a push button with a label.
    InputButton,
    /// `input type=checkbox`.
    Checkbox,
    /// `input type=radio`.
    Radio,
    /// `<select>` drawn as a drop-down box.
    Select,
    /// `<select multiple>` or with `size` > 1: a list box.
    ListBox,
    /// `input type=range`.
    Range,
    /// `input type=color`: a colour swatch.
    Color,
    /// `input type=file`: a button and a label (no picker yet).
    File,
    /// `<progress>`.
    Progress,
    /// `<meter>`.
    Meter,
    /// The controls of `<audio controls>` (play/pause, time, seek bar,
    /// mute) and of `<video controls>` (the same and a fullscreen button,
    /// in a bar over the bottom of the video; the video keeps its own
    /// size, see [`is_video_controls`]).
    MediaControls,
}

impl Widget {
    /// Whether the widget edits text.
    pub fn is_text(self) -> bool {
        matches!(self, Widget::TextField(_) | Widget::TextArea)
    }
}

/// The widget `el` is drawn as, if any.
pub fn widget_for(dom: &Dom, el: NodeId) -> Option<Widget> {
    Some(match control_kind(dom, el) {
        Some(ControlKind::Input(t)) => match t {
            InputType::Hidden => return None,
            InputType::Submit | InputType::Reset | InputType::Button | InputType::Image => {
                Widget::InputButton
            }
            InputType::Checkbox => Widget::Checkbox,
            InputType::Radio => Widget::Radio,
            InputType::Range => Widget::Range,
            InputType::Color => Widget::Color,
            InputType::File => Widget::File,
            t => Widget::TextField(t),
        },
        Some(ControlKind::TextArea) => Widget::TextArea,
        Some(ControlKind::Select) => {
            if value::is_dropdown(dom, el) {
                Widget::Select
            } else {
                Widget::ListBox
            }
        }
        _ => match html_name(dom, el)? {
            "progress" => Widget::Progress,
            "meter" => Widget::Meter,
            "audio" | "video" if dom.has_attribute(el, "controls") => Widget::MediaControls,
            _ => return None,
        },
    })
}

// ------------------------------------------------------------ metrics

/// Text style and used metrics of a control's font.
#[derive(Debug, Clone)]
pub struct FontInfo {
    /// The text style.
    pub style: TextStyle,
    /// Ascent (rounded, as layout does).
    pub ascent: f32,
    /// Descent (rounded).
    pub descent: f32,
    /// The used line height.
    pub line_height: f32,
}

/// Font information for a control style.
pub fn font_info(style: &ComputedValues, fonts: &mut FontContext) -> FontInfo {
    let ts = rustomium_layout_text_style(style);
    let m = fonts.metrics(&ts);
    let (ascent, descent, gap) = (m.ascent.round(), m.descent.round(), m.line_gap.round());
    let normal = ascent + descent + gap;
    let lh = style.line_height_px(normal);
    FontInfo {
        style: ts,
        ascent,
        descent,
        line_height: if lh.is_finite() && lh > 0.0 {
            lh
        } else {
            normal
        },
    }
}

fn rustomium_layout_text_style(style: &ComputedValues) -> TextStyle {
    rustomium_layout::text_style(&style.font)
}

/// Average character width used for `size` / `cols`.
fn avg_char_width(f: &FontInfo, fonts: &mut FontContext) -> f32 {
    let s = fonts.shape("abcdefghijklmnopqrstuvwxyz0123456789", &f.style);
    (s.width / 36.0).max(1.0)
}

/// Width reserved for a number field's spin buttons.
pub const SPIN_WIDTH: f32 = 15.0;
/// Width reserved for a drop-down arrow.
pub const ARROW_WIDTH: f32 = 20.0;
/// Width of list box / text area scroll bars.
pub const SCROLLBAR_WIDTH: f32 = 12.0;

/// The natural content size and baseline of a widget.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Measure {
    /// Content width.
    pub width: f32,
    /// Content height.
    pub height: f32,
    /// Baseline from the content-box top.
    pub baseline: Option<f32>,
}

fn positive_attr(dom: &Dom, el: NodeId, name: &str) -> Option<u32> {
    dom.get_attribute(el, name)
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&n| n > 0)
}

/// The label of an input button.
pub fn button_label(dom: &Dom, el: NodeId) -> String {
    let t = crate::types::input_type(dom, el);
    if let Some(v) = dom.get_attribute(el, "value") {
        return v.replace(['\r', '\n'], " ");
    }
    match t {
        InputType::Submit => "Submit",
        InputType::Reset => "Reset",
        InputType::Image => dom.get_attribute(el, "alt").unwrap_or("Submit"),
        _ => "",
    }
    .to_owned()
}

/// The rows of a list box or drop-down popup.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    /// The `option` or `optgroup`.
    pub node: NodeId,
    /// An `optgroup` label row.
    pub group: bool,
    /// Indented (an option inside a group).
    pub indent: bool,
    /// The label.
    pub label: String,
}

/// The rows of a `select`: group labels and options in tree order.
pub fn select_rows(dom: &Dom, select: NodeId) -> Vec<Row> {
    let mut rows = Vec::new();
    for c in dom.element_children(select) {
        match html_name(dom, c) {
            Some("option") => rows.push(Row {
                node: c,
                group: false,
                indent: false,
                label: value::option_label(dom, c),
            }),
            Some("optgroup") => {
                rows.push(Row {
                    node: c,
                    group: true,
                    indent: false,
                    label: dom.get_attribute(c, "label").unwrap_or("").to_owned(),
                });
                for o in dom.element_children(c) {
                    if crate::types::is_html(dom, o, "option") {
                        rows.push(Row {
                            node: o,
                            group: false,
                            indent: true,
                            label: value::option_label(dom, o),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    rows
}

/// Indentation of options inside a group.
pub const GROUP_INDENT: f32 = 12.0;

/// The natural size of `el`'s widget for `style`.
pub fn measure(
    dom: &Dom,
    el: NodeId,
    widget: Widget,
    style: &ComputedValues,
    fonts: &mut FontContext,
) -> Measure {
    let f = font_info(style, fonts);
    let text_baseline = (f.line_height - (f.ascent + f.descent)) / 2.0 + f.ascent;
    let line = |width: f32| Measure {
        width: width.max(0.0),
        height: f.line_height,
        baseline: Some(text_baseline),
    };
    let em = style.font.size;
    // `field-sizing: content` (CSS UI 4): text controls take the size of
    // their value (or, when empty, of their placeholder), plus room for
    // the caret.
    let content_sized = style.field_sizing == rustomium_style::ui::FieldSizing::Content;
    if content_sized && matches!(widget, Widget::TextField(_) | Widget::TextArea) {
        let v = value::value(dom, el);
        let text = if v.is_empty() {
            dom.get_attribute(el, "placeholder")
                .map(|p| p.replace(['\r', '\n'], ""))
                .unwrap_or_default()
        } else {
            display_text(widget, &v)
        };
        const CARET: f32 = 1.0;
        if let Widget::TextField(t) = widget {
            let w = fonts.shape(&text, &f.style).width + CARET;
            return line(if t == InputType::Number {
                w + SPIN_WIDTH
            } else {
                w
            });
        }
        let lines: Vec<&str> = text.split('\n').collect();
        let w = lines
            .iter()
            .map(|l| fonts.shape(l, &f.style).width)
            .fold(0.0f32, f32::max);
        return Measure {
            width: w + CARET,
            height: lines.len().max(1) as f32 * f.line_height,
            baseline: Some(text_baseline),
        };
    }
    match widget {
        Widget::TextField(t) => {
            let size = positive_attr(dom, el, "size").unwrap_or(20) as f32;
            let w = size * avg_char_width(&f, fonts);
            line(if t == InputType::Number {
                w + SPIN_WIDTH
            } else {
                w
            })
        }
        Widget::TextArea => {
            let cols = positive_attr(dom, el, "cols").unwrap_or(20) as f32;
            let rows = positive_attr(dom, el, "rows").unwrap_or(2) as f32;
            Measure {
                width: cols * avg_char_width(&f, fonts) + SCROLLBAR_WIDTH,
                height: rows * f.line_height,
                baseline: Some(text_baseline),
            }
        }
        Widget::InputButton => {
            let label = button_label(dom, el);
            line(fonts.shape(&label, &f.style).width)
        }
        Widget::Checkbox | Widget::Radio => Measure {
            width: 13.0,
            height: 13.0,
            baseline: None,
        },
        Widget::Select | Widget::ListBox => {
            let rows = select_rows(dom, el);
            let mut w: f32 = 0.0;
            for r in &rows {
                let lw = fonts.shape(&r.label, &f.style).width;
                w = w.max(lw + if r.indent { GROUP_INDENT } else { 0.0 });
            }
            // (One pixel of slack keeps the widest label from being
            // truncated by rounding.)
            let w = w.ceil() + 1.0;
            if widget == Widget::Select {
                line(w + ARROW_WIDTH)
            } else {
                let n = value::display_size(dom, el) as f32;
                Measure {
                    width: w + SCROLLBAR_WIDTH + 4.0,
                    height: n * f.line_height,
                    // Like a block: the bottom margin edge sits on the baseline.
                    baseline: None,
                }
            }
        }
        Widget::Range => Measure {
            width: 129.0,
            height: 16.0,
            baseline: None,
        },
        Widget::Color => Measure {
            width: 40.0,
            height: 15.0,
            baseline: None,
        },
        Widget::File => {
            let a = fonts.shape("Choose File", &f.style).width;
            let b = fonts.shape("No file chosen", &f.style).width;
            line(a + 12.0 + 6.0 + b)
        }
        Widget::Progress => Measure {
            width: 10.0 * em,
            height: em,
            baseline: None,
        },
        Widget::Meter => Measure {
            width: 5.0 * em,
            height: em,
            baseline: None,
        },
        Widget::MediaControls => Measure {
            width: MEDIA_WIDTH,
            height: MEDIA_HEIGHT,
            baseline: None,
        },
    }
}

// ------------------------------------------------------------ media controls

/// Whether `el` is a `<video controls>`: its controls are a bar painted
/// over the video, which lays out as a video (not as a widget).
pub fn is_video_controls(dom: &Dom, el: NodeId) -> bool {
    // `el` may be gone (the element the pointer left was removed).
    dom.contains(el) && dom.is_html_element(el, "video") && dom.has_attribute(el, "controls")
}

/// Natural size of `<audio controls>`.
pub const MEDIA_WIDTH: f32 = 300.0;
/// Natural height of `<audio controls>`.
pub const MEDIA_HEIGHT: f32 = 40.0;

/// A part of the media controls.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MediaPart {
    /// The play/pause button.
    PlayPause,
    /// The seek bar, at this fraction of the duration (0–1).
    Seek(f64),
    /// The mute button.
    Mute,
    /// The fullscreen button (`<video controls>`).
    Fullscreen,
    /// The video itself, outside the control bar (a click plays or
    /// pauses).
    Video,
}

/// Where the parts of the media controls are.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MediaLayout {
    /// The play/pause button.
    pub play: Rect,
    /// The time label.
    pub time: Rect,
    /// The seek bar.
    pub seek: Rect,
    /// The mute button.
    pub mute: Rect,
    /// The fullscreen button (`<video controls>`).
    pub fullscreen: Option<Rect>,
}

/// Where the parts of the controls are inside the bar `content`; with a
/// fullscreen button (at the right end) for a video.
pub fn media_layout(content: Rect, fullscreen: bool) -> MediaLayout {
    let h = content.height();
    let cy = content.y0 + h / 2.0;
    let button = 28.0f32.min(h);
    let play = Rect::new(
        content.x0 + 6.0,
        cy - button / 2.0,
        content.x0 + 6.0 + button,
        cy + button / 2.0,
    );
    let fs = fullscreen.then(|| {
        Rect::new(
            content.x1 - 6.0 - button,
            cy - button / 2.0,
            content.x1 - 6.0,
            cy + button / 2.0,
        )
    });
    let right = fs.map_or(content.x1, |r| r.x0);
    let mute = Rect::new(
        right - 6.0 - button,
        cy - button / 2.0,
        right - 6.0,
        cy + button / 2.0,
    );
    let time_w = 84.0f32.min((mute.x0 - play.x1 - 8.0).max(0.0));
    let time = Rect::new(
        play.x1 + 6.0,
        content.y0,
        play.x1 + 6.0 + time_w,
        content.y1,
    );
    let seek = Rect::new(
        time.x1 + 4.0,
        cy - 8.0,
        (mute.x0 - 8.0).max(time.x1 + 4.0),
        cy + 8.0,
    );
    MediaLayout {
        play,
        time,
        seek,
        mute,
        fullscreen: fs,
    }
}

/// The control bar of a `<video controls>` whose content box is
/// `content`: [`MEDIA_HEIGHT`] tall at the bottom (all of a smaller box).
pub fn video_bar(content: Rect) -> Rect {
    Rect::new(
        content.x0,
        (content.y1 - MEDIA_HEIGHT).max(content.y0),
        content.x1,
        content.y1,
    )
}

fn part_in(l: &MediaLayout, x: f32, y: f32) -> Option<MediaPart> {
    let inside = |r: Rect| x >= r.x0 && x <= r.x1 && y >= r.y0 - 6.0 && y <= r.y1 + 6.0;
    if inside(l.play) {
        Some(MediaPart::PlayPause)
    } else if inside(l.mute) {
        Some(MediaPart::Mute)
    } else if l.fullscreen.is_some_and(inside) {
        Some(MediaPart::Fullscreen)
    } else if inside(l.seek) && l.seek.width() > 0.0 {
        Some(MediaPart::Seek(f64::from(
            ((x - l.seek.x0) / l.seek.width()).clamp(0.0, 1.0),
        )))
    } else {
        None
    }
}

/// The part of `<audio controls>` at (`x`, `y`) relative to the content
/// box of size `w` × `h`.
pub fn media_part_at(w: f32, h: f32, x: f32, y: f32) -> Option<MediaPart> {
    part_in(&media_layout(Rect::new(0.0, 0.0, w, h), false), x, y)
}

/// The part of `<video controls>` at (`x`, `y`) relative to the content
/// box of size `w` × `h`: a control in the bar, nothing (the bar between
/// controls), or the video.
pub fn video_part_at(w: f32, h: f32, x: f32, y: f32) -> Option<MediaPart> {
    let bar = video_bar(Rect::new(0.0, 0.0, w, h));
    if y < bar.y0 {
        return (x >= 0.0 && x <= w && y >= 0.0).then_some(MediaPart::Video);
    }
    part_in(&media_layout(bar, true), x, y)
}

/// `m:ss` (or `h:mm:ss`) for a time in seconds; `--:--` when unknown.
pub fn media_time(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "--:--".into();
    }
    let s = seconds.floor() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// Whether the controls of a `<video controls>` show: while paused,
/// hovered, focused from the keyboard, or shortly after the pointer left
/// ([`PaintState::media_linger`]).
pub fn video_controls_shown(dom: &Dom, el: NodeId, state: &PaintState) -> bool {
    let paused = dom
        .control_state(el)
        .and_then(|s| s.media)
        .is_none_or(|m| m.paused);
    paused
        || (state.focused == Some(el) && state.focus_visible)
        || state.hovered == Some(el)
        || state.media_linger == Some(el)
}

/// The background of a line of cue text over a video.
pub const CAPTION_BACKGROUND: Color = Color::rgba(0, 0, 0, 204);

/// The cue text a `<video>` shows (its active subtitles and captions,
/// [`rustomium_dom::forms::ControlState::captions`]): white lines centred
/// at the bottom of the content box, above the control bar when it shows,
/// each on a dark translucent box, wrapped to 90% of the width and clipped
/// to the content box. Cue positioning settings are not applied yet.
fn paint_captions(
    dom: &Dom,
    el: NodeId,
    content: Rect,
    state: &PaintState,
    fonts: &mut FontContext,
    list: &mut DisplayList,
) {
    let Some(captions) = dom
        .control_state(el)
        .map(|s| &s.captions)
        .filter(|c| !c.is_empty())
    else {
        return;
    };
    if content.width() < 8.0 || content.height() < 8.0 {
        return;
    }
    // About 5% of the video's height, as browsers do.
    let size = (content.height() * 0.05).clamp(12.0, 48.0);
    let style = TextStyle::ui(size);
    let m = fonts.metrics(&style);
    let (ascent, descent) = (m.ascent.ceil(), m.descent.ceil());
    let pad = (size * 0.25).round();
    let line_h = ascent + descent + pad / 2.0;
    let max_w = content.width() * 0.9 - 2.0 * pad;
    // Greedy word wrapping.
    let mut lines: Vec<ShapedText> = Vec::new();
    for text in captions {
        let mut current = String::new();
        for word in text.split_whitespace() {
            let candidate = if current.is_empty() {
                word.to_owned()
            } else {
                format!("{current} {word}")
            };
            if !current.is_empty() && fonts.shape(&candidate, &style).width > max_w {
                lines.push(fonts.shape(&current, &style));
                current = word.to_owned();
            } else {
                current = candidate;
            }
        }
        if !current.is_empty() {
            lines.push(fonts.shape_truncated(&current, &style, max_w.max(1.0)));
        }
    }
    let bottom = if dom.has_attribute(el, "controls") && video_controls_shown(dom, el, state) {
        video_bar(content).y0
    } else {
        content.y1
    };
    let mut y = bottom - (size * 0.5).round() - line_h * lines.len() as f32;
    let cx = content.center().x;
    list.push_clip(Shape::Rect(content));
    for shaped in &lines {
        let w = shaped.width;
        let x = (cx - w / 2.0).round();
        list.fill_rect(
            Rect::new(x - pad, y, x + w + pad, y + line_h),
            CAPTION_BACKGROUND,
        );
        list.text(shaped, Point::new(x, y + pad / 4.0 + ascent), Color::WHITE);
        y += line_h;
    }
    list.pop();
}

#[allow(clippy::too_many_arguments)]
fn paint_media_controls(
    dom: &Dom,
    el: NodeId,
    style: &ComputedValues,
    content: Rect,
    pal: &Palette,
    state: &PaintState,
    fonts: &mut FontContext,
    list: &mut DisplayList,
) {
    let ui = dom
        .control_state(el)
        .and_then(|s| s.media)
        .unwrap_or(rustomium_dom::forms::MediaUi {
            paused: true,
            duration: f64::NAN,
            volume: 1.0,
            ..Default::default()
        });
    let focused = state.focused == Some(el);
    let video = dom.is_html_element(el, "video");
    let (content, text, pal) = if video {
        if !video_controls_shown(dom, el, state) {
            return;
        }
        // A translucent dark bar with light controls over the video.
        let bar = video_bar(content);
        list.fill_rect(bar, Color::rgba(0, 0, 0, 140));
        let pal = Palette {
            border: Color::rgb(0xc8, 0xc8, 0xc8),
            ..*pal
        };
        (bar, Color::WHITE, pal)
    } else {
        let bar = Shape::RoundedRect(
            content,
            CornerRadii::uniform(content.height().min(40.0) / 2.0),
        );
        list.fill(bar, pal.track);
        (content, color(style.color), *pal)
    };
    let pal = &pal;
    if focused && (!video || state.focus_visible) {
        let ring = if video {
            Shape::Rect(content.inflate(-1.0, -1.0))
        } else {
            Shape::RoundedRect(
                content,
                CornerRadii::uniform(content.height().min(40.0) / 2.0),
            )
        };
        list.stroke(ring, pal.accent, StrokeStyle::new(2.0));
    }
    let MediaLayout {
        play,
        time,
        seek,
        mute,
        fullscreen,
    } = media_layout(content, video);
    let fg = if ui.error { text.with_alpha(0.4) } else { text };
    // Play (a triangle) or pause (two bars).
    let c = play.center();
    let r = play.width().min(play.height()) / 2.0;
    if ui.paused {
        let mut path = Path::new();
        path.move_to(c.x - r * 0.35, c.y - r * 0.5);
        path.line_to(c.x + r * 0.55, c.y);
        path.line_to(c.x - r * 0.35, c.y + r * 0.5);
        path.close();
        list.fill(Shape::Path(path), fg);
    } else {
        for dx in [-0.3f32, 0.3] {
            let x = c.x + dx * r;
            list.fill_rect(
                Rect::new(x - r * 0.12, c.y - r * 0.45, x + r * 0.12, c.y + r * 0.45),
                fg,
            );
        }
    }
    // "0:12 / 1:05".
    let f = font_info(style, fonts);
    let label = format!(
        "{} / {}",
        media_time(ui.current_time),
        media_time(ui.duration)
    );
    let shaped = fonts.shape_truncated(&label, &f.style, time.width().max(1.0));
    let y = time.y0 + (time.height() - (f.ascent + f.descent)) / 2.0 + f.ascent;
    list.push_clip(Shape::Rect(time));
    list.text(&shaped, Point::new(time.x0, y), fg);
    list.pop();
    // The seek bar: buffered, then played.
    if seek.width() > 4.0 {
        let cy = seek.center().y;
        let track = Rect::new(seek.x0, cy - 2.0, seek.x1, cy + 2.0);
        let rad = CornerRadii::uniform(2.0);
        list.fill(Shape::RoundedRect(track, rad), pal.border.with_alpha(0.35));
        if ui.duration.is_finite() && ui.duration > 0.0 {
            let frac = |t: f64| (t / ui.duration).clamp(0.0, 1.0) as f32;
            let b = Rect::new(
                track.x0,
                track.y0,
                track.x0 + track.width() * frac(ui.buffered_end),
                track.y1,
            );
            list.fill(Shape::RoundedRect(b, rad), pal.border.with_alpha(0.6));
            let px = track.x0 + track.width() * frac(ui.current_time);
            let p = Rect::new(track.x0, track.y0, px, track.y1);
            list.fill(Shape::RoundedRect(p, rad), pal.accent);
            list.fill(
                Shape::Ellipse(Rect::new(px - 5.0, cy - 5.0, px + 5.0, cy + 5.0)),
                pal.accent,
            );
        }
    }
    // The speaker, crossed when muted.
    let mc = mute.center();
    let s = mute.width().min(mute.height()) / 20.0;
    let pt = |x: f32, y: f32| (mc.x + (x - 10.0) * s, mc.y + (y - 10.0) * s);
    let mut body = Path::new();
    for (i, (x, y)) in [
        (4.0, 8.0),
        (7.0, 8.0),
        (10.5, 5.0),
        (10.5, 15.0),
        (7.0, 12.0),
        (4.0, 12.0),
    ]
    .into_iter()
    .enumerate()
    {
        let (x, y) = pt(x, y);
        if i == 0 {
            body.move_to(x, y);
        } else {
            body.line_to(x, y);
        }
    }
    body.close();
    list.fill(Shape::Path(body), fg);
    let mut marks = Path::new();
    if ui.muted || ui.volume == 0.0 {
        for ((x0, y0), (x1, y1)) in [((12.5, 7.5), (16.5, 12.5)), ((16.5, 7.5), (12.5, 12.5))] {
            let (a, b) = pt(x0, y0);
            let (c2, d) = pt(x1, y1);
            marks.move_to(a, b);
            marks.line_to(c2, d);
        }
    } else {
        let (a, b) = pt(13.0, 7.5);
        let (c2, d) = pt(13.0, 12.5);
        marks.move_to(a, b);
        marks.quad_to(c2 + 2.5 * s, (b + d) / 2.0, c2, d);
    }
    list.stroke(Shape::Path(marks), fg, StrokeStyle::round(1.5 * s.max(0.5)));
    // Fullscreen: four corner brackets (pointing inwards in fullscreen).
    if let Some(r) = fullscreen {
        let inside = dom.fullscreen_element() == Some(el);
        let c = r.center();
        let a = r.width().min(r.height()) * 0.3;
        let k = a * 0.55;
        let mut p = Path::new();
        for (sx, sy) in [(-1.0f32, -1.0f32), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
            let (cx, cy) = (c.x + sx * a, c.y + sy * a);
            // Out: the bracket's arms run from the corner towards the
            // centre; in: from a point inside, away from the centre.
            let d = if inside { 1.0 } else { -1.0 };
            let (bx, by) = if inside {
                (cx - sx * k, cy - sy * k)
            } else {
                (cx, cy)
            };
            p.move_to(bx + d * sx * k, by);
            p.line_to(bx, by);
            p.line_to(bx, by + d * sy * k);
        }
        list.stroke(Shape::Path(p), fg, StrokeStyle::round(2.0));
    }
}

// ------------------------------------------------------------ text layout

/// The text shown by a text field (password values are masked).
pub fn display_text(widget: Widget, value: &str) -> String {
    if widget == Widget::TextField(InputType::Password) {
        "\u{2022}".repeat(value.chars().count())
    } else {
        value.to_owned()
    }
}

/// Maps a value byte offset to the display text (masking).
fn to_display(widget: Widget, value: &str, offset: usize) -> usize {
    if widget == Widget::TextField(InputType::Password) {
        value[..offset.min(value.len())].chars().count() * '\u{2022}'.len_utf8()
    } else {
        offset
    }
}

/// Maps a display byte offset back to the value.
fn from_display(widget: Widget, value: &str, offset: usize) -> usize {
    if widget == Widget::TextField(InputType::Password) {
        let n = offset / '\u{2022}'.len_utf8();
        value.char_indices().nth(n).map_or(value.len(), |(i, _)| i)
    } else {
        offset.min(value.len())
    }
}

/// One laid-out line of a text control.
#[derive(Debug, Clone)]
pub struct TextLine {
    /// Byte range in the display text.
    pub range: std::ops::Range<usize>,
    /// The shaped visible content.
    pub shaped: ShapedText,
    /// Top of the line relative to the text origin.
    pub y: f32,
    /// The line ends with a soft wrap (justification applies).
    pub soft: bool,
}

/// The text of a text control laid out in its content box.
#[derive(Debug, Clone)]
pub struct TextLayout {
    /// The widget.
    pub widget: Widget,
    /// The control's value.
    pub value: String,
    /// The displayed text (masked for passwords).
    pub display: String,
    /// Lines (one for text fields).
    pub lines: Vec<TextLine>,
    /// Font information.
    pub font: FontInfo,
    /// Horizontal offset of line starts (text alignment) in content
    /// coordinates, before scrolling.
    pub align_x: f32,
    /// Width available for text.
    pub width: f32,
    /// Height available.
    pub height: f32,
    /// The scroll offset applied.
    pub scroll: (f32, f32),
}

impl TextLayout {
    fn line_index_of(&self, display_offset: usize) -> usize {
        let mut idx = 0;
        for (i, l) in self.lines.iter().enumerate() {
            if l.range.start <= display_offset {
                idx = i;
            }
        }
        idx
    }

    /// The caret position (content coordinates: x, top y, height) for a
    /// value offset.
    pub fn caret_rect(&self, offset: usize) -> (f32, f32, f32) {
        let d = to_display(self.widget, &self.value, offset);
        let i = self.line_index_of(d);
        let l = &self.lines[i];
        let within = d.saturating_sub(l.range.start).min(l.shaped.text_len);
        let x = self.align_x + self.line_align(l) + l.shaped.caret_x(within) - self.scroll.0;
        (
            x,
            l.y - self.scroll.1 + self.top_offset(),
            self.font.line_height,
        )
    }

    fn line_align(&self, l: &TextLine) -> f32 {
        if self.widget == Widget::TextArea {
            return 0.0;
        }
        let _ = l;
        0.0
    }

    /// Vertical offset centring single-line text in the content box.
    fn top_offset(&self) -> f32 {
        if self.widget == Widget::TextArea {
            0.0
        } else {
            ((self.height - self.font.line_height) / 2.0).max(0.0)
        }
    }

    /// The value offset nearest to a content-coordinate point.
    pub fn offset_at(&self, x: f32, y: f32) -> usize {
        let y = y + self.scroll.1 - self.top_offset();
        let mut i = 0;
        for (k, l) in self.lines.iter().enumerate() {
            if y >= l.y {
                i = k;
            }
        }
        let l = &self.lines[i];
        let lx = x + self.scroll.0 - self.align_x;
        let within = l.shaped.hit_test(lx).min(l.shaped.text_len);
        from_display(self.widget, &self.value, l.range.start + within)
    }

    /// The offset one line up / down from `offset` keeping the x position
    /// (`None` at the first / last line).
    pub fn vertical_move(&self, offset: usize, down: bool) -> Option<usize> {
        let d = to_display(self.widget, &self.value, offset);
        let i = self.line_index_of(d);
        let j = if down { i + 1 } else { i.checked_sub(1)? };
        let target = self.lines.get(j)?;
        let (x, _, _) = self.caret_rect(offset);
        let lx = x + self.scroll.0 - self.align_x;
        let within = target.shaped.hit_test(lx).min(target.shaped.text_len);
        Some(from_display(
            self.widget,
            &self.value,
            target.range.start + within,
        ))
    }

    /// Total content size of the text (for scrolling).
    pub fn content_size(&self) -> (f32, f32) {
        let w = self
            .lines
            .iter()
            .map(|l| l.shaped.width)
            .fold(0.0f32, f32::max);
        (w + 2.0, self.lines.len() as f32 * self.font.line_height)
    }
}

/// Lays out the text of a text control whose content box is
/// `width` × `height`.
pub fn text_layout(
    dom: &Dom,
    el: NodeId,
    widget: Widget,
    style: &ComputedValues,
    width: f32,
    height: f32,
    fonts: &mut FontContext,
) -> TextLayout {
    let font = font_info(style, fonts);
    let value = value::raw_value(dom, el);
    let display = display_text(widget, &value);
    let mut lines = Vec::new();
    let text_width = if widget == Widget::TextField(InputType::Number) {
        (width - SPIN_WIDTH).max(0.0)
    } else {
        width
    };
    if widget == Widget::TextArea {
        // A scroll bar takes space only with `overflow-y: scroll`; otherwise
        // it is drawn over the text when the text overflows.
        let gutter = if style.overflow_y == rustomium_style::computed::Overflow::Scroll {
            SCROLLBAR_WIDTH
        } else {
            0.0
        };
        let wrap_width = (width - gutter).max(1.0);
        let broken = fonts.break_lines(&display, &font.style, wrap_width);
        for (i, l) in broken.into_iter().enumerate() {
            lines.push(TextLine {
                range: l.range,
                shaped: l.shaped,
                y: i as f32 * font.line_height,
                soft: !l.hard_break,
            });
        }
        if display.ends_with('\n') {
            let n = lines.len();
            lines.push(TextLine {
                range: display.len()..display.len(),
                shaped: fonts.shape("", &font.style),
                y: n as f32 * font.line_height,
                soft: false,
            });
        }
    } else {
        lines.push(TextLine {
            range: 0..display.len(),
            shaped: fonts.shape(&display, &font.style),
            y: 0.0,
            soft: false,
        });
    }
    let mut align_x = 0.0;
    if widget != Widget::TextArea
        && let Some(l) = lines.first()
    {
        let free = text_width - l.shaped.width;
        if free > 0.0 {
            align_x = match style.text_align {
                TextAlign::Center => free / 2.0,
                TextAlign::Right => free,
                TextAlign::End if style.direction == rustomium_style::computed::Direction::Ltr => {
                    free
                }
                _ => 0.0,
            };
        }
    }
    let scroll = dom.control_state(el).map_or((0.0, 0.0), |s| s.scroll);
    let mut layout = TextLayout {
        widget,
        value,
        display,
        lines,
        font,
        align_x,
        width: text_width,
        height,
        scroll: (0.0, 0.0),
    };
    let (cw, ch) = layout.content_size();
    layout.scroll = (
        scroll.0.clamp(0.0, (cw - text_width).max(0.0)),
        scroll.1.clamp(0.0, (ch - height).max(0.0)),
    );
    layout
}

/// The scroll offset that keeps the caret of `el` visible, given its
/// current layout.
pub fn scroll_for_caret(layout: &TextLayout, sel: TextSelection) -> (f32, f32) {
    let (x, y, h) = layout.caret_rect(sel.focus());
    let (mut sx, mut sy) = layout.scroll;
    let margin = 1.0;
    if x < 0.0 {
        sx += x;
    } else if x > layout.width - margin {
        sx += x - (layout.width - margin);
    }
    if layout.widget == Widget::TextArea {
        if y < 0.0 {
            sy += y;
        } else if y + h > layout.height {
            sy += y + h - layout.height;
        }
    }
    let (cw, ch) = layout.content_size();
    (
        sx.clamp(0.0, (cw - layout.width).max(0.0)),
        sy.clamp(0.0, (ch - layout.height).max(0.0)),
    )
}

// ------------------------------------------------------------ range / list geometry

/// Diameter of the range thumb.
pub const THUMB: f32 = 16.0;

/// The fraction (0..=1) of a range input's value within its range.
pub fn range_fraction(dom: &Dom, el: NodeId) -> f32 {
    let info = value::step_info(dom, el);
    let (lo, hi) = (info.min.unwrap_or(0.0), info.max.unwrap_or(100.0));
    let v = parse_valid_float(&value::value(dom, el)).unwrap_or(lo);
    if hi <= lo {
        0.0
    } else {
        (((v - lo) / (hi - lo)) as f32).clamp(0.0, 1.0)
    }
}

/// The range value for a pointer at content x (`width` = content width).
pub fn range_value_at(dom: &Dom, el: NodeId, x: f32, width: f32) -> f64 {
    let info = value::step_info(dom, el);
    let (lo, hi) = (info.min.unwrap_or(0.0), info.max.unwrap_or(100.0));
    let span = (width - THUMB).max(1.0);
    let frac = f64::from(((x - THUMB / 2.0) / span).clamp(0.0, 1.0));
    info.clamp_to_step(lo + frac * (hi - lo))
}

/// The row of a list box at content y (scroll applied).
pub fn listbox_row_at(
    dom: &Dom,
    el: NodeId,
    style: &ComputedValues,
    y: f32,
    fonts: &mut FontContext,
) -> Option<Row> {
    let f = font_info(style, fonts);
    let scroll = dom.control_state(el).map_or(0.0, |s| s.scroll.1);
    let i = ((y + scroll) / f.line_height).floor();
    if i < 0.0 {
        return None;
    }
    select_rows(dom, el).into_iter().nth(i as usize)
}

// ------------------------------------------------------------ painting

/// Interaction state needed for painting.
#[derive(Debug, Clone, Copy, Default)]
pub struct PaintState {
    /// The focused element.
    pub focused: Option<NodeId>,
    /// Whether the focused element shows a focus ring.
    pub focus_visible: bool,
    /// Caret blink phase: visible.
    pub caret_on: bool,
    /// The element under the pointer.
    pub hovered: Option<NodeId>,
    /// The element being pressed.
    pub active: Option<NodeId>,
    /// The `select` whose drop-down is open.
    pub open_select: Option<NodeId>,
    /// The user prefers a dark colour scheme.
    pub prefers_dark: bool,
    /// The `<video controls>` whose control bar still shows after the
    /// pointer left it (hidden a little later while playing).
    pub media_linger: Option<NodeId>,
}

/// The colours of a control in a colour scheme.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    /// Accent (checked boxes, slider fill, selection).
    pub accent: Color,
    /// Mark on top of the accent (check mark).
    pub on_accent: Color,
    /// Control outlines.
    pub border: Color,
    /// Control background inside widgets (check box, track).
    pub field: Color,
    /// Track of sliders and bars.
    pub track: Color,
    /// Text selection background.
    pub selection: Color,
    /// Placeholder text.
    pub placeholder: Color,
    /// Whether this is the dark palette.
    pub dark: bool,
}

/// The palette for a control style.
pub fn palette(style: &ComputedValues, prefers_dark: bool) -> Palette {
    let pref = if prefers_dark {
        ColorScheme::Dark
    } else {
        ColorScheme::Light
    };
    let dark = style.color_scheme.used(pref) == ColorScheme::Dark;
    let accent = style.accent_color.map(color).unwrap_or(if dark {
        Color::rgb(0x99, 0xc8, 0xff)
    } else {
        Color::rgb(0x00, 0x75, 0xff)
    });
    let lum = |c: Color| 0.299 * f32::from(c.r) + 0.587 * f32::from(c.g) + 0.114 * f32::from(c.b);
    let on_accent = if lum(accent) > 160.0 {
        Color::rgb(0x10, 0x10, 0x10)
    } else {
        Color::WHITE
    };
    let text = color(style.color);
    if dark {
        Palette {
            accent,
            on_accent,
            border: Color::rgb(0x85, 0x85, 0x85),
            field: Color::rgb(0x3b, 0x3b, 0x3b),
            track: Color::rgb(0x4a, 0x4a, 0x4a),
            selection: Color::rgba(0x99, 0xc8, 0xff, 0x70),
            placeholder: text.with_alpha(0.55),
            dark,
        }
    } else {
        Palette {
            accent,
            on_accent,
            border: Color::rgb(0x76, 0x76, 0x76),
            field: Color::WHITE,
            track: Color::rgb(0xef, 0xef, 0xef),
            selection: Color::rgba(0x00, 0x75, 0xff, 0x45),
            placeholder: text.with_alpha(0.55),
            dark,
        }
    }
}

/// Converts a computed colour.
pub fn color(c: Rgba) -> Color {
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    Color::rgba(ch(c.r), ch(c.g), ch(c.b), ch(c.a))
}

fn dim(c: Color, disabled: bool) -> Color {
    if disabled { c.with_alpha(0.45) } else { c }
}

/// Paints `el`'s widget into `content` (border box `border_box`).
/// Returns `false` if `el` is not a widget.
#[allow(clippy::too_many_arguments)]
pub fn paint(
    dom: &Dom,
    el: NodeId,
    style: &ComputedValues,
    border_box: Rect,
    content: Rect,
    state: &PaintState,
    fonts: &mut FontContext,
    list: &mut DisplayList,
) -> bool {
    if dom.is_html_element(el, "video") {
        paint_captions(dom, el, content, state, fonts, list);
    }
    let Some(widget) = widget_for(dom, el) else {
        return false;
    };
    let native = style.appearance != Appearance::None;
    let pal = palette(style, state.prefers_dark);
    let disabled = owner::is_disabled(dom, el);
    let focused = state.focused == Some(el);
    let text_color = color(style.color);
    let _ = border_box;
    match widget {
        Widget::TextField(_) | Widget::TextArea => {
            paint_text(dom, el, widget, style, content, state, &pal, fonts, list);
        }
        Widget::InputButton => {
            let f = font_info(style, fonts);
            let label = button_label(dom, el);
            let shaped = fonts.shape(&label, &f.style);
            let x = content.x0 + ((content.width() - shaped.width) / 2.0).max(0.0);
            let y = content.y0 + (content.height() - (f.ascent + f.descent)) / 2.0 + f.ascent;
            list.push_clip(Shape::Rect(border_box));
            list.text(&shaped, Point::new(x, y), text_color);
            list.pop();
        }
        Widget::Checkbox if native => {
            paint_checkbox(
                dom,
                el,
                content,
                &pal,
                disabled,
                state.hovered == Some(el),
                list,
            );
        }
        Widget::Radio if native => {
            paint_radio(
                dom,
                el,
                content,
                &pal,
                disabled,
                state.hovered == Some(el),
                list,
            );
        }
        Widget::Checkbox | Widget::Radio => {}
        Widget::Select => {
            let f = font_info(style, fonts);
            let label = value::selected_options(dom, el)
                .first()
                .map(|&o| value::option_label(dom, o))
                .unwrap_or_default();
            let text_w = if native {
                (content.width() - ARROW_WIDTH).max(0.0)
            } else {
                content.width()
            };
            let shaped = fonts.shape_truncated(&label, &f.style, text_w.max(1.0));
            let y = content.y0 + (content.height() - (f.ascent + f.descent)) / 2.0 + f.ascent;
            list.push_clip(Shape::Rect(Rect::new(
                content.x0,
                border_box.y0,
                content.x0 + text_w,
                border_box.y1,
            )));
            list.text(&shaped, Point::new(content.x0, y), text_color);
            list.pop();
            if native {
                let cx = content.x1 - ARROW_WIDTH / 2.0;
                let cy = content.y0 + content.height() / 2.0;
                chevron(list, cx, cy, 3.5, dim(text_color, disabled));
            }
        }
        Widget::ListBox => {
            paint_listbox(dom, el, style, content, focused, &pal, fonts, list);
        }
        Widget::Range if native => {
            let frac = range_fraction(dom, el);
            let cy = content.y0 + content.height() / 2.0;
            let x0 = content.x0 + THUMB / 2.0;
            let x1 = content.x1 - THUMB / 2.0;
            let tx = x0 + frac * (x1 - x0).max(0.0);
            let track = Rect::new(content.x0 + 1.0, cy - 2.5, content.x1 - 1.0, cy + 2.5);
            list.fill(
                Shape::RoundedRect(track, CornerRadii::uniform(2.5)),
                dim(pal.track, disabled),
            );
            list.stroke(
                Shape::RoundedRect(track, CornerRadii::uniform(2.5)),
                dim(pal.border.with_alpha(0.6), disabled),
                StrokeStyle::new(1.0),
            );
            let filled = Rect::new(track.x0, track.y0, tx, track.y1);
            list.fill(
                Shape::RoundedRect(filled, CornerRadii::uniform(2.5)),
                dim(pal.accent, disabled),
            );
            let thumb = Rect::new(
                tx - THUMB / 2.0,
                cy - THUMB / 2.0,
                tx + THUMB / 2.0,
                cy + THUMB / 2.0,
            );
            list.fill(Shape::Ellipse(thumb), dim(pal.accent, disabled));
            if state.active == Some(el) || state.hovered == Some(el) {
                list.stroke(
                    Shape::Ellipse(thumb.inflate(1.0, 1.0)),
                    pal.accent.with_alpha(0.35),
                    StrokeStyle::new(2.0),
                );
            }
        }
        Widget::Color if native => {
            let v = value::value(dom, el);
            let c = parse_hex(&v).unwrap_or(Color::BLACK);
            let r = content;
            list.fill_rect(r, dim(c, disabled));
            list.stroke(
                Shape::Rect(Rect::new(r.x0 + 0.5, r.y0 + 0.5, r.x1 - 0.5, r.y1 - 0.5)),
                pal.border,
                StrokeStyle::new(1.0),
            );
        }
        Widget::File => {
            let f = font_info(style, fonts);
            let (choose, label) = file_labels(dom, el);
            let a = fonts.shape(choose, &f.style);
            let b = fonts.shape(&label, &f.style);
            let bw = a.width + 12.0;
            let btn = Rect::new(content.x0, content.y0, content.x0 + bw, content.y1);
            // The UA stylesheet gives file inputs `appearance: none`; the
            // button is still drawn.
            {
                let face = if pal.dark {
                    Color::rgb(0x6b, 0x6b, 0x6b)
                } else {
                    Color::rgb(0xef, 0xef, 0xef)
                };
                list.fill(Shape::RoundedRect(btn, CornerRadii::uniform(2.0)), face);
                list.stroke(
                    Shape::RoundedRect(
                        Rect::new(btn.x0 + 0.5, btn.y0 + 0.5, btn.x1 - 0.5, btn.y1 - 0.5),
                        CornerRadii::uniform(2.0),
                    ),
                    pal.border,
                    StrokeStyle::new(1.0),
                );
            }
            let y = content.y0 + (content.height() - (f.ascent + f.descent)) / 2.0 + f.ascent;
            list.text(
                &a,
                Point::new(content.x0 + 6.0, y),
                dim(text_color, disabled),
            );
            // The label is clipped to the control.
            list.push_clip(Shape::Rect(Rect::new(
                btn.x1,
                content.y0 - f.ascent,
                content.x1.max(btn.x1),
                content.y1 + f.descent,
            )));
            list.text(&b, Point::new(btn.x1 + 6.0, y), dim(text_color, disabled));
            list.pop();
        }
        Widget::Progress if native => {
            let r = content;
            let rad = CornerRadii::uniform((r.height() / 2.0).min(4.0));
            list.fill(Shape::RoundedRect(r, rad), pal.track);
            list.stroke(
                Shape::RoundedRect(
                    Rect::new(r.x0 + 0.5, r.y0 + 0.5, r.x1 - 0.5, r.y1 - 0.5),
                    rad,
                ),
                pal.border.with_alpha(0.5),
                StrokeStyle::new(1.0),
            );
            let fill = match progress_position(dom, el) {
                Some(p) => Rect::new(r.x0, r.y0, r.x0 + r.width() * p, r.y1),
                // Indeterminate: a static segment.
                None => Rect::new(r.x0 + r.width() * 0.2, r.y0, r.x0 + r.width() * 0.55, r.y1),
            };
            if fill.width() > 0.0 {
                list.fill(Shape::RoundedRect(fill, rad), pal.accent);
            }
        }
        Widget::Meter if native => {
            let r = content;
            let rad = CornerRadii::uniform((r.height() / 2.0).min(4.0));
            list.fill(Shape::RoundedRect(r, rad), pal.track);
            list.stroke(
                Shape::RoundedRect(
                    Rect::new(r.x0 + 0.5, r.y0 + 0.5, r.x1 - 0.5, r.y1 - 0.5),
                    rad,
                ),
                pal.border.with_alpha(0.5),
                StrokeStyle::new(1.0),
            );
            let m = meter_values(dom, el);
            let frac = if m.max > m.min {
                ((m.value - m.min) / (m.max - m.min)) as f32
            } else {
                0.0
            };
            let fill = Rect::new(r.x0, r.y0, r.x0 + r.width() * frac.clamp(0.0, 1.0), r.y1);
            let c = match m.region() {
                MeterRegion::Optimum => Color::rgb(0x10, 0x7c, 0x10),
                MeterRegion::Suboptimum => Color::rgb(0xe8, 0xa3, 0x00),
                MeterRegion::EvenLessGood => Color::rgb(0xc4, 0x2b, 0x1c),
            };
            if fill.width() > 0.0 {
                list.fill(Shape::RoundedRect(fill, rad), c);
            }
        }
        Widget::MediaControls => {
            paint_media_controls(dom, el, style, content, &pal, state, fonts, list);
        }
        Widget::Range | Widget::Color | Widget::Progress | Widget::Meter => {}
    }
    true
}

/// The button text and the label of a file input: "No file chosen", the
/// file name, or "N files".
pub fn file_labels(dom: &Dom, el: NodeId) -> (&'static str, String) {
    let directory = dom.has_attribute(el, "webkitdirectory");
    let multiple = dom.has_attribute(el, "multiple");
    let choose = match (directory, multiple) {
        (true, _) => "Choose Folder",
        (false, true) => "Choose Files",
        (false, false) => "Choose File",
    };
    let files = value::files(dom, el);
    let label = match files {
        [] if directory => "No folder chosen".to_owned(),
        [] => "No file chosen".to_owned(),
        [f] => f.name.clone(),
        many => format!("{} files", many.len()),
    };
    (choose, label)
}

fn parse_hex(v: &str) -> Option<Color> {
    let h = v.strip_prefix('#')?;
    if h.len() != 6 {
        return None;
    }
    let n = u32::from_str_radix(h, 16).ok()?;
    Some(Color::hex(n))
}

fn chevron(list: &mut DisplayList, cx: f32, cy: f32, s: f32, c: Color) {
    let mut p = Path::new();
    p.move_to(cx - s, cy - s / 2.0);
    p.line_to(cx, cy + s / 2.0);
    p.line_to(cx + s, cy - s / 2.0);
    let mut st = StrokeStyle::new(1.5);
    st.cap = LineCap::Round;
    list.stroke(Shape::Path(p), c, st);
}

fn paint_checkbox(
    dom: &Dom,
    el: NodeId,
    r: Rect,
    pal: &Palette,
    disabled: bool,
    hovered: bool,
    list: &mut DisplayList,
) {
    let on = value::checked(dom, el);
    let mixed = value::indeterminate(dom, el);
    let rad = CornerRadii::uniform(2.5);
    let inner = Rect::new(r.x0 + 0.5, r.y0 + 0.5, r.x1 - 0.5, r.y1 - 0.5);
    if on || mixed {
        list.fill(Shape::RoundedRect(r, rad), dim(pal.accent, disabled));
        let mut st = StrokeStyle::new(r.width() * 0.14 + 0.2);
        st.cap = LineCap::Round;
        let mut p = Path::new();
        let (w, h) = (r.width(), r.height());
        if mixed {
            p.move_to(r.x0 + w * 0.25, r.y0 + h * 0.5);
            p.line_to(r.x0 + w * 0.75, r.y0 + h * 0.5);
        } else {
            p.move_to(r.x0 + w * 0.22, r.y0 + h * 0.52);
            p.line_to(r.x0 + w * 0.42, r.y0 + h * 0.72);
            p.line_to(r.x0 + w * 0.78, r.y0 + h * 0.30);
        }
        list.stroke(Shape::Path(p), dim(pal.on_accent, disabled), st);
    } else {
        list.fill(Shape::RoundedRect(r, rad), dim(pal.field, disabled));
        let b = if hovered && !disabled {
            if pal.dark {
                Color::rgb(0xb0, 0xb0, 0xb0)
            } else {
                Color::rgb(0x4f, 0x4f, 0x4f)
            }
        } else {
            pal.border
        };
        list.stroke(
            Shape::RoundedRect(inner, rad),
            dim(b, disabled),
            StrokeStyle::new(1.0),
        );
    }
}

fn paint_radio(
    dom: &Dom,
    el: NodeId,
    r: Rect,
    pal: &Palette,
    disabled: bool,
    hovered: bool,
    list: &mut DisplayList,
) {
    let on = value::checked(dom, el);
    let inner = Rect::new(r.x0 + 0.5, r.y0 + 0.5, r.x1 - 0.5, r.y1 - 0.5);
    list.fill(Shape::Ellipse(r), dim(pal.field, disabled));
    if on {
        list.stroke(
            Shape::Ellipse(Rect::new(r.x0 + 1.0, r.y0 + 1.0, r.x1 - 1.0, r.y1 - 1.0)),
            dim(pal.accent, disabled),
            StrokeStyle::new(2.0),
        );
        let d = r.width() * 0.27;
        let c = r.center();
        list.fill(
            Shape::Ellipse(Rect::new(c.x - d, c.y - d, c.x + d, c.y + d)),
            dim(pal.accent, disabled),
        );
    } else {
        let b = if hovered && !disabled {
            if pal.dark {
                Color::rgb(0xb0, 0xb0, 0xb0)
            } else {
                Color::rgb(0x4f, 0x4f, 0x4f)
            }
        } else {
            pal.border
        };
        list.stroke(
            Shape::Ellipse(inner),
            dim(b, disabled),
            StrokeStyle::new(1.0),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_text(
    dom: &Dom,
    el: NodeId,
    widget: Widget,
    style: &ComputedValues,
    content: Rect,
    state: &PaintState,
    pal: &Palette,
    fonts: &mut FontContext,
    list: &mut DisplayList,
) {
    let layout = text_layout(
        dom,
        el,
        widget,
        style,
        content.width(),
        content.height(),
        fonts,
    );
    let focused = state.focused == Some(el);
    let text_color = color(style.color);
    let clip = Rect::new(
        content.x0,
        content.y0,
        content.x0 + layout.width.max(0.0),
        content.y1,
    );
    list.push_clip(Shape::Rect(clip));
    let top = layout.top_offset();
    if layout.value.is_empty() {
        let applies = match widget {
            Widget::TextField(t) => t.placeholder_applies(),
            _ => true,
        };
        if applies && let Some(p) = dom.get_attribute(el, "placeholder") {
            let p: String = p.chars().filter(|&c| c != '\r' && c != '\n').collect();
            let shaped = if widget == Widget::TextArea {
                fonts.shape(&p, &layout.font.style)
            } else {
                fonts.shape_truncated(&p, &layout.font.style, layout.width.max(1.0))
            };
            let y = content.y0
                + top
                + (layout.font.line_height - (layout.font.ascent + layout.font.descent)) / 2.0
                + layout.font.ascent;
            list.text(
                &shaped,
                Point::new(content.x0 + layout.align_x, y),
                pal.placeholder,
            );
        }
    }
    let sel = value::selection(dom, el);
    if focused && !sel.is_collapsed() {
        let ds = to_display(widget, &layout.value, sel.start);
        let de = to_display(widget, &layout.value, sel.end);
        for l in &layout.lines {
            let a = ds.max(l.range.start);
            let b = de.min(l.range.end);
            if a > b || (a == b && !(ds < l.range.start && de > l.range.start)) {
                continue;
            }
            let la = a - l.range.start;
            let lb = (b - l.range.start).min(l.shaped.text_len);
            let y0 = content.y0 + top + l.y - layout.scroll.1;
            let base_x = content.x0 + layout.align_x - layout.scroll.0;
            let mut spans = l.shaped.selection_spans(la.min(l.shaped.text_len)..lb);
            if b > l.range.start + l.shaped.text_len && widget == Widget::TextArea {
                // The line break itself is selected.
                let x = l.shaped.width;
                spans.push((x, x + 4.0));
            }
            for (x0, x1) in spans {
                list.fill_rect(
                    Rect::new(base_x + x0, y0, base_x + x1, y0 + layout.font.line_height),
                    pal.selection,
                );
            }
        }
    }
    for l in &layout.lines {
        let y = content.y0 + top + l.y - layout.scroll.1
            + (layout.font.line_height - (layout.font.ascent + layout.font.descent)) / 2.0
            + layout.font.ascent;
        if y + layout.font.descent < content.y0 || y - layout.font.ascent > content.y1 {
            continue;
        }
        let x = content.x0 + layout.align_x - layout.scroll.0;
        let last = std::ptr::eq(l, layout.lines.last().unwrap_or(l));
        if widget == Widget::TextArea && style.text_align == TextAlign::Justify && l.soft && !last {
            paint_justified(&layout, l, x, y, content.width(), text_color, fonts, list);
        } else {
            list.text(&l.shaped, Point::new(x, y), text_color);
        }
    }
    if focused && state.caret_on && sel.is_collapsed() && owner::is_mutable(dom, el) {
        let (x, y, h) = layout.caret_rect(sel.focus());
        let cx = (content.x0 + x).round() + 0.5;
        let caret = style.caret_color.map(color).unwrap_or(text_color);
        let y0 = content.y0 + y + 1.0;
        list.fill_rect(Rect::new(cx - 0.5, y0, cx + 0.5, y0 + h - 2.0), caret);
    }
    list.pop();
    if widget == Widget::TextField(InputType::Number) && style.appearance != Appearance::None {
        let x = content.x1 - SPIN_WIDTH / 2.0;
        let cy = content.y0 + content.height() / 2.0;
        let c = if state.hovered == Some(el) || focused {
            text_color.with_alpha(0.8)
        } else {
            text_color.with_alpha(0.35)
        };
        let mut up = Path::new();
        up.move_to(x - 3.5, cy - 2.0)
            .line_to(x, cy - 5.5)
            .line_to(x + 3.5, cy - 2.0)
            .close();
        let mut down = Path::new();
        down.move_to(x - 3.5, cy + 2.0)
            .line_to(x, cy + 5.5)
            .line_to(x + 3.5, cy + 2.0)
            .close();
        list.fill(Shape::Path(up), c);
        list.fill(Shape::Path(down), c);
    }
    if widget == Widget::TextArea {
        let (_, ch) = layout.content_size();
        if !matches!(
            style.overflow_y,
            rustomium_style::computed::Overflow::Hidden | rustomium_style::computed::Overflow::Clip
        ) {
            paint_scrollbar(list, content, layout.scroll.1, ch, pal);
        }
    }
}

/// Paints a soft-wrapped text-area line with `text-align: justify`: the
/// free space is shared by its word gaps.
#[allow(clippy::too_many_arguments)]
fn paint_justified(
    layout: &TextLayout,
    l: &TextLine,
    x: f32,
    y: f32,
    width: f32,
    color: Color,
    fonts: &mut FontContext,
    list: &mut DisplayList,
) {
    let text = &layout.display
        [l.range.start..(l.range.start + l.shaped.text_len).min(layout.display.len())];
    let words: Vec<&str> = text.split(' ').collect();
    let gaps = words.len().saturating_sub(1);
    if gaps == 0 {
        list.text(&l.shaped, Point::new(x, y), color);
        return;
    }
    let extra = ((width - l.shaped.width) / gaps as f32).max(0.0);
    let space = fonts.shape(" ", &layout.font.style).width;
    let mut pen = x;
    for w in words {
        let shaped = fonts.shape(w, &layout.font.style);
        list.text(&shaped, Point::new(pen, y), color);
        pen += shaped.width + space + extra;
    }
}

fn paint_scrollbar(list: &mut DisplayList, content: Rect, scroll: f32, total: f32, pal: &Palette) {
    let h = content.height();
    if total <= h + 0.5 || h <= 0.0 {
        return;
    }
    let track = Rect::new(
        content.x1 - SCROLLBAR_WIDTH + 3.0,
        content.y0 + 1.0,
        content.x1 - 3.0,
        content.y1 - 1.0,
    );
    let th = (h / total * track.height()).max(12.0).min(track.height());
    let ty = track.y0 + (scroll / (total - h)).clamp(0.0, 1.0) * (track.height() - th);
    let c = if pal.dark {
        Color::rgba(255, 255, 255, 90)
    } else {
        Color::rgba(0, 0, 0, 80)
    };
    list.fill(
        Shape::RoundedRect(
            Rect::new(track.x0, ty, track.x1, ty + th),
            CornerRadii::uniform(3.0),
        ),
        c,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_listbox(
    dom: &Dom,
    el: NodeId,
    style: &ComputedValues,
    content: Rect,
    focused: bool,
    pal: &Palette,
    fonts: &mut FontContext,
    list: &mut DisplayList,
) {
    let f = font_info(style, fonts);
    let rows = select_rows(dom, el);
    let scroll = dom.control_state(el).map_or(0.0, |s| s.scroll.1);
    let total = rows.len() as f32 * f.line_height;
    let scroll = scroll.clamp(0.0, (total - content.height()).max(0.0));
    let selected = value::selected_options(dom, el);
    let text_color = color(style.color);
    list.push_clip(Shape::Rect(content));
    paint_rows(
        list,
        &rows,
        &selected,
        None,
        dom,
        content.x0,
        content.y0 - scroll,
        content.width() - SCROLLBAR_WIDTH,
        &f,
        text_color,
        if focused {
            (pal.accent, pal.on_accent)
        } else if pal.dark {
            (Color::rgb(0x5a, 0x5a, 0x5a), text_color)
        } else {
            (Color::rgb(0xc8, 0xc8, 0xc8), text_color)
        },
        fonts,
        content.y0..content.y1,
    );
    list.pop();
    paint_scrollbar(list, content, scroll, total, pal);
}

#[allow(clippy::too_many_arguments)]
fn paint_rows(
    list: &mut DisplayList,
    rows: &[Row],
    selected: &[NodeId],
    highlighted: Option<usize>,
    dom: &Dom,
    x: f32,
    y0: f32,
    width: f32,
    f: &FontInfo,
    text_color: Color,
    (sel_bg, sel_fg): (Color, Color),
    fonts: &mut FontContext,
    visible: std::ops::Range<f32>,
) {
    let bold = f
        .style
        .clone()
        .with_weight(rustomium_text::FontWeight(700.0));
    for (i, r) in rows.iter().enumerate() {
        let top = y0 + i as f32 * f.line_height;
        if top + f.line_height < visible.start || top > visible.end {
            continue;
        }
        let is_sel = !r.group && selected.contains(&r.node);
        let is_hi = highlighted == Some(i);
        let row = Rect::new(x, top, x + width, top + f.line_height);
        let mut fg = text_color;
        if is_hi || is_sel {
            list.fill_rect(row, sel_bg);
            fg = sel_fg;
        }
        if !r.group && value::option_disabled(dom, r.node) {
            fg = fg.with_alpha(0.45);
        }
        let ts = if r.group { &bold } else { &f.style };
        let shaped = fonts.shape(&r.label, ts);
        let baseline = top + (f.line_height - (f.ascent + f.descent)) / 2.0 + f.ascent;
        let tx = x + 2.0 + if r.indent { GROUP_INDENT } else { 0.0 };
        list.text(&shaped, Point::new(tx, baseline), fg);
    }
}

/// Geometry of an open drop-down popup.
#[derive(Debug, Clone, PartialEq)]
pub struct Popup {
    /// The popup rectangle (document coordinates).
    pub rect: Rect,
    /// Row height.
    pub row_height: f32,
    /// The rows.
    pub rows: Vec<Row>,
    /// Vertical scroll of the rows.
    pub scroll: f32,
}

impl Popup {
    /// The row index at a document point, if inside.
    pub fn row_at(&self, x: f32, y: f32) -> Option<usize> {
        if !self.rect.contains(Point::new(x, y)) {
            return None;
        }
        let i = ((y - self.rect.y0 - 1.0 + self.scroll) / self.row_height).floor();
        (i >= 0.0 && (i as usize) < self.rows.len()).then_some(i as usize)
    }
}

/// Maximum number of rows shown in a drop-down popup.
pub const POPUP_MAX_ROWS: usize = 20;

/// Lays out the drop-down of `select` under (or above) its border box
/// `anchor`, within `viewport` (document coordinates).
pub fn popup_layout(
    dom: &Dom,
    select: NodeId,
    style: &ComputedValues,
    anchor: Rect,
    viewport: Rect,
    scroll: f32,
    fonts: &mut FontContext,
) -> Popup {
    let f = font_info(style, fonts);
    let rows = select_rows(dom, select);
    let row_h = f.line_height.max(18.0);
    let mut w: f32 = anchor.width();
    for r in &rows {
        let lw =
            fonts.shape(&r.label, &f.style).width + 8.0 + if r.indent { GROUP_INDENT } else { 0.0 };
        w = w.max(lw);
    }
    let shown = rows.len().clamp(1, POPUP_MAX_ROWS) as f32;
    let h = shown * row_h + 2.0;
    let below = viewport.y1 - anchor.y1;
    let y0 = if below >= h || below >= anchor.y0 - viewport.y0 {
        anchor.y1
    } else {
        (anchor.y0 - h).max(viewport.y0)
    };
    let x0 = anchor.x0.min((viewport.x1 - w).max(viewport.x0));
    let total = rows.len() as f32 * row_h;
    Popup {
        rect: Rect::new(x0, y0, x0 + w, y0 + h),
        row_height: row_h,
        scroll: scroll.clamp(0.0, (total - (h - 2.0)).max(0.0)),
        rows,
    }
}

/// Paints an open drop-down popup (`highlighted`: the row under the
/// pointer / keyboard cursor).
#[allow(clippy::too_many_arguments)]
pub fn paint_popup(
    dom: &Dom,
    select: NodeId,
    style: &ComputedValues,
    popup: &Popup,
    highlighted: Option<usize>,
    prefers_dark: bool,
    fonts: &mut FontContext,
    list: &mut DisplayList,
) {
    let pal = palette(style, prefers_dark);
    let mut f = font_info(style, fonts);
    f.line_height = popup.row_height;
    let r = popup.rect;
    let bg = if pal.dark {
        Color::rgb(0x2b, 0x2b, 0x2b)
    } else {
        Color::WHITE
    };
    let fg = if pal.dark {
        Color::rgb(0xe8, 0xe8, 0xe8)
    } else {
        Color::rgb(0x10, 0x10, 0x10)
    };
    list.box_shadow(rustomium_gfx::BoxShadow {
        rect: r,
        radii: CornerRadii::uniform(3.0),
        offset: rustomium_gfx::Vec2::new(0.0, 2.0),
        blur: 6.0,
        spread: 0.0,
        color: Color::rgba(0, 0, 0, 70),
        inset: false,
    });
    list.fill(Shape::RoundedRect(r, CornerRadii::uniform(3.0)), bg);
    list.stroke(
        Shape::RoundedRect(
            Rect::new(r.x0 + 0.5, r.y0 + 0.5, r.x1 - 0.5, r.y1 - 0.5),
            CornerRadii::uniform(3.0),
        ),
        pal.border.with_alpha(0.7),
        StrokeStyle::new(1.0),
    );
    let inner = Rect::new(r.x0 + 1.0, r.y0 + 1.0, r.x1 - 1.0, r.y1 - 1.0);
    list.push_clip(Shape::Rect(inner));
    let selected = value::selected_options(dom, select);
    paint_rows(
        list,
        &popup.rows,
        &selected,
        highlighted,
        dom,
        inner.x0 + 2.0,
        inner.y0 - popup.scroll,
        inner.width() - 4.0,
        &f,
        fg,
        (pal.accent, pal.on_accent),
        fonts,
        inner.y0..inner.y1,
    );
    list.pop();
}

/// Paints a validation message bubble pointing at `anchor` (the invalid
/// control's border box).
pub fn paint_validation_bubble(
    message: &str,
    anchor: Rect,
    prefers_dark: bool,
    fonts: &mut FontContext,
    list: &mut DisplayList,
) -> Rect {
    let ts = TextStyle::ui(13.0);
    let lines: Vec<ShapedText> = message.lines().map(|l| fonts.shape(l, &ts)).collect();
    let m = fonts.metrics(&ts);
    let lh = (m.ascent + m.descent + m.line_gap).ceil().max(16.0);
    let w = lines.iter().map(|l| l.width).fold(0.0f32, f32::max) + 34.0;
    let h = lines.len() as f32 * lh + 14.0;
    let x0 = anchor.x0;
    let y0 = anchor.y1 + 8.0;
    let r = Rect::new(x0, y0, x0 + w, y0 + h);
    let (bg, fg, border) = if prefers_dark {
        (
            Color::rgb(0x2b, 0x2b, 0x2b),
            Color::rgb(0xee, 0xee, 0xee),
            Color::rgb(0x70, 0x70, 0x70),
        )
    } else {
        (
            Color::WHITE,
            Color::rgb(0x20, 0x20, 0x20),
            Color::rgb(0xa0, 0xa0, 0xa0),
        )
    };
    list.box_shadow(rustomium_gfx::BoxShadow {
        rect: r,
        radii: CornerRadii::uniform(4.0),
        offset: rustomium_gfx::Vec2::new(0.0, 2.0),
        blur: 8.0,
        spread: 0.0,
        color: Color::rgba(0, 0, 0, 80),
        inset: false,
    });
    // Arrow.
    let mut p = Path::new();
    p.move_to(x0 + 14.0, y0 + 0.5)
        .line_to(x0 + 20.0, y0 - 6.0)
        .line_to(x0 + 26.0, y0 + 0.5)
        .close();
    list.fill(Shape::RoundedRect(r, CornerRadii::uniform(4.0)), bg);
    list.fill(Shape::Path(p.clone()), bg);
    list.stroke(
        Shape::RoundedRect(
            Rect::new(r.x0 + 0.5, r.y0 + 0.5, r.x1 - 0.5, r.y1 - 0.5),
            CornerRadii::uniform(4.0),
        ),
        border,
        StrokeStyle::new(1.0),
    );
    // Warning icon: an orange square with "!".
    let icon = Rect::new(
        x0 + 8.0,
        y0 + 7.0 + (lh - 14.0) / 2.0,
        x0 + 22.0,
        y0 + 21.0 + (lh - 14.0) / 2.0,
    );
    list.fill(
        Shape::RoundedRect(icon, CornerRadii::uniform(2.0)),
        Color::rgb(0xf2, 0x8c, 0x00),
    );
    let bang = fonts.shape(
        "!",
        &TextStyle::ui(11.0).with_weight(rustomium_text::FontWeight(700.0)),
    );
    list.text(
        &bang,
        Point::new(icon.center().x - bang.width / 2.0, icon.y1 - 3.0),
        Color::WHITE,
    );
    for (i, l) in lines.iter().enumerate() {
        let base = y0 + 7.0 + i as f32 * lh + (lh - (m.ascent + m.descent)) / 2.0 + m.ascent;
        list.text(l, Point::new(x0 + 28.0, base), fg);
    }
    r
}

/// The value / max of a `progress` (`None`: indeterminate).
pub fn progress_position(dom: &Dom, el: NodeId) -> Option<f32> {
    let v = dom
        .get_attribute(el, "value")
        .and_then(parse_float_lenient)?;
    let max = dom
        .get_attribute(el, "max")
        .and_then(parse_float_lenient)
        .filter(|&m| m > 0.0)
        .unwrap_or(1.0);
    Some((v.clamp(0.0, max) / max) as f32)
}

/// Which region a meter's value is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeterRegion {
    /// The optimum region.
    Optimum,
    /// Suboptimal.
    Suboptimum,
    /// Even less good.
    EvenLessGood,
}

/// The resolved numbers of a `meter` (HTML §4.10.14).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeterValues {
    /// Minimum.
    pub min: f64,
    /// Maximum.
    pub max: f64,
    /// Value.
    pub value: f64,
    /// Low boundary.
    pub low: f64,
    /// High boundary.
    pub high: f64,
    /// Optimum point.
    pub optimum: f64,
}

impl MeterValues {
    /// The region of the value.
    pub fn region(&self) -> MeterRegion {
        let in_low = self.value < self.low;
        let in_high = self.value > self.high;
        if self.optimum < self.low {
            if in_low {
                MeterRegion::Optimum
            } else if in_high {
                MeterRegion::EvenLessGood
            } else {
                MeterRegion::Suboptimum
            }
        } else if self.optimum > self.high {
            if in_high {
                MeterRegion::Optimum
            } else if in_low {
                MeterRegion::EvenLessGood
            } else {
                MeterRegion::Suboptimum
            }
        } else if in_low || in_high {
            MeterRegion::Suboptimum
        } else {
            MeterRegion::Optimum
        }
    }
}

/// The resolved numbers of a `meter`.
pub fn meter_values(dom: &Dom, el: NodeId) -> MeterValues {
    let get = |n: &str| dom.get_attribute(el, n).and_then(parse_float_lenient);
    let min = get("min").unwrap_or(0.0);
    let max = get("max").unwrap_or(1.0).max(min);
    let value = get("value").unwrap_or(0.0).clamp(min, max);
    let low = get("low").unwrap_or(min).clamp(min, max);
    let high = get("high").unwrap_or(max).clamp(low, max);
    let optimum = get("optimum").unwrap_or((min + max) / 2.0).clamp(min, max);
    MeterValues {
        min,
        max,
        value,
        low,
        high,
        optimum,
    }
}
