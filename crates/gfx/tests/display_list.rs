//! Display-list tests rendered with the CPU backend (no GPU needed).

use rustomium_gfx::{
    Affine, BlendMode, Border, BoxShadow, Brush, Color, CornerRadii, CpuRenderer, DisplayItem,
    DisplayList, FillRule, GradientStop, Image, Insets, Path, Point, Rect, RgbaImage, Shape,
    StrokeStyle, Vec2,
};
use rustomium_text::{FontContext, TextStyle};

const RED: Color = Color::rgb(255, 0, 0);
const GREEN: Color = Color::rgb(0, 255, 0);
const BLUE: Color = Color::rgb(0, 0, 255);

fn render(list: &DisplayList, w: u32, h: u32) -> RgbaImage {
    CpuRenderer::deterministic().render(list, w, h, 1.0, Color::WHITE)
}

fn close(a: [u8; 4], b: [u8; 4], tol: u8) -> bool {
    a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= tol)
}

#[track_caller]
fn assert_px(img: &RgbaImage, x: u32, y: u32, expected: Color) {
    let px = img.pixel(x, y);
    let want = [expected.r, expected.g, expected.b, expected.a];
    assert!(
        close(px, want, 3),
        "pixel ({x},{y}) = {px:?}, expected {want:?}"
    );
}

#[test]
fn fills_rect_and_clears_background() {
    let mut dl = DisplayList::new();
    dl.fill_rect(Rect::new(5.0, 5.0, 15.0, 15.0), RED);
    let img = render(&dl, 20, 20);
    assert_eq!((img.width, img.height), (20, 20));
    assert_px(&img, 10, 10, RED);
    assert_px(&img, 2, 2, Color::WHITE);
    assert_px(&img, 16, 16, Color::WHITE);
}

#[test]
fn applies_device_scale() {
    let mut dl = DisplayList::new();
    dl.fill_rect(Rect::new(5.0, 5.0, 15.0, 15.0), RED);
    let img = CpuRenderer::deterministic().render(&dl, 40, 40, 2.0, Color::WHITE);
    assert_px(&img, 11, 11, RED);
    assert_px(&img, 28, 28, RED);
    assert_px(&img, 32, 32, Color::WHITE);
}

#[test]
fn rounded_corners_are_cut() {
    let mut dl = DisplayList::new();
    dl.fill_rounded_rect(Rect::new(0.0, 0.0, 20.0, 20.0), 8.0, BLUE);
    let img = render(&dl, 20, 20);
    assert_px(&img, 0, 0, Color::WHITE);
    assert_px(&img, 19, 19, Color::WHITE);
    assert_px(&img, 10, 10, BLUE);
    assert_px(&img, 10, 0, BLUE);
}

#[test]
fn linear_and_radial_gradients() {
    let mut dl = DisplayList::new();
    dl.fill_rect(
        Rect::new(0.0, 0.0, 100.0, 10.0),
        Brush::LinearGradient {
            start: Point::new(0.0, 0.0),
            end: Point::new(100.0, 0.0),
            stops: vec![
                GradientStop::new(0.0, Color::BLACK),
                GradientStop::new(1.0, Color::WHITE),
            ],
        },
    );
    dl.fill_rect(
        Rect::new(0.0, 10.0, 100.0, 110.0),
        Brush::RadialGradient {
            center: Point::new(50.0, 60.0),
            radius: 50.0,
            stops: vec![GradientStop::new(0.0, RED), GradientStop::new(1.0, BLUE)],
        },
    );
    let img = render(&dl, 100, 110);
    assert!(img.pixel(2, 5)[0] < 20);
    assert!(img.pixel(97, 5)[0] > 235);
    let mid = img.pixel(50, 5)[0];
    assert!((100..156).contains(&mid), "mid {mid}");
    let center = img.pixel(50, 60);
    assert!(center[0] > 230 && center[2] < 25, "{center:?}");
    let edge = img.pixel(50, 109);
    assert!(edge[2] > 200 && edge[0] < 60, "{edge:?}");
}

#[test]
fn clip_restricts_drawing() {
    let mut dl = DisplayList::new();
    dl.push_clip(Shape::Rect(Rect::new(0.0, 0.0, 10.0, 20.0)));
    dl.fill_rect(Rect::new(0.0, 0.0, 20.0, 20.0), RED);
    dl.pop();
    dl.fill_rect(Rect::new(15.0, 15.0, 20.0, 20.0), GREEN);
    let img = render(&dl, 20, 20);
    assert_px(&img, 5, 5, RED);
    assert_px(&img, 15, 5, Color::WHITE);
    assert_px(&img, 17, 17, GREEN);
}

/// Clips with several subpaths follow their fill rule: even-odd leaves a
/// hole where a nested rectangle winds the same way, non-zero does not.
#[test]
fn clip_fill_rules() {
    let mut ring = Path::rect(Rect::new(0.0, 0.0, 20.0, 20.0));
    ring.extend(&Path::rect(Rect::new(5.0, 5.0, 15.0, 15.0)));
    for (rule, centre) in [(FillRule::EvenOdd, Color::WHITE), (FillRule::NonZero, RED)] {
        let mut dl = DisplayList::new();
        dl.push_clip_with_rule(Shape::Path(ring.clone()), rule);
        dl.fill_rect(Rect::new(0.0, 0.0, 20.0, 20.0), RED);
        dl.pop();
        let img = render(&dl, 20, 20);
        assert_px(&img, 2, 2, RED);
        assert_px(&img, 10, 10, centre);
    }
}

/// Blend groups combine with what is under them; normal blending needs
/// no layer.
#[test]
fn blend_groups() {
    let cases = [
        (BlendMode::Multiply, RED, Color::BLACK),
        (BlendMode::Screen, Color::WHITE, Color::rgb(255, 255, 0)),
        (
            BlendMode::Difference,
            Color::rgb(0, 255, 255),
            Color::rgb(255, 255, 0),
        ),
        (BlendMode::Darken, RED, Color::BLACK),
        (BlendMode::Lighten, Color::WHITE, Color::rgb(255, 255, 0)),
        (BlendMode::Normal, RED, RED),
    ];
    for (mode, over_white, over_green) in cases {
        // (The backdrop is what the list draws: the target's clear colour
        // is not blended with.)
        let mut dl = DisplayList::new();
        dl.fill_rect(Rect::new(0.0, 0.0, 20.0, 10.0), Color::WHITE);
        dl.fill_rect(Rect::new(10.0, 0.0, 20.0, 10.0), GREEN);
        dl.push_blend(mode);
        dl.fill_rect(Rect::new(0.0, 0.0, 20.0, 10.0), RED);
        dl.pop();
        let img = render(&dl, 20, 10);
        assert_px(&img, 5, 5, over_white);
        assert_px(&img, 15, 5, over_green);
        let layers = rustomium_gfx::scene_stats(&dl, 1.0, (20, 10)).layers;
        assert_eq!(layers, u32::from(mode != BlendMode::Normal), "{mode:?}");
    }
    // A non-separable mode: the hue of green with the backdrop's
    // saturation and luminosity (red's) is a green of red's luminosity.
    let mut dl = DisplayList::new();
    dl.fill_rect(Rect::new(0.0, 0.0, 10.0, 10.0), RED);
    dl.push_blend(BlendMode::Hue);
    dl.fill_rect(Rect::new(0.0, 0.0, 10.0, 10.0), GREEN);
    dl.pop();
    let px = render(&dl, 10, 10).pixel(5, 5);
    assert!(px[1] > px[0] && px[1] > px[2], "{px:?}");
    // A clip does not isolate the blend groups in it (Compositing and
    // Blending 1 §3.2), even one covering the view: white below the clip
    // is blended with.
    for clip in [
        Rect::new(0.0, 0.0, 10.0, 10.0),
        Rect::new(-50.0, -50.0, 50.0, 50.0),
    ] {
        let mut dl = DisplayList::new();
        dl.fill_rect(Rect::new(0.0, 0.0, 10.0, 10.0), Color::WHITE);
        dl.push_clip(Shape::Rect(clip));
        dl.push_transform(Affine::translate(1.0, 0.0));
        dl.push_blend(BlendMode::Difference);
        dl.fill_rect(Rect::new(-1.0, 0.0, 9.0, 10.0), Color::rgb(255, 255, 0));
        dl.pop();
        dl.pop();
        dl.pop();
        assert_px(&render(&dl, 10, 10), 5, 5, Color::rgb(0, 0, 255));
    }
    // An opacity group does isolate: inside it, the blend sees nothing.
    let mut dl = DisplayList::new();
    dl.fill_rect(Rect::new(0.0, 0.0, 10.0, 10.0), Color::WHITE);
    dl.push_opacity(0.999);
    dl.push_clip(Shape::Rect(Rect::new(0.0, 0.0, 10.0, 10.0)));
    dl.push_blend(BlendMode::Difference);
    dl.fill_rect(Rect::new(0.0, 0.0, 10.0, 10.0), Color::rgb(255, 255, 0));
    dl.pop();
    dl.pop();
    dl.pop();
    assert_px(&render(&dl, 10, 10), 5, 5, Color::rgb(255, 255, 0));
    // So does a normal blend group, also when the blend is in a list it
    // embeds (an embedded list draws in the group around it).
    let mut inner = DisplayList::new();
    inner.push_blend(BlendMode::Difference);
    inner.fill_rect(Rect::new(0.0, 0.0, 10.0, 10.0), Color::rgb(255, 255, 0));
    inner.pop();
    let inner = std::sync::Arc::new(inner);
    let mut dl = DisplayList::new();
    dl.fill_rect(Rect::new(0.0, 0.0, 10.0, 10.0), Color::WHITE);
    dl.push_list(inner.clone());
    assert_px(&render(&dl, 10, 10), 5, 5, Color::rgb(0, 0, 255));
    let mut dl = DisplayList::new();
    dl.fill_rect(Rect::new(0.0, 0.0, 10.0, 10.0), Color::WHITE);
    dl.push_blend(BlendMode::Normal);
    dl.push_list(inner);
    dl.pop();
    assert_px(&render(&dl, 10, 10), 5, 5, Color::rgb(255, 255, 0));
}

#[test]
fn opacity_group() {
    let mut dl = DisplayList::new();
    dl.push_opacity(0.5);
    dl.fill_rect(Rect::new(0.0, 0.0, 10.0, 10.0), Color::BLACK);
    dl.fill_rect(Rect::new(0.0, 0.0, 10.0, 10.0), Color::BLACK);
    dl.pop();
    let img = render(&dl, 10, 10);
    // Group opacity: two overlapping black rects still yield 50% grey.
    let px = img.pixel(5, 5);
    assert!((120..136).contains(&px[0]), "{px:?}");
}

#[test]
fn transforms_nest_and_restore() {
    let mut dl = DisplayList::new();
    dl.push_transform(Affine::translate(10.0, 0.0));
    dl.push_transform(Affine::scale(2.0));
    dl.fill_rect(Rect::new(0.0, 0.0, 2.0, 2.0), RED);
    dl.pop();
    dl.pop();
    dl.fill_rect(Rect::new(0.0, 10.0, 2.0, 12.0), BLUE);
    assert_eq!(dl.depth(), 0);
    let img = render(&dl, 20, 20);
    assert_px(&img, 12, 2, RED);
    assert_px(&img, 2, 2, Color::WHITE);
    assert_px(&img, 1, 11, BLUE);
}

#[test]
fn borders_with_per_side_colors() {
    let mut dl = DisplayList::new();
    dl.border(Border {
        rect: Rect::new(0.0, 0.0, 40.0, 40.0),
        radii: CornerRadii::ZERO,
        widths: Insets::uniform(4.0),
        colors: [RED, GREEN, BLUE, Color::BLACK],
    });
    let img = render(&dl, 40, 40);
    assert_px(&img, 20, 1, RED);
    assert_px(&img, 38, 20, GREEN);
    assert_px(&img, 20, 38, BLUE);
    assert_px(&img, 1, 20, Color::BLACK);
    assert_px(&img, 20, 20, Color::WHITE);
}

#[test]
fn uniform_rounded_border() {
    let mut dl = DisplayList::new();
    dl.uniform_border(
        Rect::new(2.0, 2.0, 38.0, 38.0),
        CornerRadii::uniform(10.0),
        2.0,
        BLUE,
    );
    let img = render(&dl, 40, 40);
    assert_px(&img, 20, 3, BLUE);
    assert_px(&img, 20, 20, Color::WHITE);
    assert_px(&img, 3, 3, Color::WHITE);
}

#[test]
fn drop_shadow_is_outside_the_box_only() {
    let mut dl = DisplayList::new();
    dl.box_shadow(BoxShadow {
        rect: Rect::new(20.0, 20.0, 60.0, 60.0),
        radii: CornerRadii::uniform(4.0),
        offset: Vec2::new(0.0, 4.0),
        blur: 8.0,
        spread: 0.0,
        color: Color::rgba(0, 0, 0, 128),
        inset: false,
    });
    let img = render(&dl, 80, 80);
    let below = img.pixel(40, 63)[0];
    let far = img.pixel(40, 78)[0];
    let inside = img.pixel(40, 40)[0];
    assert!(below < 230, "shadow below box: {below}");
    assert!(far > 250, "no shadow far away: {far}");
    assert_eq!(inside, 255, "box interior is not painted by its shadow");
}

#[test]
fn inset_shadow_darkens_inner_edges() {
    let mut dl = DisplayList::new();
    dl.box_shadow(BoxShadow {
        rect: Rect::new(10.0, 10.0, 70.0, 70.0),
        radii: CornerRadii::ZERO,
        offset: Vec2::ZERO,
        blur: 6.0,
        spread: 2.0,
        color: Color::BLACK,
        inset: true,
    });
    let img = render(&dl, 80, 80);
    let edge = img.pixel(10, 40)[0];
    assert!(edge < 170, "inner edge {edge}");
    assert!(img.pixel(40, 40)[0] > 250);
    assert!(img.pixel(5, 40)[0] > 250);
}

#[test]
fn strokes_outline_only() {
    let mut dl = DisplayList::new();
    dl.stroke(
        Shape::Rect(Rect::new(4.0, 4.0, 36.0, 36.0)),
        RED,
        StrokeStyle::new(2.0),
    );
    let mut path = Path::new();
    path.move_to(0.0, 20.0).line_to(40.0, 20.0);
    dl.stroke(Shape::Path(path), BLUE, StrokeStyle::round(2.0));
    let img = render(&dl, 40, 40);
    assert_px(&img, 20, 4, RED);
    assert_px(&img, 10, 10, Color::WHITE);
    assert_px(&img, 10, 20, BLUE);
}

#[test]
fn draws_images_scaled() {
    let mut pixels = RgbaImage::new(2, 2);
    let colors = [RED, GREEN, BLUE, Color::BLACK];
    for (i, c) in colors.iter().enumerate() {
        pixels.data[i * 4..i * 4 + 4].copy_from_slice(&[c.r, c.g, c.b, c.a]);
    }
    let image = Image::from_rgba(pixels);
    let mut dl = DisplayList::new();
    dl.image(image, Rect::new(0.0, 0.0, 20.0, 20.0));
    let img = render(&dl, 20, 20);
    let tl = img.pixel(2, 2);
    let br = img.pixel(17, 17);
    assert!(tl[0] > 200 && tl[1] < 60, "{tl:?}");
    assert!(br[0] < 60 && br[1] < 60 && br[2] < 60, "{br:?}");
}

#[test]
fn renders_glyph_runs() {
    let mut fonts = FontContext::bundled_only();
    let shaped = fonts.shape("Hi", &TextStyle::ui(20.0));
    let mut dl = DisplayList::new();
    dl.text(&shaped, Point::new(4.0, 22.0), Color::BLACK);
    assert!(matches!(dl.items()[0], DisplayItem::Glyphs(_)));
    let img = render(&dl, 40, 30);
    let dark = img
        .data
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[0] < 100)
        .count();
    assert!(dark > 40, "glyphs produced {dark} dark pixels");
    // Nothing is drawn above the cap height.
    assert!((0..40).all(|x| img.pixel(x, 1)[0] == 255));
}

#[test]
fn png_round_trip_and_compare() {
    let mut dl = DisplayList::new();
    dl.fill_rect(Rect::new(0.0, 0.0, 8.0, 4.0), Color::rgba(10, 200, 30, 255));
    let img = render(&dl, 8, 8);
    let png = img.to_png().expect("encode");
    let back = RgbaImage::from_png(&png).expect("decode");
    assert_eq!(img, back);
    let diff = img.compare(&back, 0).expect("same size");
    assert_eq!(diff.differing_pixels, 0);
    let other = render(&DisplayList::new(), 8, 8);
    let diff = img.compare(&other, 2).expect("same size");
    assert_eq!(diff.differing_pixels, 32);
    assert!(img.compare(&RgbaImage::new(4, 4), 0).is_none());
}

#[test]
#[should_panic(expected = "unbalanced")]
fn unbalanced_pop_panics() {
    DisplayList::new().pop();
}

#[test]
fn without_images_drops_images_at_every_level() {
    use std::sync::Arc;
    let img = rustomium_gfx::Image::from_rgba(rustomium_gfx::RgbaImage {
        width: 1,
        height: 1,
        data: vec![0; 4],
    });
    let r = rustomium_gfx::Rect::new(0.0, 0.0, 10.0, 10.0);
    let mut inner = DisplayList::new();
    inner.image(img.clone(), r);
    inner.fill_rect(r, Color::rgb(1, 2, 3));
    let mut outer = DisplayList::new();
    outer.image(img, r);
    outer.push_list(Arc::new(inner));
    let plain = Arc::new({
        let mut l = DisplayList::new();
        l.fill_rect(r, Color::rgb(1, 2, 3));
        l
    });
    outer.push_list(plain.clone());
    let outer = Arc::new(outer);
    let stripped = outer.without_images();
    assert_eq!(stripped.len(), 2);
    match &stripped.items()[0] {
        DisplayItem::List(l) => assert_eq!(l.len(), 1),
        other => panic!("{other:?}"),
    }
    // Lists without images are shared, not copied.
    match &stripped.items()[1] {
        DisplayItem::List(l) => assert!(Arc::ptr_eq(l, &plain)),
        other => panic!("{other:?}"),
    }
    assert!(Arc::ptr_eq(&plain.without_images(), &plain));
}

/// A list with runs draws as its items do, whatever groups are around.
#[test]
fn runs_draw_as_their_items() {
    let build = |runs: bool| {
        let mut dl = DisplayList::new();
        dl.push_opacity(0.5);
        dl.push_clip(Shape::Rect(Rect::new(2.0, 2.0, 50.0, 50.0)));
        let start = dl.len();
        dl.fill_rect(Rect::new(0.0, 0.0, 20.0, 20.0), RED);
        dl.push_transform(Affine::translate(10.0, 10.0));
        dl.fill_rounded_rect(Rect::new(0.0, 0.0, 20.0, 20.0), 6.0, BLUE);
        dl.pop();
        assert!(dl.may_fold_since(start));
        if runs {
            let run = dl.fold_run(start..dl.len());
            assert!(run.is_run());
        }
        dl.pop();
        dl.push_blend(BlendMode::Multiply);
        let start = dl.len();
        dl.fill_rect(Rect::new(15.0, 15.0, 20.0, 20.0), GREEN);
        if runs {
            dl.fold_run(start..dl.len());
        }
        dl.pop();
        dl.pop();
        // (What blends with what is under it is in no run.)
        assert!(!dl.may_fold_since(0));
        // A run with a group and a run in it, and no deeper.
        let start = dl.len();
        dl.fill_rect(Rect::new(30.0, 0.0, 20.0, 20.0), RED);
        dl.push_opacity(0.5);
        let inner = dl.len();
        dl.fill_rect(Rect::new(35.0, 5.0, 20.0, 20.0), BLUE);
        dl.fill_rect(Rect::new(40.0, 10.0, 20.0, 20.0), GREEN);
        if runs {
            dl.fold_run(inner..dl.len());
        }
        dl.pop();
        assert!(dl.may_fold_since(start));
        if runs {
            dl.fold_run(start..dl.len());
            assert!(!dl.may_fold_since(start));
        }
        dl
    };
    let (flat, runs) = (build(false), build(true));
    assert_eq!(render(&flat, 60, 60).data, render(&runs, 60, 60).data);
    assert_eq!(*runs.without_runs(), flat);
    // (Runs are not told apart from other lists when compared.)
    assert_ne!(runs, flat);
}

/// `n` clips side by side or in each other, each with a multiplied box.
fn clipped_blends(n: usize, nested: bool) -> DisplayList {
    let mut dl = DisplayList::new();
    dl.fill_rect(Rect::new(0.0, 0.0, 40.0, 40.0), Color::rgb(255, 255, 0));
    for _ in 0..n {
        dl.push_clip(Shape::Rect(Rect::new(4.5, 4.5, 35.5, 35.5)));
        dl.push_blend(BlendMode::Multiply);
        dl.fill_rect(Rect::new(0.0, 0.0, 40.0, 40.0), Color::rgb(250, 255, 255));
        dl.pop();
        if !nested {
            dl.pop();
        }
    }
    if nested {
        for _ in 0..n {
            dl.pop();
        }
    }
    dl
}

/// What a scene costs grows with its items, not with the clips around
/// blend groups before them (pages of product images multiplied in
/// clipped boxes: each clip used to draw everything before it again).
#[test]
fn clipped_blend_groups_cost_what_they_draw() {
    for nested in [false, true] {
        let stats = |n| rustomium_gfx::scene_stats(&clipped_blends(n, nested), 1.0, (40, 40));
        assert_eq!(stats(12).paths, 13);
        assert!(stats(12).layers <= 12 * 13, "{:?}", stats(12));
        let img = render(&clipped_blends(12, nested), 40, 40);
        assert_px(&img, 1, 1, Color::rgb(255, 255, 0));
        // 255 × (250 / 255)^12
        assert_px(&img, 20, 20, Color::rgb(201, 255, 0));
    }
}

/// Blend groups in clips see what is drawn before them inside and outside
/// the clips, and keep their place in the painting order.
#[test]
fn clipped_blend_groups_keep_order_and_clips() {
    let circle = || Shape::RoundedRect(Rect::new(0.0, 0.0, 20.0, 20.0), CornerRadii::uniform(10.0));
    let all = Rect::new(0.0, 0.0, 30.0, 30.0);
    let mut inner = DisplayList::new();
    inner.push_clip(Shape::Rect(Rect::new(0.0, 0.0, 15.0, 30.0)));
    inner.push_blend(BlendMode::Difference);
    inner.fill_rect(all, Color::rgb(255, 0, 255));
    inner.pop();
    inner.pop();
    let mut dl = DisplayList::new();
    dl.fill_rect(all, Color::WHITE);
    dl.push_clip(circle());
    dl.fill_rect(Rect::new(0.0, 10.0, 30.0, 30.0), RED);
    // Also from an embedded list.
    dl.push_list(std::sync::Arc::new(inner));
    dl.fill_rect(Rect::new(8.0, 0.0, 12.0, 30.0), BLUE);
    dl.pop();
    let img = render(&dl, 30, 30);
    assert_px(&img, 5, 6, GREEN);
    assert_px(&img, 5, 14, BLUE);
    assert_px(&img, 17, 6, Color::WHITE);
    assert_px(&img, 17, 12, RED);
    assert_px(&img, 10, 6, BLUE);
    // Outside the circle, and outside the box around it.
    assert_px(&img, 0, 0, Color::WHITE);
    assert_px(&img, 1, 19, Color::WHITE);
    assert_px(&img, 25, 25, Color::WHITE);
}

/// A clip with a mask is a group of its own: a blend group in it does not
/// see what is under it, and the mask leaves that alone.
#[test]
fn masked_clips_isolate_blend_groups() {
    let all = Rect::new(0.0, 0.0, 20.0, 10.0);
    let mut dl = DisplayList::new();
    dl.fill_rect(all, Color::WHITE);
    dl.push_clip(Shape::Rect(all));
    dl.push_blend(BlendMode::Difference);
    dl.fill_rect(all, RED);
    dl.pop();
    dl.push_mask(Shape::Rect(all));
    dl.fill_rect(Rect::new(0.0, 0.0, 10.0, 10.0), Color::BLACK);
    dl.pop();
    dl.pop();
    let img = render(&dl, 20, 10);
    assert_px(&img, 5, 5, RED);
    assert_px(&img, 15, 5, Color::WHITE);
}
