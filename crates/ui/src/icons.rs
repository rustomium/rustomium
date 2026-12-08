//! Our own vector icon set, drawn in code on a 20×20 design grid.

use std::f32::consts::PI;

use rustomium_gfx::{Color, CornerRadii, DisplayList, Path, Point, Rect, Shape, StrokeStyle};

/// Icons used by the browser shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    /// ← Back.
    Back,
    /// → Forward.
    Forward,
    /// ⟳ Reload.
    Reload,
    /// × Close (tab close button).
    Close,
    /// + New tab.
    Plus,
    /// ⋮ App menu.
    Menu,
    /// Generic page / globe favicon.
    Globe,
    /// Site controls (two sliders) shown at the start of the omnibox.
    Tune,
    /// Magnifier.
    Search,
    /// ☆ Bookmark star.
    Star,
    /// Profile avatar.
    Profile,
    /// Window minimize.
    Minimize,
    /// Window maximize.
    Maximize,
    /// Window restore.
    Restore,
    /// Window close.
    WindowClose,
    /// ˄ Chevron up (previous match).
    ChevronUp,
    /// ˅ Chevron down (next match).
    ChevronDown,
    /// ⤓ Download (arrow into a tray).
    Download,
    /// Key (passwords).
    Key,
    /// A window with a cross (pop-up blocked).
    PopupBlocked,
    /// A bell (notifications).
    Bell,
    /// A padlock (sign-in, permissions).
    Lock,
    /// A speaker with sound waves (the tab plays audio).
    Speaker,
    /// A speaker with a cross (the tab is muted).
    SpeakerMuted,
    /// A video camera (the tab uses the camera; WebRTC v3).
    Camera,
    /// A microphone (the tab uses the microphone).
    Microphone,
    /// A clock (history suggestions).
    History,
    /// A minus sign (zoom out).
    Minus,
    /// Arrows out to two bars (fit to width).
    FitWidth,
    /// A folder (bookmark folders).
    Folder,
    /// » Two chevrons (more bookmarks than fit in the bar).
    MoreChevrons,
}

fn p(rect: Rect, x: f32, y: f32) -> (f32, f32) {
    let s = rect.width().min(rect.height()) / 20.0;
    let c = rect.center();
    (c.x + (x - 10.0) * s, c.y + (y - 10.0) * s)
}

fn line(path: &mut Path, rect: Rect, pts: &[(f32, f32)]) {
    for (i, &(x, y)) in pts.iter().enumerate() {
        let (x, y) = p(rect, x, y);
        if i == 0 {
            path.move_to(x, y);
        } else {
            path.line_to(x, y);
        }
    }
}

/// Draws `icon` centred in `rect` (designed for 16–20 px boxes).
pub fn draw_icon(list: &mut DisplayList, icon: Icon, rect: Rect, color: Color) {
    let s = rect.width().min(rect.height()) / 20.0;
    let stroke = StrokeStyle::round(1.7 * s);
    let thin = StrokeStyle::new(1.0);
    let mut path = Path::new();
    match icon {
        Icon::Back | Icon::Forward => {
            let pts: [(f32, f32); 3] = [(10.5, 4.5), (5.0, 10.0), (10.5, 15.5)];
            let mirror = |(x, y): (f32, f32)| {
                if icon == Icon::Forward {
                    (20.0 - x, y)
                } else {
                    (x, y)
                }
            };
            line(&mut path, rect, &pts.map(mirror));
            line(
                &mut path,
                rect,
                &[mirror((5.0, 10.0)), mirror((15.5, 10.0))],
            );
            list.stroke(Shape::Path(path), color, stroke);
        }
        Icon::Reload => {
            let (cx, cy) = p(rect, 10.0, 10.5);
            let r = 5.6 * s;
            let start = -PI / 2.0 + 0.9;
            let sweep = 2.0 * PI - 1.2;
            let end = start + sweep;
            let mut arc = Path::new();
            arc.arc(Point::new(cx, cy), r, start, sweep);
            list.stroke(Shape::Path(arc), color, stroke);
            // Arrowhead at the end of the arc, pointing along the direction of travel.
            let (ex, ey) = (cx + r * end.cos(), cy + r * end.sin());
            let (tx, ty) = (-end.sin(), end.cos());
            let (nx, ny) = (end.cos(), end.sin());
            let len = 3.6 * s;
            let half = 3.0 * s;
            let tip = Point::new(ex + tx * len * 0.75, ey + ty * len * 0.75);
            let b1 = Point::new(
                ex - tx * len * 0.25 + nx * half,
                ey - ty * len * 0.25 + ny * half,
            );
            let b2 = Point::new(
                ex - tx * len * 0.25 - nx * half,
                ey - ty * len * 0.25 - ny * half,
            );
            list.fill(Shape::Path(Path::polygon(&[tip, b1, b2])), color);
        }
        Icon::Close => {
            line(&mut path, rect, &[(6.0, 6.0), (14.0, 14.0)]);
            line(&mut path, rect, &[(14.0, 6.0), (6.0, 14.0)]);
            list.stroke(Shape::Path(path), color, StrokeStyle::round(1.5 * s));
        }
        Icon::Plus => {
            line(&mut path, rect, &[(10.0, 4.5), (10.0, 15.5)]);
            line(&mut path, rect, &[(4.5, 10.0), (15.5, 10.0)]);
            list.stroke(Shape::Path(path), color, stroke);
        }
        Icon::Menu => {
            for y in [5.0, 10.0, 15.0] {
                let (x, y) = p(rect, 10.0, y);
                list.fill(Shape::Path(Path::circle(Point::new(x, y), 1.6 * s)), color);
            }
        }
        Icon::Globe => {
            let (cx, cy) = p(rect, 10.0, 10.0);
            let r = 7.0 * s;
            let w = StrokeStyle::round(1.3 * s);
            list.stroke(
                Shape::Path(Path::circle(Point::new(cx, cy), r)),
                color,
                w.clone(),
            );
            list.stroke(
                Shape::Ellipse(Rect::new(cx - r * 0.42, cy - r, cx + r * 0.42, cy + r)),
                color,
                w.clone(),
            );
            line(&mut path, rect, &[(3.0, 10.0), (17.0, 10.0)]);
            list.stroke(Shape::Path(path), color, w);
        }
        Icon::Tune => {
            let w = StrokeStyle::round(1.6 * s);
            line(&mut path, rect, &[(4.0, 7.0), (16.0, 7.0)]);
            line(&mut path, rect, &[(4.0, 13.0), (16.0, 13.0)]);
            list.stroke(Shape::Path(path), color, w.clone());
            for (x, y) in [(12.5, 7.0), (7.5, 13.0)] {
                let (x, y) = p(rect, x, y);
                list.fill(Shape::Path(Path::circle(Point::new(x, y), 2.6 * s)), color);
            }
        }
        Icon::ChevronUp | Icon::ChevronDown => {
            let pts: [(f32, f32); 3] = if icon == Icon::ChevronUp {
                [(5.0, 12.5), (10.0, 7.5), (15.0, 12.5)]
            } else {
                [(5.0, 7.5), (10.0, 12.5), (15.0, 7.5)]
            };
            line(&mut path, rect, &pts);
            list.stroke(Shape::Path(path), color, stroke);
        }
        Icon::Search => {
            let (cx, cy) = p(rect, 8.5, 8.5);
            list.stroke(
                Shape::Path(Path::circle(Point::new(cx, cy), 4.8 * s)),
                color,
                stroke.clone(),
            );
            line(&mut path, rect, &[(12.2, 12.2), (16.0, 16.0)]);
            list.stroke(Shape::Path(path), color, stroke);
        }
        Icon::Star => {
            let (cx, cy) = p(rect, 10.0, 10.6);
            let mut pts = Vec::new();
            for i in 0..10 {
                let a = -PI / 2.0 + i as f32 * PI / 5.0;
                let r = if i % 2 == 0 { 7.2 * s } else { 3.0 * s };
                pts.push(Point::new(cx + r * a.cos(), cy + r * a.sin()));
            }
            let star = StrokeStyle::round(1.4 * s);
            list.stroke(Shape::Path(Path::polygon(&pts)), color, star);
        }
        Icon::Profile => {
            let (cx, cy) = p(rect, 10.0, 10.0);
            let r = 8.5 * s;
            list.fill(
                Shape::Path(Path::circle(Point::new(cx, cy), r)),
                color.with_alpha(0.18),
            );
            let (hx, hy) = p(rect, 10.0, 7.8);
            list.fill(
                Shape::Path(Path::circle(Point::new(hx, hy), 2.9 * s)),
                color,
            );
            // Shoulders: the lower part of a circle, clipped to the avatar.
            list.push_clip(Shape::Path(Path::circle(Point::new(cx, cy), r)));
            let (bx, by) = p(rect, 10.0, 17.5);
            list.fill(
                Shape::Ellipse(Rect::new(
                    bx - 5.6 * s,
                    by - 4.6 * s,
                    bx + 5.6 * s,
                    by + 4.6 * s,
                )),
                color,
            );
            list.pop();
        }
        Icon::Minimize => {
            let c = rect.center();
            let y = c.y.round() + 0.5;
            path.move_to(c.x - 5.0, y).line_to(c.x + 5.0, y);
            list.stroke(Shape::Path(path), color, thin);
        }
        Icon::Maximize => {
            let c = rect.center();
            let (x, y) = (c.x.round() - 4.5, c.y.round() - 4.5);
            list.stroke(
                Shape::RoundedRect(Rect::new(x, y, x + 9.0, y + 9.0), CornerRadii::uniform(1.0)),
                color,
                thin,
            );
        }
        Icon::Restore => {
            let c = rect.center();
            let (x, y) = (c.x.round() - 4.5, c.y.round() - 2.5);
            list.stroke(
                Shape::RoundedRect(Rect::new(x, y, x + 7.0, y + 7.0), CornerRadii::uniform(1.0)),
                color,
                thin.clone(),
            );
            path.move_to(x + 2.0, y - 2.0)
                .line_to(x + 9.0, y - 2.0)
                .line_to(x + 9.0, y + 5.0);
            list.stroke(Shape::Path(path), color, thin);
        }
        Icon::Download => {
            line(&mut path, rect, &[(10.0, 3.5), (10.0, 12.5)]);
            line(&mut path, rect, &[(6.0, 8.5), (10.0, 12.5), (14.0, 8.5)]);
            line(
                &mut path,
                rect,
                &[(4.0, 13.5), (4.0, 16.0), (16.0, 16.0), (16.0, 13.5)],
            );
            list.stroke(Shape::Path(path), color, stroke);
        }
        Icon::Key => {
            let (cx, cy) = p(rect, 6.5, 10.0);
            list.stroke(
                Shape::Path(Path::circle(Point::new(cx, cy), 3.4 * s)),
                color,
                stroke.clone(),
            );
            line(&mut path, rect, &[(9.9, 10.0), (17.0, 10.0)]);
            line(&mut path, rect, &[(14.5, 10.0), (14.5, 13.0)]);
            line(&mut path, rect, &[(17.0, 10.0), (17.0, 12.5)]);
            list.stroke(Shape::Path(path), color, stroke);
        }
        Icon::PopupBlocked => {
            line(
                &mut path,
                rect,
                &[
                    (3.5, 5.0),
                    (16.5, 5.0),
                    (16.5, 15.0),
                    (3.5, 15.0),
                    (3.5, 5.0),
                ],
            );
            line(&mut path, rect, &[(3.5, 7.5), (16.5, 7.5)]);
            line(&mut path, rect, &[(8.0, 9.5), (12.0, 13.5)]);
            line(&mut path, rect, &[(12.0, 9.5), (8.0, 13.5)]);
            list.stroke(Shape::Path(path), color, stroke);
        }
        Icon::Bell => {
            line(
                &mut path,
                rect,
                &[
                    (5.0, 14.0),
                    (6.0, 12.5),
                    (6.0, 8.5),
                    (7.2, 5.6),
                    (10.0, 4.4),
                    (12.8, 5.6),
                    (14.0, 8.5),
                    (14.0, 12.5),
                    (15.0, 14.0),
                    (5.0, 14.0),
                ],
            );
            line(&mut path, rect, &[(8.5, 16.0), (11.5, 16.0)]);
            list.stroke(Shape::Path(path), color, stroke);
        }
        Icon::Speaker | Icon::SpeakerMuted => {
            // The speaker: a box and a cone, filled.
            let mut body = Path::new();
            line(
                &mut body,
                rect,
                &[
                    (3.5, 7.8),
                    (6.5, 7.8),
                    (10.2, 4.5),
                    (10.2, 15.5),
                    (6.5, 12.2),
                    (3.5, 12.2),
                ],
            );
            body.close();
            list.fill(Shape::Path(body), color);
            if icon == Icon::Speaker {
                // Two sound waves.
                let (cx, cy) = p(rect, 10.5, 10.0);
                for r in [3.2, 6.0] {
                    let mut wave = Path::new();
                    let a: f32 = 0.8;
                    wave.arc(Point::new(cx, cy), r * s, -a, 2.0 * a);
                    list.stroke(Shape::Path(wave), color, StrokeStyle::round(1.4 * s));
                }
            } else {
                line(&mut path, rect, &[(12.5, 7.5), (17.0, 12.5)]);
                line(&mut path, rect, &[(17.0, 7.5), (12.5, 12.5)]);
                list.stroke(Shape::Path(path), color, StrokeStyle::round(1.5 * s));
            }
        }
        Icon::Camera => {
            // A body and a lens cone, filled in the recording red.
            let red = Color::rgb(0xd9, 0x30, 0x25);
            let mut body = Path::new();
            line(
                &mut body,
                rect,
                &[(2.5, 6.0), (12.5, 6.0), (12.5, 14.0), (2.5, 14.0)],
            );
            body.close();
            list.fill(Shape::Path(body), red);
            let mut lens = Path::new();
            line(
                &mut lens,
                rect,
                &[(13.5, 9.0), (17.5, 6.5), (17.5, 13.5), (13.5, 11.0)],
            );
            lens.close();
            list.fill(Shape::Path(lens), red);
            let _ = color;
        }
        Icon::Microphone => {
            let red = Color::rgb(0xd9, 0x30, 0x25);
            let mut capsule = Path::new();
            line(
                &mut capsule,
                rect,
                &[(8.0, 3.0), (12.0, 3.0), (12.0, 11.0), (8.0, 11.0)],
            );
            capsule.close();
            list.fill(Shape::Path(capsule), red);
            line(
                &mut path,
                rect,
                &[
                    (5.5, 9.0),
                    (5.5, 11.0),
                    (7.5, 13.5),
                    (12.5, 13.5),
                    (14.5, 11.0),
                    (14.5, 9.0),
                ],
            );
            line(&mut path, rect, &[(10.0, 13.5), (10.0, 17.0)]);
            list.stroke(Shape::Path(path), red, StrokeStyle::round(1.4 * s));
            let _ = color;
        }
        Icon::Minus => {
            line(&mut path, rect, &[(4.5, 10.0), (15.5, 10.0)]);
            list.stroke(Shape::Path(path), color, stroke);
        }
        Icon::Folder => {
            line(
                &mut path,
                rect,
                &[
                    (3.0, 5.5),
                    (8.0, 5.5),
                    (9.6, 7.2),
                    (17.0, 7.2),
                    (17.0, 15.0),
                    (3.0, 15.0),
                    (3.0, 5.5),
                ],
            );
            list.stroke(Shape::Path(path), color, StrokeStyle::round(1.5 * s));
        }
        Icon::MoreChevrons => {
            line(&mut path, rect, &[(5.0, 6.0), (9.0, 10.0), (5.0, 14.0)]);
            line(&mut path, rect, &[(11.0, 6.0), (15.0, 10.0), (11.0, 14.0)]);
            list.stroke(Shape::Path(path), color, stroke);
        }
        Icon::FitWidth => {
            line(&mut path, rect, &[(3.0, 5.0), (3.0, 15.0)]);
            line(&mut path, rect, &[(17.0, 5.0), (17.0, 15.0)]);
            line(&mut path, rect, &[(6.0, 10.0), (14.0, 10.0)]);
            line(&mut path, rect, &[(8.5, 7.5), (6.0, 10.0), (8.5, 12.5)]);
            line(&mut path, rect, &[(11.5, 7.5), (14.0, 10.0), (11.5, 12.5)]);
            list.stroke(Shape::Path(path), color, stroke);
        }
        Icon::History => {
            let (cx, cy) = p(rect, 10.0, 10.0);
            let w = StrokeStyle::round(1.5 * s);
            list.stroke(
                Shape::Path(Path::circle(Point::new(cx, cy), 7.0 * s)),
                color,
                w.clone(),
            );
            line(&mut path, rect, &[(10.0, 5.8), (10.0, 10.0), (13.0, 12.0)]);
            list.stroke(Shape::Path(path), color, w);
        }
        Icon::Lock => {
            line(
                &mut path,
                rect,
                &[
                    (5.0, 9.0),
                    (15.0, 9.0),
                    (15.0, 16.0),
                    (5.0, 16.0),
                    (5.0, 9.0),
                ],
            );
            line(
                &mut path,
                rect,
                &[
                    (7.0, 9.0),
                    (7.0, 6.5),
                    (8.0, 4.6),
                    (10.0, 4.0),
                    (12.0, 4.6),
                    (13.0, 6.5),
                    (13.0, 9.0),
                ],
            );
            list.stroke(Shape::Path(path), color, stroke);
        }
        Icon::WindowClose => {
            let c = rect.center();
            let (x, y) = (c.x.round(), c.y.round());
            path.move_to(x - 5.0, y - 5.0).line_to(x + 5.0, y + 5.0);
            path.move_to(x + 5.0, y - 5.0).line_to(x - 5.0, y + 5.0);
            list.stroke(Shape::Path(path), color, StrokeStyle::new(1.1));
        }
    }
}
