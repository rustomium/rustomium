//! The computed values that scripts read less, as CSS: flexbox and box
//! alignment, corners, tables, form controls, SVG, positions of images,
//! and the shorthands of boxes (CSSOM §9, "resolved values").

use rustomium_css_parser::{serialize_identifier, serialize_string};
use rustomium_style::background as bg;
use rustomium_style::computed::{
    AlignKeyword, Alignment, ComputedValues, Content, ContentItem, FlexBasis, LengthPercentage,
    ListStyleType, OverflowPosition, Rgba,
};
use rustomium_style::outline::OutlineStyle;
use rustomium_style::shape::{BasicShape, ShapeBox, ShapeRadius};
use rustomium_style::svg::{
    PaintFallback, PaintLayer, PaintOrder, SvgColor, SvgFillRule, SvgPaint,
};

use crate::engine::{color, keyword, length_percentage, num, px, size};

fn joined<T>(list: &[T], sep: &str, f: impl Fn(&T) -> String) -> String {
    list.iter().map(f).collect::<Vec<_>>().join(sep)
}

fn ident(v: &str) -> String {
    let mut out = String::new();
    serialize_identifier(v, &mut out);
    out
}

fn string(v: &str) -> String {
    let mut out = String::new();
    serialize_string(v, &mut out);
    out
}

fn url(v: &str) -> String {
    format!("url({})", string(v))
}

fn alignment(a: Alignment) -> String {
    let k = match a.keyword {
        AlignKeyword::LastBaseline => "last baseline".to_owned(),
        k => keyword(&k),
    };
    match a.overflow {
        OverflowPosition::Default => k,
        OverflowPosition::Safe => format!("safe {k}"),
        OverflowPosition::Unsafe => format!("unsafe {k}"),
    }
}

fn list_style(t: &ListStyleType) -> String {
    match t {
        ListStyleType::String(s) => string(s),
        ListStyleType::Symbols(s) => {
            let list = joined(&s.symbols, " ", |s| string(s));
            match keyword(&s.kind).as_str() {
                "symbolic" => format!("symbols({list})"),
                kind => format!("symbols({kind} {list})"),
            }
        }
        t => keyword(t),
    }
}

fn content(c: &Content) -> String {
    let style = |t: &ListStyleType| match t {
        ListStyleType::Decimal => String::new(),
        t => format!(", {}", list_style(t)),
    };
    match c {
        Content::Normal => "normal".into(),
        Content::None => "none".into(),
        Content::Items(items) => joined(items, " ", |i| match i {
            ContentItem::String(s) | ContentItem::Attr(s) => string(s),
            ContentItem::OpenQuote => "open-quote".into(),
            ContentItem::CloseQuote => "close-quote".into(),
            ContentItem::Counter(n, t) => format!("counter({}{})", ident(n), style(t)),
            ContentItem::Counters(n, sep, t) => {
                format!("counters({}, {}{})", ident(n), string(sep), style(t))
            }
        }),
    }
}

fn pair(h: &str, v: &str) -> String {
    if h == v {
        h.to_owned()
    } else {
        format!("{h} {v}")
    }
}

/// Four sides, as short as they can be written.
pub(crate) fn sides(v: &[String; 4]) -> String {
    let [t, r, b, l] = v;
    if l != r {
        v.join(" ")
    } else if t != b {
        format!("{t} {r} {b}")
    } else {
        pair(t, r)
    }
}

/// The radii of four corners, as `border-radius` has them.
fn radii(corners: &[(LengthPercentage, LengthPercentage); 4]) -> String {
    let h = sides(&corners.map(|c| length_percentage(c.0)));
    let v = sides(&corners.map(|c| length_percentage(c.1)));
    if h == v { h } else { format!("{h} / {v}") }
}

fn paint(p: &SvgPaint, current: Rgba) -> String {
    match p {
        SvgPaint::None => "none".into(),
        SvgPaint::Color(c) => color(*c),
        SvgPaint::CurrentColor => color(current),
        SvgPaint::Url(u, fallback) => {
            let u = url(u);
            match fallback {
                PaintFallback::Unspecified => u,
                PaintFallback::None => format!("{u} none"),
                PaintFallback::Color(c) => format!("{u} {}", color(*c)),
                PaintFallback::CurrentColor => format!("{u} {}", color(current)),
            }
        }
        SvgPaint::ContextFill => "context-fill".into(),
        SvgPaint::ContextStroke => "context-stroke".into(),
    }
}

fn paint_order(o: PaintOrder) -> String {
    use PaintLayer::{Fill, Markers, Stroke};
    // (Layers left out follow in the usual order.)
    match o.0 {
        [Fill, Stroke, Markers] => "normal",
        [Fill, Markers, Stroke] => "fill markers",
        [Stroke, Fill, Markers] => "stroke",
        [Stroke, Markers, Fill] => "stroke markers",
        [Markers, Fill, Stroke] => "markers",
        _ => "markers stroke",
    }
    .into()
}

fn shape(s: &BasicShape) -> String {
    let at = |c: &(LengthPercentage, LengthPercentage)| {
        format!("at {} {}", length_percentage(c.0), length_percentage(c.1))
    };
    let radius = |r: &ShapeRadius| match r {
        ShapeRadius::Length(l) => length_percentage(*l),
        r => keyword(r),
    };
    match s {
        BasicShape::Inset { insets, radii: r } => {
            let round = if r
                .iter()
                .all(|c| *c == (LengthPercentage::ZERO, LengthPercentage::ZERO))
            {
                String::new()
            } else {
                format!(" round {}", radii(r))
            };
            format!("inset({}{round})", sides(&insets.map(length_percentage)))
        }
        BasicShape::Circle { radius: r, center } => match r {
            ShapeRadius::ClosestSide => format!("circle({})", at(center)),
            r => format!("circle({} {})", radius(r), at(center)),
        },
        BasicShape::Ellipse { rx, ry, center } => match (rx, ry) {
            (ShapeRadius::ClosestSide, ShapeRadius::ClosestSide) => {
                format!("ellipse({})", at(center))
            }
            _ => format!("ellipse({} {} {})", radius(rx), radius(ry), at(center)),
        },
        BasicShape::Polygon { rule, points } => {
            let rule = match rule {
                SvgFillRule::EvenOdd => "evenodd, ",
                SvgFillRule::NonZero => "",
            };
            let points = joined(points, ", ", |p| {
                format!("{} {}", length_percentage(p.0), length_percentage(p.1))
            });
            format!("polygon({rule}{points})")
        }
    }
}

/// Those of `cv`, each given to `p`; `border_box` is the size of the
/// element's box, when there is one.
pub(crate) fn serialize(
    cv: &ComputedValues,
    border_box: Option<(f32, f32)>,
    p: &mut impl FnMut(&str, String),
) {
    let r = &cv.border_radius;
    let corners = [r.top_left, r.top_right, r.bottom_right, r.bottom_left];
    for (name, c) in ["top-left", "top-right", "bottom-right", "bottom-left"]
        .iter()
        .zip(&corners)
    {
        p(
            &format!("border-{name}-radius"),
            pair(&length_percentage(c.0), &length_percentage(c.1)),
        );
    }
    p("border-radius", radii(&corners));
    p("content", content(&cv.content));

    // Flexbox and box alignment.
    let direction = keyword(&cv.flex_direction);
    let wrap = keyword(&cv.flex_wrap);
    p(
        "flex-flow",
        match (direction.as_str(), wrap.as_str()) {
            (d, "nowrap") => d.to_owned(),
            ("row", w) => w.to_owned(),
            (d, w) => format!("{d} {w}"),
        },
    );
    p("flex-direction", direction);
    p("flex-wrap", wrap);
    let basis = match cv.flex_basis {
        FlexBasis::Content => "content".to_owned(),
        FlexBasis::Size(s) => size(s),
    };
    let number = rustomium_style::values::css_number;
    let (grow, shrink) = (number(cv.flex_grow), number(cv.flex_shrink));
    p("flex", format!("{grow} {shrink} {basis}"));
    p("flex-grow", grow);
    p("flex-shrink", shrink);
    p("flex-basis", basis);
    p("order", cv.order.to_string());
    for (place, a, j) in [
        ("content", cv.align_content, cv.justify_content),
        ("items", cv.align_items, cv.justify_items),
        ("self", cv.align_self, cv.justify_self),
    ] {
        let (a, j) = (alignment(a), alignment(j));
        p(&format!("place-{place}"), pair(&a, &j));
        p(&format!("align-{place}"), a);
        p(&format!("justify-{place}"), j);
    }
    p(
        "-webkit-box-align",
        cv.webkit_box_align
            .map_or("stretch".into(), |a| match a.keyword {
                AlignKeyword::FlexStart | AlignKeyword::Start => "start".into(),
                AlignKeyword::FlexEnd | AlignKeyword::End => "end".into(),
                k => keyword(&k),
            }),
    );
    let gap = |g: Option<LengthPercentage>| g.map_or("normal".into(), length_percentage);
    let (row, column) = (gap(cv.row_gap), gap(cv.column_gap));
    p("gap", pair(&row, &column));
    p("row-gap", row);
    p("column-gap", column);

    // Lists and tables.
    let marker = list_style(&cv.list_style_type);
    let image = cv
        .list_style_image
        .as_ref()
        .map_or("none".into(), bg::serialize_image);
    p(
        "list-style",
        format!("{} {image} {marker}", keyword(&cv.list_style_position)),
    );
    p("list-style-type", marker);
    p("list-style-image", image);
    p("table-layout", keyword(&cv.table_layout));
    p("border-collapse", keyword(&cv.border_collapse));
    let (h, v) = cv.border_spacing;
    p("border-spacing", format!("{} {}", px(h), px(v)));
    p("caption-side", keyword(&cv.caption_side));
    p("empty-cells", keyword(&cv.empty_cells));

    // User interface.
    p("appearance", keyword(&cv.appearance));
    let auto = |c: Option<Rgba>| c.map_or("auto".into(), color);
    p("accent-color", auto(cv.accent_color));
    // (Used: the colour that carets have.)
    p("caret-color", color(cv.caret_color.unwrap_or(cv.color)));
    let s = &cv.color_scheme;
    let schemes: Vec<&str> = [(s.light, "light"), (s.dark, "dark"), (s.only, "only")]
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, n)| *n)
        .collect();
    p(
        "color-scheme",
        if schemes.is_empty() {
            "normal".into()
        } else {
            schemes.join(" ")
        },
    );
    p("scrollbar-width", keyword(&cv.scrollbar_width));
    p(
        "scrollbar-color",
        cv.scrollbar_color.map_or("auto".into(), |(thumb, track)| {
            format!("{} {}", color(thumb), color(track))
        }),
    );
    p("user-select", keyword(&cv.user_select));
    p("pointer-events", keyword(&cv.pointer_events));

    // Images, masks and shadows.
    let b = &cv.backgrounds;
    let positions = |l: &[LengthPercentage]| joined(l, ", ", |v| length_percentage(*v));
    p("background-position-x", positions(&b.background.position_x));
    p("background-position-y", positions(&b.background.position_y));
    let m = &b.mask.layers;
    p("mask-position", bg::serialize_positions(m));
    p("mask-size", bg::serialize_sizes(&m.size));
    p("mask-repeat", bg::serialize_repeats(&m.repeat));
    p("mask-origin", bg::serialize_boxes(&m.origin));
    p("mask-clip", bg::serialize_boxes(&m.clip));
    p("mask-mode", joined(&b.mask.mode, ", ", keyword));
    p("mask-composite", joined(&b.mask.composite, ", ", keyword));
    p("image-rendering", keyword(&cv.image_rendering));
    p(
        "text-shadow",
        if cv.text_shadow.is_empty() {
            "none".into()
        } else {
            joined(&cv.text_shadow, ", ", |s| {
                format!(
                    "{} {} {} {}",
                    color(s.color),
                    px(s.offset_x),
                    px(s.offset_y),
                    px(s.blur)
                )
            })
        },
    );
    p(
        "box-decoration-break",
        (if b.decoration_break_clone {
            "clone"
        } else {
            "slice"
        })
        .into(),
    );
    let (x, y) = cv.object_position;
    p(
        "object-position",
        format!("{} {}", length_percentage(x), length_percentage(y)),
    );
    p("object-fit", keyword(&cv.object_fit));

    // Transforms: the origin in px of the box there is.
    let t = &cv.transforms;
    let (x, y, z) = t.origin;
    let used = |v: LengthPercentage, whole: Option<f32>| match whole {
        Some(w) => px(v.px + v.fraction * w),
        None => length_percentage(v),
    };
    let mut origin = format!(
        "{} {}",
        used(x, border_box.map(|b| b.0)),
        used(y, border_box.map(|b| b.1))
    );
    if z != 0.0 {
        origin.push(' ');
        origin.push_str(&px(z));
    }
    p("transform-origin", origin);
    p("transform-box", keyword(&t.transform_box));
    p(
        "clip",
        cv.clip.map_or("auto".into(), |c| {
            let edge = |v: Option<f32>| v.map_or("auto".into(), px);
            format!(
                "rect({}, {}, {}, {})",
                edge(c.top),
                edge(c.right),
                edge(c.bottom),
                edge(c.left)
            )
        }),
    );

    // Outlines, containers, transitions.
    let o = &cv.outline;
    let outline = [
        color(o.color.unwrap_or(cv.color)),
        match o.style {
            OutlineStyle::Border(s) => keyword(&s),
            s => keyword(&s),
        },
        px(o.width),
    ];
    p("outline", outline.join(" "));
    let [c, s, w] = outline;
    p("outline-color", c);
    p("outline-style", s);
    p("outline-width", w);
    p("outline-offset", px(o.offset));
    p("container-type", keyword(&cv.container.ty));
    p(
        "container-name",
        if cv.container.names.is_empty() {
            "none".into()
        } else {
            joined(&cv.container.names, " ", |n| ident(n))
        },
    );
    p(
        "transition-behavior",
        joined(&cv.animations.transition_behaviors, ", ", |b| {
            (if *b { "allow-discrete" } else { "normal" }).into()
        }),
    );

    svg(cv, p);

    // The shorthands of boxes, when their longhands allow one.
    let e = &cv.border;
    let each = [&e.top, &e.right, &e.bottom, &e.left];
    let whole = each.map(|b| format!("{} {} {}", px(b.width), keyword(&b.style), color(b.color)));
    p("border-width", sides(&each.map(|b| px(b.width))));
    p("border-style", sides(&each.map(|b| keyword(&b.style))));
    p("border-color", sides(&each.map(|b| color(b.color))));
    if whole.iter().all(|w| *w == whole[0]) {
        p("border", whole[0].clone());
    }
    for (name, w) in ["top", "right", "bottom", "left"].iter().zip(whole) {
        p(&format!("border-{name}"), w);
    }
}

/// The properties of SVG.
fn svg(cv: &ComputedValues, p: &mut impl FnMut(&str, String)) {
    let s = &cv.svg;
    let number = rustomium_style::values::css_number;
    let rule = |r: SvgFillRule| {
        (match r {
            SvgFillRule::NonZero => "nonzero",
            SvgFillRule::EvenOdd => "evenodd",
        })
        .to_owned()
    };
    p("fill", paint(&s.fill, cv.color));
    p("fill-opacity", number(s.fill_opacity));
    p("fill-rule", rule(s.fill_rule));
    p("stroke", paint(&s.stroke, cv.color));
    p("stroke-opacity", number(s.stroke_opacity));
    p("stroke-width", length_percentage(s.stroke_width));
    p("stroke-linecap", keyword(&s.stroke_linecap));
    p("stroke-linejoin", keyword(&s.stroke_linejoin));
    p("stroke-miterlimit", num(s.stroke_miterlimit));
    p(
        "stroke-dasharray",
        s.stroke_dasharray.as_ref().map_or("none".into(), |d| {
            joined(d, ", ", |v| length_percentage(*v))
        }),
    );
    p("stroke-dashoffset", length_percentage(s.stroke_dashoffset));
    p("clip-rule", rule(s.clip_rule));
    let marker = |m: &Option<std::sync::Arc<str>>| m.as_ref().map_or("none".into(), |u| url(u));
    p("marker-start", marker(&s.marker_start));
    p("marker-mid", marker(&s.marker_mid));
    p("marker-end", marker(&s.marker_end));
    p("paint-order", paint_order(s.paint_order));
    p("text-anchor", keyword(&s.text_anchor));
    p("dominant-baseline", keyword(&s.dominant_baseline));
    p("vector-effect", keyword(&s.vector_effect));
    p(
        "stop-color",
        color(match s.stop_color {
            SvgColor::Color(c) => c,
            SvgColor::CurrentColor => cv.color,
        }),
    );
    p("stop-opacity", number(s.stop_opacity));
    p(
        "clip-path",
        match (&s.clip_path, &s.clip_shape) {
            (Some(u), _) => url(u),
            (None, Some(c)) => match (&c.shape, c.reference) {
                (Some(b), ShapeBox::Border) => shape(b),
                (Some(b), r) => format!("{} {}-box", shape(b), keyword(&r)),
                (None, r) => format!("{}-box", keyword(&r)),
            },
            (None, None) => "none".into(),
        },
    );
    for (name, v) in [
        ("cx", s.cx),
        ("cy", s.cy),
        ("r", s.r),
        ("x", s.x),
        ("y", s.y),
    ] {
        p(name, length_percentage(v));
    }
    for (name, v) in [("rx", s.rx), ("ry", s.ry)] {
        p(name, v.map_or("auto".into(), length_percentage));
    }
    p(
        "d",
        s.d.as_ref()
            .map_or("none".into(), |d| format!("path({})", string(d))),
    );
}

#[cfg(test)]
mod tests {
    use rustomium_style::computed::ComputedValues;
    use rustomium_style::properties::LonghandId;

    #[test]
    fn every_longhand_has_a_computed_value() {
        let all = crate::engine::computed_text(ComputedValues::initial_ref());
        let missing: Vec<&str> = LonghandId::ALL
            .iter()
            .map(|id| id.name())
            .filter(|n| !all.iter().any(|(k, _)| k == n))
            .collect();
        // (Parsed, and without effect.)
        assert_eq!(missing, ["shape-rendering", "animation-composition"]);
        let mut names: Vec<&String> = all.iter().map(|(k, _)| k).collect();
        names.sort();
        let count = names.len();
        names.dedup();
        assert_eq!(names.len(), count, "each once");
        let get = |n: &str| {
            all.iter()
                .find(|(k, _)| k == n)
                .map_or("", |(_, v)| v.as_str())
        };
        assert_eq!(get("flex"), "0 1 auto");
        assert_eq!(get("border-radius"), "0px");
        assert_eq!(get("transform-origin"), "50% 50%");
        assert_eq!(get("fill"), "rgb(0, 0, 0)");
        assert_eq!(get("list-style"), "outside none disc");
        assert_eq!(get("padding"), "0px");
    }
}
