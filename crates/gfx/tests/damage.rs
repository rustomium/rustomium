//! Damage tracking (`rustomium_gfx::damage`): what each frame changes, and
//! that drawing only that gives the same pixels as drawing everything.

use std::sync::Arc;

use rustomium_gfx::damage::{DamageTracker, MAX_RECTS};
use rustomium_gfx::{
    Affine, BlendMode, BoxShadow, Brush, Color, CornerRadii, CpuRenderer, Damage, DamageRect,
    Difference, DisplayList, Gradient, GradientKind, GradientStop, Image, Point, Rect, RgbaImage,
    ScrollerOffsets, Shape, StrokeStyle, Vec2, difference,
};

#[cfg(feature = "gpu")]
mod support;

const W: u32 = 320;
const H: u32 = 240;
const RED: Color = Color::rgb(220, 20, 20);
const BLUE: Color = Color::rgb(20, 40, 220);

fn tracker() -> DamageTracker {
    DamageTracker::with_full_redraw(false)
}

fn update(t: &mut DamageTracker, list: &DisplayList) -> Damage {
    t.update(list, 1.0, (W, H), Color::WHITE)
}

fn rects(d: Damage) -> Vec<DamageRect> {
    match d {
        Damage::Rects(r) => r,
        other => panic!("expected regions, got {other:?}"),
    }
}

/// Whether the damage covers every pixel of `r` (device pixels).
fn covers(d: &[DamageRect], r: Rect) -> bool {
    let (x0, y0) = (r.x0.floor() as u32, r.y0.floor() as u32);
    let (x1, y1) = (r.x1.ceil() as u32, r.y1.ceil() as u32);
    (y0..y1).all(|y| {
        (x0..x1).all(|x| {
            d.iter()
                .any(|d| x >= d.x && x < d.x + d.width && y >= d.y && y < d.y + d.height)
        })
    })
}

fn area(d: &[DamageRect]) -> u64 {
    d.iter().map(DamageRect::area).sum()
}

/// A page-like backdrop with a small box drawn by `content`.
fn page(content: impl FnOnce(&mut DisplayList)) -> DisplayList {
    let mut l = DisplayList::new();
    l.fill_rect(
        Rect::new(0.0, 0.0, W as f32, 40.0),
        Color::rgb(240, 240, 240),
    );
    for i in 0..8 {
        let y = 50.0 + i as f32 * 22.0;
        l.fill_rect(
            Rect::new(10.0, y, 300.0, y + 12.0),
            Color::rgb(200, 200, 210),
        );
    }
    content(&mut l);
    l.fill_rect(
        Rect::new(0.0, 230.0, W as f32, 240.0),
        Color::rgb(90, 90, 90),
    );
    l
}

#[test]
fn first_and_unchanged_frames() {
    let mut t = tracker();
    let list = page(|_| {});
    assert_eq!(update(&mut t, &list), Damage::Full);
    assert_eq!(update(&mut t, &list), Damage::None);
    assert_eq!(update(&mut t, &list.clone()), Damage::None);
    // Size, scale and background changes draw everything.
    assert_eq!(t.update(&list, 1.0, (W, H + 1), Color::WHITE), Damage::Full);
    assert_eq!(t.update(&list, 1.0, (W, H + 1), Color::WHITE), Damage::None);
    assert_eq!(t.update(&list, 2.0, (W, H + 1), Color::WHITE), Damage::Full);
    assert_eq!(t.update(&list, 2.0, (W, H + 1), Color::BLACK), Damage::Full);
    t.invalidate();
    assert_eq!(t.update(&list, 2.0, (W, H + 1), Color::BLACK), Damage::Full);
    // Forced full redraws.
    let mut full = DamageTracker::with_full_redraw(true);
    assert_eq!(full.update(&list, 1.0, (W, H), Color::WHITE), Damage::Full);
    assert_eq!(full.update(&list, 1.0, (W, H), Color::WHITE), Damage::Full);
    let stats = t.stats();
    assert_eq!((stats.frames, stats.full, stats.unchanged), (8, 5, 3));
}

/// The pulsating dot: a small box whose transform and opacity change.
#[test]
fn a_small_transformed_box_damages_its_old_and_new_bounds() {
    let dot = |scale: f32, opacity: f32| {
        page(|l| {
            l.push_opacity(opacity);
            l.push_transform(
                Affine::translate(200.0, 100.0)
                    * Affine::scale(scale)
                    * Affine::translate(-8.0, -8.0),
            );
            l.fill(Shape::Ellipse(Rect::new(0.0, 0.0, 16.0, 16.0)), BLUE);
            l.pop();
            l.pop();
        })
    };
    let mut t = tracker();
    update(&mut t, &dot(1.0, 0.5));
    let d = rects(update(&mut t, &dot(1.5, 0.5)));
    // Old (192..208) and new (188..212) bounds.
    assert!(covers(&d, Rect::new(188.0, 88.0, 212.0, 112.0)), "{d:?}");
    assert!(area(&d) <= 48 * 48, "{d:?}");
    // Opacity alone.
    let d = rects(update(&mut t, &dot(1.5, 0.25)));
    assert!(covers(&d, Rect::new(188.0, 88.0, 212.0, 112.0)), "{d:?}");
    assert!(area(&d) <= 48 * 48, "{d:?}");
    // Rotated: the rotated bounds.
    let rotated = page(|l| {
        l.push_transform(Affine::translate(100.0, 100.0) * Affine::rotate(0.5));
        l.fill_rect(Rect::new(-20.0, -2.0, 20.0, 2.0), RED);
        l.pop();
    });
    let mut t = tracker();
    update(&mut t, &page(|_| {}));
    let d = rects(update(&mut t, &rotated));
    // cos 0.5 * 20 ≈ 17.6, sin 0.5 * 20 ≈ 9.6.
    assert!(covers(&d, Rect::new(83.0, 90.0, 117.0, 110.0)), "{d:?}");
}

#[test]
fn clips_limit_the_damage() {
    let clipped = |x: f32| {
        page(|l| {
            l.push_clip(Shape::RoundedRect(
                Rect::new(40.0, 60.0, 90.0, 110.0),
                CornerRadii::uniform(6.0),
            ));
            l.fill_rect(Rect::new(x, 0.0, x + 200.0, 240.0), RED);
            l.pop();
        })
    };
    let mut t = tracker();
    update(&mut t, &clipped(0.0));
    let d = rects(update(&mut t, &clipped(30.0)));
    assert!(covers(&d, Rect::new(40.0, 60.0, 90.0, 110.0)), "{d:?}");
    for r in &d {
        assert!(
            r.x >= 16 && r.x + r.width <= 112 && r.y >= 48 && r.y + r.height <= 128,
            "{d:?}"
        );
    }
    // Content moving entirely outside the clip changes nothing.
    let outside = |x: f32| {
        page(|l| {
            l.push_clip(Shape::Rect(Rect::new(40.0, 60.0, 90.0, 110.0)));
            l.fill_rect(Rect::new(x, 200.0, x + 10.0, 210.0), RED);
            l.pop();
        })
    };
    update(&mut t, &outside(0.0));
    assert_eq!(update(&mut t, &outside(100.0)), Damage::None);
}

/// Compositor scrolling: a scroller's new offset damages its scrollport.
#[test]
fn scrolling_a_scroller_damages_its_scrollport() {
    let content = Arc::new(page(|l| {
        l.push_clip(Shape::Rect(Rect::new(20.0, 60.0, 120.0, 140.0)));
        l.push_scroller(7, Vec2::ZERO);
        for i in 0..20 {
            let y = 60.0 + i as f32 * 10.0;
            l.fill_rect(
                Rect::new(20.0, y, 120.0, y + 5.0),
                Color::rgb(0, (i * 12) as u8, 0),
            );
        }
        l.pop();
        l.pop();
    }));
    let at = |offset: f32| {
        let mut ui = DisplayList::new();
        ui.push_scroller_offsets(Arc::new(ScrollerOffsets::new(vec![(
            7,
            Vec2::new(0.0, offset),
        )])));
        ui.push_list(content.clone());
        ui.pop();
        ui
    };
    let mut t = tracker();
    update(&mut t, &at(0.0));
    let d = rects(update(&mut t, &at(13.0)));
    assert!(covers(&d, Rect::new(20.0, 60.0, 120.0, 140.0)), "{d:?}");
    for r in &d {
        assert!(
            r.x >= 16 && r.x + r.width <= 128 && r.y >= 48 && r.y + r.height <= 144,
            "{d:?}"
        );
    }
    assert_eq!(update(&mut t, &at(13.0)), Damage::None);
    // The document scrolling moves everything.
    let doc = |y: f32| {
        let mut ui = DisplayList::new();
        ui.push_scroll_offset(Vec2::new(0.0, y));
        ui.push_transform(Affine::translate(0.0, -y));
        ui.push_list(content.clone());
        ui.pop();
        ui.pop();
        ui
    };
    update(&mut t, &doc(0.0));
    assert_eq!(update(&mut t, &doc(20.0)), Damage::Full);
}

/// Shadows and pre-rendered filter output (images) reach past the box.
#[test]
fn effects_damage_their_outsets() {
    let shadow = |blur: f32| {
        page(|l| {
            l.box_shadow(BoxShadow {
                rect: Rect::new(100.0, 100.0, 140.0, 130.0),
                radii: CornerRadii::uniform(4.0),
                offset: Vec2::new(3.0, 3.0),
                blur,
                spread: 2.0,
                color: Color::rgba(0, 0, 0, 128),
                inset: false,
            });
        })
    };
    let mut t = tracker();
    update(&mut t, &shadow(10.0));
    let d = rects(update(&mut t, &shadow(16.0)));
    // Blur 16 (σ 8, three σ) and spread 2 around the offset box.
    assert!(covers(&d, Rect::new(79.0, 79.0, 167.0, 157.0)), "{d:?}");
    // A filter's output is an image as large as its effect.
    let filtered = |c: u8| {
        page(|l| {
            let mut img = RgbaImage::new(60, 40);
            img.data.fill(c);
            l.image(Image::from_rgba(img), Rect::new(150.0, 60.0, 210.0, 100.0));
        })
    };
    update(&mut t, &filtered(10));
    let d = rects(update(&mut t, &filtered(200)));
    assert!(covers(&d, Rect::new(150.0, 60.0, 210.0, 100.0)), "{d:?}");
    assert!(area(&d) <= 96 * 64, "{d:?}");
}

#[test]
fn removed_and_reordered_items_are_damaged() {
    let with = |items: &[(Rect, Color)]| {
        page(|l| {
            for (r, c) in items {
                l.fill_rect(*r, *c);
            }
        })
    };
    let a = (Rect::new(40.0, 60.0, 80.0, 100.0), RED);
    let b = (Rect::new(60.0, 80.0, 100.0, 120.0), BLUE);
    let mut t = tracker();
    update(&mut t, &with(&[a, b]));
    let d = rects(update(&mut t, &with(&[a])));
    assert!(covers(&d, b.0), "{d:?}");
    assert!(!covers(&d, Rect::new(40.0, 60.0, 50.0, 70.0)), "{d:?}");
    update(&mut t, &with(&[a, b]));
    // Swapping the overlapping boxes changes their overlap.
    let d = rects(update(&mut t, &with(&[b, a])));
    assert!(covers(&d, Rect::new(60.0, 80.0, 80.0, 100.0)), "{d:?}");
}

#[test]
fn videos_are_damaged_every_frame() {
    let list = page(|l| {
        l.video(
            1,
            Rect::new(200.0, 60.0, 280.0, 120.0),
            Rect::new(0.0, 0.0, 16.0, 9.0),
            (16, 9),
            Default::default(),
        );
    });
    let mut t = tracker();
    update(&mut t, &list);
    for _ in 0..3 {
        let d = rects(update(&mut t, &list));
        assert!(covers(&d, Rect::new(200.0, 60.0, 280.0, 120.0)), "{d:?}");
        assert!(area(&d) <= 96 * 80, "{d:?}");
    }
}

#[test]
fn many_changes_draw_everything() {
    let grid = |c: u8| {
        let mut l = DisplayList::new();
        for y in 0..12 {
            for x in 0..16 {
                let r = Rect::new(
                    x as f32 * 20.0,
                    y as f32 * 20.0,
                    x as f32 * 20.0 + 18.0,
                    y as f32 * 20.0 + 18.0,
                );
                l.fill_rect(r, Color::rgb(c, x * 10, y * 10));
            }
        }
        l
    };
    let mut t = tracker();
    update(&mut t, &grid(0));
    assert_eq!(update(&mut t, &grid(1)), Damage::Full);
    // Spread-out changes become at most MAX_RECTS regions.
    let mut l = grid(1);
    for i in 0..10 {
        l.fill_rect(
            Rect::new(
                i as f32 * 31.0,
                i as f32 * 23.0,
                i as f32 * 31.0 + 4.0,
                i as f32 * 23.0 + 4.0,
            ),
            RED,
        );
    }
    update(&mut t, &grid(1));
    let d = update(&mut t, &l);
    if let Damage::Rects(r) = &d {
        assert!(r.len() <= MAX_RECTS, "{d:?}");
    }
}

/// A small deterministic random number generator (xorshift).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn float(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (self.below(10_000) as f32 / 10_000.0) * (hi - lo)
    }
    fn color(&mut self) -> Color {
        Color::rgba(
            self.below(256) as u8,
            self.below(256) as u8,
            self.below(256) as u8,
            128 + self.below(128) as u8,
        )
    }
}

/// One random thing on the fuzzed page.
#[derive(Clone, Debug)]
struct Thing {
    kind: u64,
    rect: Rect,
    color: Color,
    other: Color,
    angle: f32,
    opacity: f32,
    offset: f32,
}

impl Thing {
    fn random(rng: &mut Rng) -> Thing {
        let x = rng.float(-20.0, W as f32);
        let y = rng.float(-20.0, H as f32);
        Thing {
            kind: rng.below(11),
            rect: Rect::new(x, y, x + rng.float(4.0, 90.0), y + rng.float(4.0, 70.0)),
            color: rng.color(),
            other: rng.color(),
            angle: rng.float(-1.0, 1.0),
            opacity: rng.float(0.1, 1.0),
            offset: rng.float(0.0, 30.0),
        }
    }

    fn mutate(&mut self, rng: &mut Rng) {
        match rng.below(6) {
            0 => {
                self.rect = self
                    .rect
                    .translate(Vec2::new(rng.float(-8.0, 8.0), rng.float(-8.0, 8.0)))
            }
            1 => self.color = rng.color(),
            2 => self.angle = rng.float(-1.0, 1.0),
            3 => self.opacity = rng.float(0.0, 1.0),
            4 => self.offset = rng.float(0.0, 30.0),
            _ => self.other = rng.color(),
        }
    }

    fn draw(&self, l: &mut DisplayList, id: u64) {
        let r = self.rect;
        let c = Point::new((r.x0 + r.x1) / 2.0, (r.y0 + r.y1) / 2.0);
        match self.kind {
            0 => l.fill_rect(r, self.color),
            1 => l.fill(Shape::RoundedRect(r, CornerRadii::uniform(7.0)), self.color),
            2 => {
                l.push_transform(
                    Affine::translate(c.x, c.y)
                        * Affine::rotate(self.angle)
                        * Affine::translate(-c.x, -c.y),
                );
                l.fill(Shape::Ellipse(r), self.color);
                l.stroke(Shape::Rect(r), self.other, StrokeStyle::new(3.0));
                l.pop();
            }
            3 => {
                l.push_opacity(self.opacity);
                l.fill_rect(r, self.color);
                l.fill_rect(r.translate(Vec2::new(6.0, 6.0)), self.other);
                l.pop();
            }
            4 => l.box_shadow(BoxShadow {
                rect: r,
                radii: CornerRadii::uniform(3.0),
                offset: Vec2::new(2.0, 3.0),
                blur: self.offset / 2.0,
                spread: 1.0,
                color: self.color,
                inset: self.angle > 0.5,
            }),
            5 => {
                l.push_clip(Shape::RoundedRect(r, CornerRadii::uniform(9.0)));
                l.fill_rect(
                    r.translate(Vec2::new(self.offset - 15.0, 0.0))
                        .inflate(10.0, 10.0),
                    self.color,
                );
                l.pop();
            }
            6 => {
                // A scroller (its offset comes from the compositor).
                l.push_clip(Shape::Rect(r));
                l.push_scroller(id, Vec2::ZERO);
                for i in 0..6 {
                    let y = r.y0 + i as f32 * 9.0;
                    l.fill_rect(
                        Rect::new(r.x0, y, r.x1, y + 5.0),
                        if i % 2 == 0 { self.color } else { self.other },
                    );
                }
                l.pop();
                l.pop();
            }
            7 => {
                l.push_blend(BlendMode::Multiply);
                l.fill(Shape::Ellipse(r), self.color);
                l.pop();
            }
            8 => {
                l.push_clip(Shape::Rect(r.inflate(4.0, 4.0)));
                l.fill_rect(r, self.other);
                l.push_mask(Shape::Rect(r));
                l.fill(
                    Shape::Ellipse(r),
                    Color::rgba(0, 0, 0, (self.opacity * 255.0) as u8),
                );
                l.pop();
                l.pop();
            }
            9 => {
                // Blend groups between other things in clips.
                l.push_clip(Shape::RoundedRect(r, CornerRadii::uniform(9.0)));
                l.fill_rect(r, self.color);
                l.push_blend(BlendMode::Multiply);
                l.fill(
                    Shape::Ellipse(r.translate(Vec2::new(self.offset, 0.0))),
                    self.other,
                );
                l.pop();
                l.fill_rect(r.translate(Vec2::new(self.offset, 9.0)), self.color);
                l.push_clip(Shape::Ellipse(r.translate(Vec2::new(0.0, self.offset))));
                l.push_blend(BlendMode::Screen);
                l.fill_rect(r, self.color);
                l.pop();
                l.pop();
                l.fill_rect(r.translate(Vec2::new(-self.offset, -9.0)), self.other);
                l.pop();
            }
            _ => l.fill(
                Shape::Rect(r),
                Brush::Gradient(Box::new(Gradient {
                    kind: GradientKind::Linear {
                        start: Point::new(r.x0, r.y0),
                        end: Point::new(r.x1, r.y1),
                    },
                    stops: vec![
                        GradientStop::new(0.0, self.color),
                        GradientStop::new(1.0, self.other),
                    ],
                    repeat: false,
                })),
            ),
        }
    }
}

fn fuzz_page(things: &[Thing], scroll: &[(u64, Vec2)]) -> DisplayList {
    let mut page = DisplayList::new();
    page.fill_rect(
        Rect::new(0.0, 0.0, W as f32, H as f32),
        Color::rgb(250, 248, 240),
    );
    for (i, t) in things.iter().enumerate() {
        t.draw(&mut page, i as u64 + 1);
    }
    let mut ui = DisplayList::new();
    ui.push_scroller_offsets(Arc::new(ScrollerOffsets::new(scroll.to_vec())));
    ui.push_list(Arc::new(page));
    ui.pop();
    ui
}

/// Frames of small random edits.
fn fuzz_frames(seed: u64, frames: usize) -> Vec<DisplayList> {
    let mut rng = Rng(seed);
    let mut things: Vec<Thing> = (0..40).map(|_| Thing::random(&mut rng)).collect();
    let mut scroll: Vec<(u64, Vec2)> = Vec::new();
    let mut out = vec![fuzz_page(&things, &scroll)];
    for _ in 0..frames {
        for _ in 0..1 + rng.below(3) {
            match rng.below(10) {
                0 if things.len() > 5 => {
                    let i = rng.below(things.len() as u64) as usize;
                    things.remove(i);
                }
                1 => {
                    let i = rng.below(things.len() as u64 + 1) as usize;
                    things.insert(i, Thing::random(&mut rng));
                }
                2 => {
                    let i = rng.below(things.len() as u64) as usize;
                    let j = rng.below(things.len() as u64) as usize;
                    things.swap(i, j);
                }
                3 => {
                    let id = 1 + rng.below(things.len() as u64);
                    scroll.retain(|(i, _)| *i != id);
                    scroll.push((id, Vec2::new(0.0, rng.float(0.0, 25.0))));
                }
                _ => {
                    let i = rng.below(things.len() as u64) as usize;
                    things[i].mutate(&mut rng);
                }
            }
        }
        out.push(fuzz_page(&things, &scroll));
    }
    out
}

fn blit(dst: &mut RgbaImage, src: &RgbaImage, x: u32, y: u32) {
    for row in 0..src.height {
        let d = (((y + row) * dst.width + x) * 4) as usize;
        let s = (row * src.width * 4) as usize;
        let n = (src.width * 4) as usize;
        dst.data[d..d + n].copy_from_slice(&src.data[s..s + n]);
    }
}

fn first_difference(a: &RgbaImage, b: &RgbaImage) -> Option<(u32, u32, [u8; 4], [u8; 4])> {
    (0..a.height)
        .flat_map(|y| (0..a.width).map(move |x| (x, y)))
        .find_map(|(x, y)| {
            let (p, q) = (a.pixel(x, y), b.pixel(x, y));
            (p != q).then_some((x, y, p, q))
        })
}

/// Frames with items changed, moved, added and removed look the same
/// outside what [`difference`] says.
#[test]
fn frames_differ_only_where_said() {
    let area = Rect::new(0.0, 0.0, W as f32, H as f32);
    let mut cpu = CpuRenderer::deterministic();
    let mut found = 0;
    for seed in 1..=6u64 {
        let frames = fuzz_frames(seed * 104_729, 25);
        let drawn: Vec<RgbaImage> = frames
            .iter()
            .map(|f| cpu.render(f, W, H, 1.0, Color::WHITE))
            .collect();
        for i in 1..frames.len() {
            let Difference::Within(rects) = difference(&frames[i - 1], &frames[i], area) else {
                continue;
            };
            found += 1;
            let (a, b) = (&drawn[i - 1], &drawn[i]);
            for y in 0..H {
                for x in 0..W {
                    // (A pixel of margin for antialiasing.)
                    let (l, t) = (x as f32 - 1.0, y as f32 - 1.0);
                    let inside =
                        |r: &Rect| r.x0 < l + 3.0 && r.x1 > l && r.y0 < t + 3.0 && r.y1 > t;
                    if a.pixel(x, y) != b.pixel(x, y) {
                        assert!(
                            rects.iter().any(inside),
                            "seed {seed}, frame {i}: ({x}, {y}) not in {rects:?}"
                        );
                    }
                }
            }
        }
    }
    assert!(found > 60, "{found} frames compared");
}

/// Damage-limited drawing on the CPU gives exactly the pixels of whole
/// frames, over sequences of random edits.
#[test]
fn damaged_regions_match_whole_frames_on_the_cpu() {
    let mut partial_frames = 0;
    for seed in [1u64, 7, 42, 1234, 99_991] {
        let mut cpu = CpuRenderer::deterministic();
        let mut t = tracker();
        let mut kept: Option<RgbaImage> = None;
        for (n, list) in fuzz_frames(seed, 30).iter().enumerate() {
            let whole = cpu.render(list, W, H, 1.0, Color::WHITE);
            match t.update(list, 1.0, (W, H), Color::WHITE) {
                Damage::Full => kept = Some(whole.clone()),
                Damage::None => {}
                Damage::Rects(rects) => {
                    partial_frames += 1;
                    let image = kept.as_mut().unwrap();
                    for r in rects {
                        let region = cpu.render_region(
                            list,
                            W,
                            H,
                            1.0,
                            Color::WHITE,
                            &rustomium_gfx::NoVideo,
                            r,
                        );
                        assert_eq!((region.width, region.height), (r.width, r.height));
                        blit(image, &region, r.x, r.y);
                    }
                }
            }
            if let Some(d) = first_difference(kept.as_ref().unwrap(), &whole) {
                panic!("seed {seed}, frame {n}: pixel {d:?} differs");
            }
        }
    }
    assert!(partial_frames > 50, "only {partial_frames} partial frames");
}

#[cfg(feature = "gpu")]
mod gpu {
    use super::*;
    use rustomium_gfx::{TextureRenderer, wgpu};

    use super::support;

    fn device() -> Option<(support::GpuLock, wgpu::Device, wgpu::Queue)> {
        let lock = support::gpu_lock();
        let backends = wgpu::Backends::from_env().unwrap_or_default();
        let mut backend_options = wgpu::BackendOptions::from_env_or_default();
        backend_options.dx12.shader_compiler = rustomium_gfx::dx12_shader_compiler(backends);
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            display: None,
            backends,
            flags: wgpu::InstanceFlags::from_build_config().with_env(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            backend_options,
        });
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::default(),
            force_fallback_adapter: false,
            compatible_surface: None,
            apply_limit_buckets: false,
        }))
        .ok()
        .filter(support::runs_vello)?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()?;
        Some((lock, device, queue))
    }

    fn target(device: &wgpu::Device) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: W,
                height: H,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            usage: wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            format: wgpu::TextureFormat::Rgba8Unorm,
            view_formats: &[],
        })
    }

    fn read(device: &wgpu::Device, queue: &wgpu::Queue, texture: &wgpu::Texture) -> RgbaImage {
        let row = (W * 4).next_multiple_of(256);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(row * H),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(H),
                },
            },
            wgpu::Extent3d {
                width: W,
                height: H,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([encoder.finish()]);
        buffer.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        let data = buffer.slice(..).get_mapped_range().unwrap();
        let mut img = RgbaImage::new(W, H);
        for y in 0..H as usize {
            let s = y * row as usize;
            img.data[y * W as usize * 4..(y + 1) * W as usize * 4]
                .copy_from_slice(&data[s..s + W as usize * 4]);
        }
        img
    }

    /// The same on the GPU: regions drawn into a kept texture against
    /// whole frames. Vello computes positions in single precision, so a
    /// region drawn translated to its own origin may round a pixel's
    /// coverage differently from a whole frame: channels may differ by a
    /// step, rarely (one at most so far); a missed region differs by far
    /// more.
    #[test]
    fn damaged_regions_match_whole_frames_on_the_gpu() {
        let Some((_lock, device, queue)) = device() else {
            eprintln!("no GPU adapter: skipped");
            return;
        };
        let mut renderer = TextureRenderer::new(&device).unwrap();
        let whole = target(&device);
        let kept = target(&device);
        let mut worst = 0u8;
        let mut off = 0usize;
        // One render per region, then all regions of a frame in one render
        // (side by side in a scratch texture, as windows draw them).
        for (seed, together) in [(3u64, false), (77, false), (3, true), (77, true)] {
            let mut t = tracker();
            for (n, list) in fuzz_frames(seed, 25).iter().enumerate() {
                renderer
                    .render(&device, &queue, list, 1.0, Color::WHITE, &whole)
                    .unwrap();
                match t.update(list, 1.0, (W, H), Color::WHITE) {
                    Damage::Full => renderer
                        .render(&device, &queue, list, 1.0, Color::WHITE, &kept)
                        .unwrap(),
                    Damage::None => {}
                    Damage::Rects(rects) if together => renderer
                        .render_regions(&device, &queue, list, 1.0, Color::WHITE, &kept, &rects)
                        .unwrap(),
                    Damage::Rects(rects) => {
                        for r in rects {
                            renderer
                                .render_region(&device, &queue, list, 1.0, Color::WHITE, &kept, r)
                                .unwrap();
                        }
                    }
                }
                let (a, b) = (read(&device, &queue, &kept), read(&device, &queue, &whole));
                for (p, q) in a.data.iter().zip(&b.data) {
                    let d = p.abs_diff(*q);
                    worst = worst.max(d);
                    if d > 0 {
                        off += 1;
                    }
                }
                assert!(
                    worst <= 2,
                    "seed {seed} (together: {together}), frame {n}: worst {worst}, {off} off"
                );
            }
        }
        eprintln!("GPU regions: worst channel difference {worst}, {off} channels differ");
    }

    /// The 3D engine utilization of this process over `secs` seconds
    /// (Windows performance counters), while `work` runs.
    #[cfg(windows)]
    fn gpu_busy(secs: u32, mut work: impl FnMut()) -> (f64, u32) {
        let pid = std::process::id();
        let script = format!(
            "(Get-Counter '\\GPU Engine(pid_{pid}_*engtype_3D)\\Utilization Percentage' \
             -SampleInterval 1 -MaxSamples {secs}).CounterSamples | \
             ForEach-Object {{ $_.CookedValue }}"
        );
        let counter = std::thread::spawn(move || {
            std::process::Command::new("powershell")
                .args(["-NoProfile", "-Command", &script])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default()
        });
        let mut frames = 0;
        while !counter.is_finished() {
            work();
            frames += 1;
        }
        let out = counter.join().unwrap();
        let values: Vec<f64> = out
            .lines()
            .filter_map(|l| l.trim().replace(',', ".").parse().ok())
            .collect();
        // Several engine instances per sample: their sum, per sample.
        (values.iter().sum::<f64>() / f64::from(secs), frames)
    }

    /// What a small change costs on this GPU, drawn whole against drawn
    /// as its region, on a 1920x1200 page of 4000 rounded boxes: wall
    /// time per frame (waiting for the GPU each time) and, on Windows,
    /// GPU time per frame from the 3D engine's utilization:
    /// `cargo test -p rustomium-gfx --test damage --release -- --ignored --nocapture region_raster_cost`.
    #[test]
    #[ignore = "a measurement"]
    fn region_raster_cost() {
        let Some((_lock, device, queue)) = device() else {
            eprintln!("no GPU adapter: skipped");
            return;
        };
        let (w, h) = (1920u32, 1200u32);
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            usage: wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            format: wgpu::TextureFormat::Rgba8Unorm,
            view_formats: &[],
        });
        let frame = |n: u32| {
            let mut l = DisplayList::new();
            for i in 0..4000u32 {
                let (x, y) = ((i % 80) as f32 * 24.0, (i / 80) as f32 * 24.0);
                let c = Color::rgb((i * 7 % 255) as u8, (i * 13 % 255) as u8, 160);
                l.fill_rounded_rect(Rect::new(x + 2.0, y + 2.0, x + 22.0, y + 22.0), 5.0, c);
            }
            let x = 100.0 + (n % 40) as f32;
            l.fill_rounded_rect(Rect::new(x, 100.0, x + 20.0, 120.0), 10.0, RED);
            l
        };
        let frames: Vec<DisplayList> = (0..60).map(frame).collect();
        let mut renderer = TextureRenderer::new(&device).unwrap();
        let wait = || device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        let mut n = 0usize;
        let mut whole = || {
            let l = &frames[n % frames.len()];
            n += 1;
            renderer
                .render(&device, &queue, l, 1.0, Color::WHITE, &texture)
                .unwrap();
            wait();
        };
        whole();
        let start = std::time::Instant::now();
        for _ in 0..60 {
            whole();
        }
        let whole_wall = start.elapsed() / 60;
        #[cfg(windows)]
        let whole_gpu = gpu_busy(4, &mut whole);
        drop(whole);
        let mut renderer = TextureRenderer::new(&device).unwrap();
        let mut t = DamageTracker::new();
        let mut n = 0usize;
        let mut px = 0;
        let mut partial = || {
            let l = &frames[n % frames.len()];
            n += 1;
            match t.update(l, 1.0, (w, h), Color::WHITE) {
                Damage::Rects(rects) => {
                    for r in rects {
                        px += r.area();
                        renderer
                            .render_region(&device, &queue, l, 1.0, Color::WHITE, &texture, r)
                            .unwrap();
                    }
                }
                _ => renderer
                    .render(&device, &queue, l, 1.0, Color::WHITE, &texture)
                    .unwrap(),
            }
            wait();
        };
        partial();
        let start = std::time::Instant::now();
        for _ in 0..60 {
            partial();
        }
        let partial_wall = start.elapsed() / 60;
        #[cfg(windows)]
        let partial_gpu = gpu_busy(4, &mut partial);
        drop(partial);
        let mut t = DamageTracker::new();
        let start = std::time::Instant::now();
        for l in &frames {
            t.update(l, 1.0, (w, h), Color::WHITE);
        }
        let diff = start.elapsed() / frames.len() as u32;
        eprintln!(
            "wall: whole frame {whole_wall:?}, damaged region {partial_wall:?} \
             (of which damage tracking {diff:?}), {} px a frame",
            px / (n as u64)
        );
        #[cfg(windows)]
        for (what, (busy, frames)) in [("whole", whole_gpu), ("region", partial_gpu)] {
            eprintln!(
                "GPU {what}: {busy:.1}% busy, {:.3} ms a frame",
                busy / 100.0 * 4000.0 / f64::from(frames)
            );
        }
    }
}
