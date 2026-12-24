//! Frame-by-frame animation updates of a document (see
//! [`rustomium_style::timeline`]).
//!
//! Each animation frame advances the document timeline and redoes as
//! little as possible:
//!
//! 1. Only non-inherited paint-only properties change (`transform`,
//!    `opacity`, `background-color`, `box-shadow`, …) and no effect started
//!    or ended: the animated elements are re-sampled and their fragments
//!    patched in place (styles and transform matrices). No restyle of the
//!    rest of the document, no relayout.
//! 2. An inherited paint-only property changes (`color`, `visibility`):
//!    the document is restyled (descendants inherit the new values) and the
//!    fragments patched, without relayout.
//! 3. Otherwise (layout properties such as `width`, effects starting or
//!    ending): the next frame restyles and relays out.
//!
//! When nothing animates the timeline asks for no frames, so an idle page
//! draws nothing.
//!
//! Animations that cannot be seen are throttled (as Chrome throttles
//! offscreen and clipped animations): when a tick changes only elements
//! whose boxes paint nothing near the viewport (entirely outside it, by
//! more than a viewport; clipped out by an ancestor's overflow clip;
//! `visibility: hidden`; inside a zero-opacity or `scale(0)` subtree;
//! without boxes), nothing is repainted and no frame is sent, and the
//! next tick waits for the next keyframe, iteration or end of any
//! animation (when what keeps them invisible may change, and animation
//! events are due) instead of the next display frame. Their timeline
//! advances meanwhile, so they are right when they show: a scroll, a new
//! layout or a frame drawn for any reason ticks them again at once.
//! Animations that show only in that margin around the viewport tick a few
//! times a second: soon enough for a scroll the renderer has not heard of.

use std::collections::HashMap;
use std::sync::Arc;

use rustomium_base::trace::{self, Category};
use rustomium_dom::{Dom, NodeId};
use rustomium_layout::{FragmentPaths, PseudoElement as LayoutPseudo};
use rustomium_style::computed::{ComputedValues, StyleLookup};
use rustomium_style::selectors::PseudoElement;
use rustomium_style::timeline::{AnimKey, AnimationEvent};

use crate::engine::Engine;

/// Grows the viewport, on each side, by this fraction of its size for
/// throttling: animations of elements this close may scroll into view
/// before the renderer hears of the scroll.
const THROTTLE_MARGIN: f32 = 1.0;
/// Ink around boxes (shadows, outlines, glyph overhang), CSS px.
const THROTTLE_INK: f32 = 64.0;
/// The time between ticks when all that changes is outside the viewport,
/// but near it, ms.
const THROTTLE_NEAR_MS: f64 = 100.0;
/// Throttling is not worth it when the next keyframe is this close, ms.
const THROTTLE_MIN_MS: f64 = 50.0;

/// Animation ticks of a document wait until `until` (page ms), while the
/// layout and scroll offsets stay as they were when it was set.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Throttle {
    until: f64,
    /// Something changes near the viewport (see [`THROTTLE_NEAR_MS`]).
    near: bool,
    layouts: u64,
    scroll: (f32, f32),
    element_scroll: u64,
    viewport: (f32, f32),
}

pub(crate) fn layout_pseudo(p: Option<PseudoElement>) -> Option<Option<LayoutPseudo>> {
    Some(match p {
        None => None,
        Some(PseudoElement::Before) => Some(LayoutPseudo::Before),
        Some(PseudoElement::After) => Some(LayoutPseudo::After),
        Some(PseudoElement::Marker) => Some(LayoutPseudo::Marker),
        Some(PseudoElement::Backdrop) => Some(LayoutPseudo::Backdrop),
        _ => return None,
    })
}

fn style_pseudo(p: Option<LayoutPseudo>) -> Option<Option<PseudoElement>> {
    Some(match p {
        None => None,
        Some(LayoutPseudo::Before) => Some(PseudoElement::Before),
        Some(LayoutPseudo::After) => Some(PseudoElement::After),
        Some(LayoutPseudo::Marker) => Some(PseudoElement::Marker),
        Some(LayoutPseudo::Backdrop) => Some(PseudoElement::Backdrop),
    })
}

fn style_for(
    styles: &rustomium_style::ComputedStyles,
    node: NodeId,
    pseudo: Option<PseudoElement>,
) -> Option<&Arc<ComputedValues>> {
    let s = styles.element_styles(node)?;
    match pseudo {
        None => Some(&s.primary),
        Some(PseudoElement::Before) => s.before.as_ref(),
        Some(PseudoElement::After) => s.after.as_ref(),
        Some(PseudoElement::Marker) => s.marker.as_ref(),
        Some(PseudoElement::Backdrop) => s.backdrop.as_ref(),
        _ => None,
    }
}

/// `<tag id class>` of `n`, for traces.
fn describe(dom: &Dom, n: NodeId) -> String {
    match dom.element(n) {
        Some(e) => format!(
            "<{} id={:?} class={:?}>",
            e.local_name,
            e.attribute_ns(None, "id").unwrap_or(""),
            e.attribute_ns(None, "class").unwrap_or("")
        ),
        None => format!("{n:?}"),
    }
}

/// What a frame tick did (ordered by how much it did).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Tick {
    /// Nothing changed.
    Idle,
    /// Styles or fragments were patched: repaint.
    Repaint,
    /// The next paint restyles and relays out.
    Relayout,
}

impl Engine {
    /// Advances the timelines of this document and of its frame documents
    /// (nested at any depth; each frame engine has its own) to `now` (ms
    /// on the page clock) and updates styles and fragments for the next
    /// paint (frames paint with their parent).
    pub(crate) fn tick_animations(&mut self, dom: &Dom, document: NodeId, now: f64) -> Tick {
        let mut tick = self.tick_own_animations(dom, document, now);
        for child in self.children.values_mut() {
            if dom.contains(child.document) {
                tick = tick.max(child.engine.tick_animations(dom, child.document, now));
            }
        }
        tick
    }

    fn tick_own_animations(&mut self, dom: &Dom, document: NodeId, now: f64) -> Tick {
        let mut span = trace::span(Category::Style, "Animation tick");
        if self.timelines_moved() {
            self.timeline.borrow_mut().set_time(now);
            self.ensure_layout(dom, document);
            self.sample_timelines(dom, document);
        }
        let update = {
            let mut tl = self.timeline.borrow_mut();
            tl.set_time(now);
            tl.update()
        };
        if span.is_recording() {
            span.arg("changing", update.changing.len())
                .arg("structure_changed", update.structure_changed)
                .arg("layout", update.layout)
                .arg("inherited", update.inherited);
            if let Some((n, _)) = update.changing.first() {
                span.arg("first", describe(dom, *n));
            }
        }
        if !self.layout_is_current(dom, document) {
            // A restyle and relayout is due anyway, but it may be an
            // incremental one that only visits what the DOM changes reach:
            // the elements whose effects started or ended (a finished
            // transition's end value) or that animate layout are added to
            // it. Paint-only values of running effects are re-sampled by
            // the next tick.
            if update.structure_changed || update.layout {
                self.restyle_animated(&update);
            }
            return Tick::Relayout;
        }
        let root = dom.document_element(document);
        let body = root.and_then(|r| {
            dom.children(r)
                .find(|&c| dom.element(c).is_some_and(|e| &*e.local_name == "body"))
        });
        // The root and body backgrounds propagate to the canvas at layout.
        let touches_canvas = update
            .changing
            .iter()
            .any(|(n, _)| Some(*n) == root || Some(*n) == body);
        if update.structure_changed || update.layout || touches_canvas {
            self.restyle_animated(&update);
            return Tick::Relayout;
        }
        if update.changing.is_empty() {
            // Running effects whose values stay (or of elements the
            // timeline does not sample): nothing to do before the next
            // keyframe.
            self.throttle_animations(now, false);
            return Tick::Idle;
        }
        if update.inherited {
            self.anim_throttle = None;
            self.restyle_without_layout(dom, document, &update.changing);
            return Tick::Repaint;
        }
        // Elements without boxes (inside `display: none`) or outside the
        // painted tree change nothing on screen: no repaint.
        let patched = self.patch_animated(dom, &update.changing);
        span.arg("patched_fragments", patched);
        let keys = &update.changing;
        if patched > 0 && self.may_show(dom, document, keys, THROTTLE_MARGIN) {
            if self.may_show(dom, document, keys, 0.0) {
                self.anim_throttle = None;
            } else {
                self.throttle_animations(now, true);
            }
            return Tick::Repaint;
        }
        self.throttle_animations(now, false);
        span.arg("throttled", self.anim_throttle.is_some());
        Tick::Idle
    }

    /// Whether anything of the boxes of `keys` may show in the viewport or
    /// within `margin` of its size around it (see the module docs).
    fn may_show(&mut self, dom: &Dom, document: NodeId, keys: &[AnimKey], margin: f32) -> bool {
        let mut boxes = HashMap::new();
        {
            let tl = self.timeline.borrow();
            for &key in keys {
                let Some(pseudo) = layout_pseudo(key.1) else {
                    // Not analysed: assume it shows.
                    return true;
                };
                boxes.insert((key.0, pseudo), tl.holds(key));
            }
        }
        let (w, h) = (self.viewport.width, self.viewport.height);
        let (x, y) = self.scroll;
        let area = rustomium_layout::Rect::new(
            x - w * margin,
            y - h * margin,
            w * (1.0 + 2.0 * margin),
            h * (1.0 + 2.0 * margin),
        );
        self.ensure_layout(dom, document)
            .paints_within(dom, &boxes, area, THROTTLE_INK)
    }

    /// Makes the next tick wait for the next keyframe (or iteration, or
    /// end) of any animation, unless that is due within a few frames; no
    /// longer than [`THROTTLE_NEAR_MS`] when something changes `near` the
    /// viewport.
    fn throttle_animations(&mut self, now: f64, near: bool) {
        let mut until = self.timeline.borrow().next_keyframe_time();
        if near {
            let soon = now + THROTTLE_NEAR_MS;
            until = Some(until.map_or(soon, |t| t.min(soon)));
        }
        self.anim_throttle = match until {
            Some(t) if t <= now + THROTTLE_MIN_MS => None,
            until => Some(Throttle {
                until: until.unwrap_or(f64::INFINITY),
                near,
                layouts: self.layout_count,
                scroll: self.scroll,
                element_scroll: self.element_scroll_epoch(),
                viewport: (self.viewport.width, self.viewport.height),
            }),
        };
    }

    /// The throttle of the animation ticks, while it holds.
    fn current_throttle(&self) -> Option<f64> {
        let t = self.anim_throttle?;
        (t.layouts == self.layout_count
            && t.scroll == self.scroll
            && t.element_scroll == self.element_scroll_epoch()
            && t.viewport == (self.viewport.width, self.viewport.height))
            .then_some(t.until)
    }

    /// Ticks throttled animations at the next frame (something they
    /// depend on may have changed: a frame is being drawn anyway). Those
    /// near the viewport tick soon by themselves, and draw frames.
    pub(crate) fn wake_animations(&mut self) {
        self.anim_throttle = self.anim_throttle.filter(|t| t.near);
        for child in self.children.values_mut() {
            child.engine.wake_animations();
        }
    }

    /// Has the next layout restyle what `update` changed: the elements
    /// whose effects started or ended and those animating (each with its
    /// descendants where its values change), or everything when the
    /// timeline cannot tell which elements changed.
    pub(crate) fn restyle_animated(&mut self, update: &rustomium_style::timeline::Update) {
        if update.structure_changed && update.restyle.is_empty() {
            self.invalidate_style();
            return;
        }
        let mut seen = std::collections::HashSet::new();
        let nodes: Vec<NodeId> = update
            .restyle
            .iter()
            .chain(&update.changing)
            .map(|k| k.0)
            .filter(|&n| seen.insert(n))
            .collect();
        self.restyle_elements(nodes);
    }

    /// Re-samples `keys` and patches their styles and fragments; returns
    /// the number of fragments patched.
    fn patch_animated(&mut self, dom: &Dom, keys: &[AnimKey]) -> usize {
        let samples: Vec<(AnimKey, Arc<ComputedValues>)> = {
            let tl = self.timeline.borrow();
            keys.iter()
                .filter_map(|&key| Some((key, tl.sample(key, tl.base_of(key)?))))
                .collect()
        };
        let Some((styles, layout)) = self.styles_and_layout_mut() else {
            return 0;
        };
        let mut changed: HashMap<AnimKey, (Arc<ComputedValues>, Arc<ComputedValues>)> =
            HashMap::new();
        for (key, new) in samples {
            let Some(old) = style_for(styles, key.0, key.1).cloned() else {
                continue;
            };
            styles.set_style(key.0, key.1, new.clone());
            changed.insert(key, (old, new));
        }
        // Text fragments holding the element's values follow too (later
        // in-place patches find fragments by the values they hold).
        let mut patched = 0;
        let paths = FragmentPaths::to(dom, changed.keys().map(|k| k.0));
        rustomium_layout::restyle_fragments(
            layout,
            dom,
            Some(&paths),
            &mut |node, pseudo, _text, current| {
                let (old, new) = changed.get(&(node, style_pseudo(pseudo)?))?;
                let hit = Arc::ptr_eq(old, current);
                patched += usize::from(hit);
                hit.then(|| new.clone())
            },
        );
        patched
    }

    /// Restyles the elements of `keys` and what inherits from them (with
    /// the animations at the current time) and patches the fragments,
    /// without relayout. The other elements keep their styles, and with
    /// them their painting (see `rustomium_paint::PaintCache`).
    fn restyle_without_layout(&mut self, dom: &Dom, document: NodeId, keys: &[AnimKey]) {
        let mut nodes: Vec<NodeId> = keys.iter().map(|k| k.0).collect();
        nodes.dedup();
        let new = self.resolve_styles_for_animation(dom, document, nodes);
        let Some((old, layout)) = self.styles_and_layout_mut() else {
            return;
        };
        // (Only on the paths to what was restyled, when that is known: the
        // fragments of the rest keep their values, and their lists stay
        // shared with the kept layouts.)
        let paths = old
            .styles_epoch()
            .and_then(|e| new.changed_since(e))
            .map(|restyled| {
                let restyled = restyled.into_iter().filter(|&n| dom.contains(n));
                FragmentPaths::to(dom, restyled)
            });
        rustomium_layout::restyle_fragments(
            layout,
            dom,
            paths.as_ref(),
            &mut |node, pseudo, text, current| {
                let pseudo = style_pseudo(pseudo)?;
                let was = style_for(old, node, pseudo)?;
                if !Arc::ptr_eq(was, current) {
                    // Text inside anonymous boxes or derived styles: keep.
                    return None;
                }
                let _ = text;
                style_for(&new, node, pseudo)
                    .filter(|s| !Arc::ptr_eq(s, current))
                    .cloned()
            },
        );
        *old = new;
    }

    /// When the timelines of this document and its frame documents need
    /// the next frame (ms on the page clock).
    pub(crate) fn animation_deadline(&self) -> Option<f64> {
        let own = self.timeline.borrow().next_frame_time();
        let moved = self.timelines_moved().then(|| self.timeline.borrow().now());
        let own = match self.current_throttle() {
            Some(until) if until.is_infinite() => None,
            Some(until) => own.map(|t| t.max(until)),
            None => own,
        };
        self.children
            .values()
            .filter_map(|c| c.engine.animation_deadline())
            .chain(own)
            .chain(moved)
            .reduce(f64::min)
    }

    /// Whether every running animation of this document and its frame
    /// documents repeats forever (see `Timeline::only_endless_effects`).
    pub(crate) fn only_endless_animations(&self) -> bool {
        self.timeline.borrow().only_endless_effects()
            && self
                .children
                .values()
                .all(|c| c.engine.only_endless_animations())
    }

    /// Takes the animation events to dispatch (frame documents' too).
    pub(crate) fn take_animation_events(&self) -> Vec<AnimationEvent> {
        let mut events = self.timeline.borrow_mut().take_events();
        for child in self.children.values() {
            events.extend(child.engine.take_animation_events());
        }
        events
    }
}

impl Engine {
    /// The engine and document that show `document`, for a script's
    /// question.
    fn with_document<T>(
        &mut self,
        dom: &Dom,
        document: NodeId,
        f: impl FnOnce(&mut Engine) -> T,
    ) -> T {
        f(self.engine_for_document(dom, document))
    }

    /// The CSS animations and transitions of `document`, as scripts see
    /// them.
    pub(crate) fn css_animations(
        &mut self,
        dom: &Dom,
        document: NodeId,
    ) -> Vec<rustomium_bindings::animations::CssAnimationInfo> {
        use crate::scroll_timelines::Found;
        use rustomium_bindings::animations::{CssAnimationInfo, CssTimeline};
        use rustomium_style::animation::{AnimationDirection as Dir, AnimationFillMode as Fill};
        use rustomium_style::scroll_timeline::{TimelineRef, insets_css, range_css};
        use rustomium_style::timeline::TimelineSource;
        self.with_document(dom, document, |engine| {
            if engine.ensure_styles(dom, document).is_none() {
                return Vec::new();
            }
            let mut playing = engine.timeline.borrow().css_playing();
            playing
                .retain(|p| dom.contains(p.target.0) && dom.node_document(p.target.0) == document);
            let follows = |t: &TimelineRef| !matches!(t, TimelineRef::Auto | TimelineRef::None);
            let wanted: Vec<_> = playing
                .iter()
                .filter(|p| follows(&p.timeline))
                .map(|p| (p.target, TimelineSource::Css(p.timeline.clone())))
                .collect();
            let mut found = Vec::new();
            if !wanted.is_empty() {
                engine.ensure_layout(dom, document);
                found = engine.find_timelines(dom, document, &wanted);
            }
            let mut found = found.into_iter().map(|(f, _)| f);
            playing
                .into_iter()
                .map(|p| {
                    let timeline = if follows(&p.timeline) {
                        match found.next().flatten() {
                            None => CssTimeline::None,
                            Some(Found::Scroll(n, a)) => CssTimeline::Scroll(n, a.name()),
                            Some(Found::View(k, a, inset)) => {
                                CssTimeline::View(k.0, a.name(), insets_css(&[inset]))
                            }
                        }
                    } else if p.timeline == TimelineRef::None {
                        CssTimeline::None
                    } else {
                        CssTimeline::Document
                    };
                    CssAnimationInfo {
                        uid: p.uid,
                        target: p.target.0,
                        pseudo: match p.target.1 {
                            Some(PseudoElement::Before) => "::before",
                            Some(PseudoElement::After) => "::after",
                            _ => "",
                        },
                        transition: p.transition.is_some(),
                        name: p.name.to_string(),
                        start: p.start,
                        hold: p.hold,
                        timing: [
                            p.timing.delay,
                            p.timing.end_delay,
                            p.timing.duration,
                            p.timing.iterations,
                        ],
                        auto_duration: p.auto_duration,
                        direction: match p.timing.direction {
                            Dir::Normal => "normal",
                            Dir::Reverse => "reverse",
                            Dir::Alternate => "alternate",
                            Dir::AlternateReverse => "alternate-reverse",
                        },
                        fill: match p.timing.fill {
                            Fill::None => "none",
                            Fill::Forwards => "forwards",
                            Fill::Backwards => "backwards",
                            Fill::Both => "both",
                        },
                        easing: p.timing.easing.to_css(),
                        timeline,
                        range: (
                            range_css(&[p.range.0], false),
                            range_css(&[p.range.1], true),
                        ),
                    }
                })
                .collect()
        })
    }

    /// Start and held time of CSS animation `uid`.
    pub(crate) fn css_animation_times(
        &mut self,
        dom: &Dom,
        document: NodeId,
        uid: u64,
    ) -> Option<(Option<f64>, Option<f64>, bool)> {
        self.with_document(dom, document, |engine| {
            engine.ensure_styles(dom, document)?;
            engine.timeline.borrow().css_times(uid)
        })
    }

    /// The computed keyframes of CSS animation `uid`.
    pub(crate) fn css_keyframes(
        &mut self,
        dom: &Dom,
        document: NodeId,
        uid: u64,
    ) -> Vec<rustomium_bindings::animations::CssKeyframeInfo> {
        self.with_document(dom, document, |engine| {
            engine.ensure_styles(dom, document);
            let frames = engine.timeline.borrow().css_keyframes(uid);
            frames
                .into_iter()
                .map(|f| {
                    let all = crate::engine::computed_text(&f.style);
                    let value = |name: &str| {
                        let (_, v) = all.iter().find(|(k, _)| k == name)?;
                        Some((name.to_owned(), v.clone()))
                    };
                    rustomium_bindings::animations::CssKeyframeInfo {
                        offset: f.offset,
                        place: f
                            .place
                            .map(|(name, part)| format!("{} {}%", name.name(), part * 100.0)),
                        easing: f.easing.to_css(),
                        values: f.props.iter().filter_map(|p| value(p.name())).collect(),
                    }
                })
                .collect()
        })
    }

    /// A script plays CSS animation `uid` from now on; its clock is at
    /// `now` (see [`script_animation_on`]).
    pub(crate) fn control_css_animation(
        &mut self,
        dom: &Dom,
        document: NodeId,
        uid: u64,
        mut control: rustomium_style::timeline::Control,
        now: f64,
        silent: bool,
    ) {
        self.with_document(dom, document, |engine| {
            let mut timeline = engine.timeline.borrow_mut();
            let ahead = now - timeline.now();
            if ahead > 0.0
                && let Some(start) = control.start.as_mut()
            {
                *start -= ahead;
            }
            let target = timeline.control_css(uid, control, silent);
            drop(timeline);
            if let Some((node, _)) = target {
                engine.restyle_elements([node]);
            }
        });
    }
}

/// Converts an `element.animate()` animation from the bindings and places it
/// on the document timeline, which stands at the last frame's time
/// (`timeline_now`) while the script's clock (`spec.now`) runs on between
/// frames. The timeline itself must not move inside a task (running CSS
/// transitions and animations would advance), so the animation's start is
/// moved back by the difference instead: its current time on the timeline
/// is the one the script sees, and `getComputedStyle()` right after
/// `animate()` shows its effect.
pub(crate) fn script_animation_on(
    spec: &rustomium_bindings::compat::ScriptAnimationSpec,
    timeline_now: f64,
) -> rustomium_style::timeline::ScriptAnimation {
    let mut anim = script_animation(spec);
    let ahead = spec.now - timeline_now;
    if ahead.is_finite()
        && ahead > 0.0
        && let Some(start) = anim.start.as_mut()
    {
        *start -= ahead;
    }
    anim
}

/// Converts an `element.animate()` animation from the bindings.
pub(crate) fn script_animation(
    spec: &rustomium_bindings::compat::ScriptAnimationSpec,
) -> rustomium_style::timeline::ScriptAnimation {
    use rustomium_style::animation::{AnimationDirection, AnimationFillMode, EasingFunction};
    use rustomium_style::easing::parse_easing_str;
    use rustomium_style::properties::DeclarationBlock;
    use rustomium_style::timeline::{ScriptAnimation, ScriptKeyframe, Timing};
    let pseudo = match spec.pseudo.as_str() {
        "::before" | ":before" => Some(PseudoElement::Before),
        "::after" | ":after" => Some(PseudoElement::After),
        _ => None,
    };
    let easing = |t: &str| parse_easing_str(t).unwrap_or(EasingFunction::Linear);
    let mut keyframes: Vec<ScriptKeyframe> = spec
        .keyframes
        .iter()
        .filter(|(o, _, _)| o.is_finite())
        .map(|(offset, e, text)| (*offset, None, e, text))
        .chain(
            spec.placed_keyframes
                .iter()
                .map(|(place, e, text)| (0.0, Some(*place), e, text)),
        )
        .map(|(offset, place, e, text)| ScriptKeyframe {
            offset,
            place,
            easing: easing(e),
            block: Arc::new(DeclarationBlock::parse_style_attribute(text)),
        })
        .collect();
    keyframes.sort_by(|a, b| a.offset.total_cmp(&b.offset));
    let finite = |v: f64, d: f64| if v.is_finite() { v } else { d };
    ScriptAnimation {
        id: spec.id,
        target: (spec.target, pseudo),
        keyframes: (!spec.same_keyframes).then_some(keyframes),
        timing: Timing {
            delay: finite(spec.delay, 0.0),
            end_delay: finite(spec.end_delay, 0.0),
            duration: finite(spec.duration, 0.0).max(0.0),
            iterations: if spec.iterations.is_nan() {
                1.0
            } else {
                spec.iterations.max(0.0)
            },
            iteration_start: finite(spec.iteration_start, 0.0).max(0.0),
            direction: match spec.direction.as_str() {
                "reverse" => AnimationDirection::Reverse,
                "alternate" => AnimationDirection::Alternate,
                "alternate-reverse" => AnimationDirection::AlternateReverse,
                _ => AnimationDirection::Normal,
            },
            fill: match spec.fill.as_str() {
                "forwards" => AnimationFillMode::Forwards,
                "backwards" => AnimationFillMode::Backwards,
                "both" => AnimationFillMode::Both,
                _ => AnimationFillMode::None,
            },
            easing: easing(&spec.easing),
        },
        start: spec.start.filter(|v| v.is_finite()),
        hold: spec.hold.filter(|v| v.is_finite()),
        rate: finite(spec.rate, 1.0),
        attached: spec.attached.clone(),
        auto_duration: spec.auto_duration,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rustomium_gfx::{Color, CpuRenderer, DisplayItem, DisplayList};
    use rustomium_style::computed::StyleLookup as _;

    use super::Tick;
    use crate::incremental_tests::Page;

    const STYLE: &str = "<style>
        @keyframes p { from { opacity: .2; transform: scale(.5) } to { opacity: 1; transform: scale(1) } }
        @keyframes z { from { opacity: 0; transform: scale(0) } to { opacity: .5; transform: scale(0) } }
        @keyframes fade { from { opacity: 0 } to { opacity: 1 } }
        @keyframes dot { 0%, 25% { transform: scale(0) } 100% { transform: scale(1) } }
        .a { width: 50px; height: 50px; background: red; animation: p 1s linear infinite }
        </style>";

    /// The page started and one frame into its animations.
    fn running(body: &str) -> (Page, Tick) {
        let mut p = Page::new(&format!("{STYLE}{body}"));
        p.engine.tick_animations(&p.dom, p.document, 0.0);
        p.engine.paint(&p.dom, p.document);
        let tick = p.engine.tick_animations(&p.dom, p.document, 16.0);
        (p, tick)
    }

    #[test]
    fn animations_that_cannot_be_seen_are_throttled() {
        for (what, body) in [
            (
                "offscreen",
                "<div style='height: 5000px'></div><div class=a></div>",
            ),
            (
                "clipped",
                "<div style='overflow: hidden; height: 20px'><div style='height: 100px'></div>\
                 <div class=a></div></div>",
            ),
            ("hidden", "<div class=a style='visibility: hidden'></div>"),
            (
                "hidden ancestor",
                "<section style='visibility: hidden'><div class=a></div></section>",
            ),
            ("flattened", "<div class=a style='animation-name: z'></div>"),
            (
                "transparent ancestor",
                "<div style='opacity: 0'><div class=a></div></div>",
            ),
            (
                "no box",
                "<div style='display: none'><div class=a></div></div>",
            ),
        ] {
            let (p, tick) = running(body);
            assert_eq!(tick, Tick::Idle, "{what}");
            assert!(p.engine.anim_throttle.is_some(), "{what}");
            // The next tick is at the next iteration, not the next frame
            // (never, for elements without boxes: they have no
            // animations).
            let next = p.engine.animation_deadline();
            assert!(next.is_none_or(|t| t == 1000.0), "{what}: {next:?}");
        }
    }

    /// A page with a `filter` on each of many pictures (news sites) filters
    /// them once: repaints take the results kept.
    #[test]
    fn many_filtered_elements_are_filtered_once() {
        let _lock = crate::svg::lock_filter_results();
        fn images(list: &DisplayList, out: &mut Vec<u64>) {
            for item in list.items() {
                match item {
                    DisplayItem::Image { image, .. } => out.push(image.id()),
                    DisplayItem::List(l) => images(l, out),
                    _ => {}
                }
            }
        }
        let mut p = Page::new(&format!(
            "<style>i {{ display: inline-block; width: 20px; height: 20px;
                         background: linear-gradient(red, blue); filter: brightness(.9) }}</style>{}",
            "<i></i>".repeat(200)
        ));
        let mut paint = || {
            p.engine.paint_cache.clear();
            let mut out = Vec::new();
            images(&p.engine.paint(&p.dom, p.document).list, &mut out);
            out
        };
        let first = paint();
        assert_eq!(first.len(), 200);
        assert_eq!(paint(), first);
    }

    /// A page-sized `backdrop-filter` over a small animation: only the part
    /// of the backdrop that changed is filtered again, and the page looks
    /// the same as with everything filtered.
    #[test]
    fn a_blurred_overlay_filters_only_what_changed_under_it() {
        let _lock = crate::svg::lock_filter_results();
        fn images(list: &DisplayList, out: &mut Vec<u32>) {
            for item in list.items() {
                match item {
                    DisplayItem::Image { image, .. } => out.push(image.width() * image.height()),
                    DisplayItem::List(l) => images(l, out),
                    _ => {}
                }
            }
        }
        for filter in [
            "blur(3px)",
            "blur(5px) saturate(1.5) brightness(.8)",
            "invert(1)",
        ] {
            for scale in [1.0, 1.5] {
                let mut p = Page::new(&format!(
                    "{STYLE}<style>body {{ margin: 0 }}
                     .o {{ position: fixed; inset: 0; background: rgba(0, 0, 0, .3);
                           backdrop-filter: {filter} }}</style>
                     <p>Some text around it, some text around it</p>
                     <div style='margin: 40.3px 0 0 60.7px'><div class=a></div></div>
                     <p style='color: green'>More text under it</p>
                     <div style='margin: 300px 0 0 640px'><div class=a></div></div>
                     <div class=o></div>"
                ));
                p.engine.viewport.scale = scale;
                p.engine.tick_animations(&p.dom, p.document, 0.0);
                p.engine.paint(&p.dom, p.document);
                for now in [100.0, 350.0, 900.0] {
                    let what = format!("{filter} at {scale}, {now} ms");
                    p.engine.tick_animations(&p.dom, p.document, now);
                    let part = p.engine.paint(&p.dom, p.document);
                    let mut sizes = Vec::new();
                    images(&part.list, &mut sizes);
                    assert_eq!(sizes.len(), 3, "{what}: the old result and two parts");
                    assert!((sizes[1] + sizes[2]) * 4 < sizes[0], "{what}: {sizes:?}");
                    crate::svg::forget_filter_results();
                    p.engine.paint_cache.clear();
                    let whole = p.engine.paint(&p.dom, p.document);
                    let mut sizes = Vec::new();
                    images(&whole.list, &mut sizes);
                    assert_eq!(sizes.len(), 1, "{what}: filtered as a whole");
                    let draw = |list: &DisplayList| {
                        let (w, h) = ((800.0 * scale) as u32, (600.0 * scale) as u32);
                        CpuRenderer::new()
                            .render(list, w, h, scale, Color::WHITE)
                            .data
                    };
                    let (a, b) = (draw(&part.list), draw(&whole.list));
                    let worst = a.iter().zip(&b).map(|(a, b)| a.abs_diff(*b)).max();
                    assert!(worst <= Some(1), "{what}: off by {worst:?}");
                    p.engine.tick_animations(&p.dom, p.document, now + 1.0);
                    p.engine.paint(&p.dom, p.document);
                }
            }
        }
    }

    /// An animation in a large filtered element filters only around what
    /// moves, also when a box in it comes or goes, with the pixels of
    /// filtering all of it.
    #[test]
    fn animations_in_a_filtered_element_filter_only_around_them() {
        let _lock = crate::svg::lock_filter_results();
        fn images(list: &DisplayList, out: &mut Vec<u32>) {
            for item in list.items() {
                match item {
                    DisplayItem::Image { image, .. } => out.push(image.width() * image.height()),
                    DisplayItem::List(l) => images(l, out),
                    _ => {}
                }
            }
        }
        for filter in [
            "drop-shadow(3px -4px 5px rgba(0, 0, 0, .4))",
            "blur(3px)",
            "sepia(1) drop-shadow(0 0 2px red)",
        ] {
            for scale in [1.0, 1.5] {
                let mut p = Page::new(&format!(
                    "{STYLE}<style>body {{ margin: 0 }}
                     .o {{ margin: 20.3px; filter: {filter} }}</style>
                     <div class=o><p>Some text in it, some text in it</p>
                     <div style='margin: 40.3px 0 0 60.7px'><div class=a></div></div>
                     <p id=more style='display: none; width: 9em; color: green'>More</p>
                     <div style='margin: 300px 0 0 640px'><div class=a></div></div>
                     <p style='position: absolute; left: 0; top: 540px'>The last</p></div>"
                ));
                p.engine.viewport.scale = scale;
                p.engine.tick_animations(&p.dom, p.document, 0.0);
                p.engine.paint(&p.dom, p.document);
                let more = p.id("more");
                for (now, position) in [(100.0, "none"), (350.0, "absolute"), (900.0, "none")] {
                    let what = format!("{filter} at {scale}, {now} ms");
                    let style = match position {
                        "none" => "display: none".into(),
                        p => format!("position: {p}; left: 300px; top: 200px; color: green"),
                    };
                    p.engine.tick_animations(&p.dom, p.document, now);
                    p.dom.set_attribute(more, "style", &style);
                    let part = p.engine.paint(&p.dom, p.document);
                    let mut sizes = Vec::new();
                    images(&part.list, &mut sizes);
                    assert!(sizes.len() >= 2, "{what}: the old result and parts");
                    assert!(
                        sizes[1..].iter().sum::<u32>() * 3 < sizes[0],
                        "{what}: {sizes:?}"
                    );
                    crate::svg::forget_filter_results();
                    p.engine.paint_cache.clear();
                    let whole = p.engine.paint(&p.dom, p.document);
                    let mut sizes = Vec::new();
                    images(&whole.list, &mut sizes);
                    assert_eq!(sizes.len(), 1, "{what}: filtered as a whole");
                    let draw = |list: &DisplayList| {
                        let (w, h) = ((800.0 * scale) as u32, (600.0 * scale) as u32);
                        CpuRenderer::new()
                            .render(list, w, h, scale, Color::WHITE)
                            .data
                    };
                    let (a, b) = (draw(&part.list), draw(&whole.list));
                    let worst = a.iter().zip(&b).map(|(a, b)| a.abs_diff(*b)).max();
                    assert!(worst <= Some(1), "{what}: off by {worst:?}");
                }
            }
        }
    }

    /// A filtered backdrop is kept while what is under the box is the same,
    /// and made again when that, or the box, changes.
    #[test]
    fn an_unchanged_backdrop_is_not_filtered_again() {
        let _lock = crate::svg::lock_filter_results();
        fn images(list: &DisplayList, out: &mut Vec<u64>) {
            for item in list.items() {
                match item {
                    DisplayItem::Image { image, .. } => out.push(image.id()),
                    DisplayItem::List(l) => images(l, out),
                    _ => {}
                }
            }
        }
        let mut p = Page::new(
            "<style>body { margin: 0 }
             #o { position: fixed; left: 0; top: 0; width: 200px; height: 30px;
                  color: red; backdrop-filter: blur(3px) }</style>
             <p id=under>Some text under it</p><div id=o></div>
             <p id=far style='margin-top: 300px'>Text elsewhere</p>",
        );
        let filtered = |p: &mut Page| {
            let list = p.engine.paint(&p.dom, p.document).list;
            // (What a paint that keeps nothing gives.)
            let mut kept = std::mem::take(&mut p.engine.paint_cache);
            crate::svg::forget_filter_results();
            let whole = p.engine.paint(&p.dom, p.document).list;
            std::mem::swap(&mut p.engine.paint_cache, &mut kept);
            let draw = |l: &DisplayList| {
                CpuRenderer::new()
                    .render(l, 800, 600, 1.0, Color::WHITE)
                    .data
            };
            assert_eq!(draw(&list), draw(&whole));
            let mut ids = Vec::new();
            images(&list, &mut ids);
            assert_eq!(ids.len(), 1, "one filtered backdrop");
            ids[0]
        };
        let first = filtered(&mut p);
        let (far, under, o) = (p.id("far"), p.id("under"), p.id("o"));
        p.dom
            .set_attribute(far, "style", "margin-top: 300px; color: blue");
        assert_eq!(filtered(&mut p), first, "changed elsewhere");
        p.dom.set_attribute(under, "style", "color: lime");
        let second = filtered(&mut p);
        assert_ne!(second, first, "changed under it");
        p.dom
            .set_attribute(o, "style", "backdrop-filter: blur(6px)");
        let third = filtered(&mut p);
        assert_ne!(third, second, "another filter");
        p.dom.set_attribute(o, "style", "width: 180px");
        assert_ne!(filtered(&mut p), third, "another size");
    }

    /// The colour of a link animates: only it and what inherits from it
    /// get new styles, the same as a restyle of everything gives.
    #[test]
    fn inherited_animations_restyle_only_their_subtree() {
        let (mut p, tick) = running(
            "<style>@keyframes c { from { color: rgb(200, 0, 0) } to { color: rgb(0, 0, 200) } }
             #a { animation: c 1s linear infinite }</style>
             <p id=before>x</p><div id=a><span id=in>y</span></div><p id=after>z</p>",
        );
        assert_eq!(tick, Tick::Repaint);
        let find = |p: &Page, id: &str| {
            p.dom
                .descendants(p.document)
                .find(|&n| {
                    p.dom
                        .element(n)
                        .is_some_and(|e| e.attribute_ns(None, "id") == Some(id))
                })
                .expect("in the page")
        };
        let ids = ["before", "after", "a", "in"].map(|id| find(&p, id));
        let styles = |p: &mut Page| {
            let (s, _) = p.engine.styles_and_layout_mut().expect("styled");
            ids.map(|n| s.element_styles(n).expect("styled").primary.clone())
        };
        let old = styles(&mut p);
        let tick = p.engine.tick_animations(&p.dom, p.document, 500.0);
        assert_eq!(tick, Tick::Repaint);
        let new = styles(&mut p);
        let same = |i: usize| Arc::ptr_eq(&old[i], &new[i]);
        assert!(same(0) && same(1), "the others keep their styles");
        assert!(!same(2) && !same(3), "the subtree is restyled");
        assert_eq!(new[2].color, new[3].color);
        let full = p.engine.resolve_all_styles(&p.dom, p.document);
        for (n, new) in ids.iter().zip(&new) {
            let full = &full.element_styles(*n).expect("styled").primary;
            assert_eq!(full.color, new.color);
        }
    }

    #[test]
    fn animations_that_may_show_are_not_throttled() {
        for (what, body) in [
            ("visible", "<div class=a></div>"),
            (
                "fading in from transparent",
                "<div class=a style='animation-name: fade'></div>",
            ),
            (
                "visible child of a hidden box",
                "<div class=a style='visibility: hidden'><p style='visibility: visible'>x</p></div>",
            ),
        ] {
            let (p, tick) = running(body);
            assert_eq!(tick, Tick::Repaint, "{what}");
            assert!(p.engine.anim_throttle.is_none(), "{what}");
            assert_eq!(p.engine.animation_deadline(), Some(16.0), "{what}");
        }
    }

    #[test]
    fn animations_near_the_viewport_tick_a_few_times_a_second() {
        let (mut p, tick) = running("<div style='height: 1000px'></div><div class=a></div>");
        assert_eq!(tick, Tick::Repaint);
        assert_eq!(p.engine.animation_deadline(), Some(116.0));
        // Drawing that does not wake them.
        p.engine.wake_animations();
        assert_eq!(p.engine.animation_deadline(), Some(116.0));
        let tick = p.engine.tick_animations(&p.dom, p.document, 116.0);
        assert_eq!(tick, Tick::Repaint);
        assert_eq!(p.engine.animation_deadline(), Some(216.0));
        // At the end of an iteration at the latest.
        p.engine.tick_animations(&p.dom, p.document, 930.0);
        assert_eq!(p.engine.animation_deadline(), Some(1000.0));
        // Scrolled to: at every frame.
        p.engine.scroll = (0.0, 600.0);
        assert_eq!(p.engine.animation_deadline(), Some(930.0));
        p.engine.tick_animations(&p.dom, p.document, 946.0);
        assert_eq!(p.engine.animation_deadline(), Some(946.0));
    }

    #[test]
    fn throttled_animations_tick_again_when_scrolled_to() {
        let (mut p, tick) = running("<div style='height: 5000px'></div><div class=a></div>");
        assert_eq!(tick, Tick::Idle);
        assert_eq!(p.engine.animation_deadline(), Some(1000.0));
        // Scrolled to: the next frame ticks it, and it is repainted.
        p.engine.scroll = (0.0, 4800.0);
        assert_eq!(p.engine.animation_deadline(), Some(16.0));
        let tick = p.engine.tick_animations(&p.dom, p.document, 32.0);
        assert_eq!(tick, Tick::Repaint);
        // At the next keyframe an animation kept invisible is looked at
        // again (and its iteration events are due).
        let (mut p, _) = running("<div class=a style='visibility: hidden'></div>");
        let tick = p.engine.tick_animations(&p.dom, p.document, 1000.0);
        assert_eq!(tick, Tick::Idle);
        assert_eq!(p.engine.animation_deadline(), Some(2000.0));
        // Kept at scale(0) by its own animation for a quarter of each
        // iteration (the pulsating dot): ticked again when that ends.
        let (mut p, tick) = running("<div class=a style='animation-name: dot'></div>");
        assert_eq!(tick, Tick::Idle);
        assert_eq!(p.engine.animation_deadline(), Some(250.0));
        let tick = p.engine.tick_animations(&p.dom, p.document, 266.0);
        assert_eq!(tick, Tick::Repaint);
        assert_eq!(p.engine.animation_deadline(), Some(266.0));
    }

    /// Animations along the document's scrolling: they stand where it
    /// does, ask for no frames of their own, and one after a scroll.
    #[test]
    fn scroll_driven_animations_follow_the_scroll_offset() {
        let mut p = Page::new(
            "<style>body { margin: 0 }
             @keyframes o { from { opacity: 0 } to { opacity: 1 } }
             @keyframes w { from { width: 100px } to { width: 200px } }
             @keyframes e { entry 0% { opacity: 0 } entry 100% { opacity: 1 } }
             #a { height: 10px; animation: o linear both; animation-timeline: scroll() }
             #b { height: 10px; animation: w linear both; animation-timeline: scroll(root) }
             #c { height: 100px; margin-top: 780px; animation: e linear both; animation-timeline: view() }
             #d { height: 10px; animation: o linear; animation-timeline: --none }
             </style><div id=a></div><div id=b></div><div id=c></div><div id=d></div>
             <div style='height: 690px'></div>",
        );
        let ids = ["a", "b", "c", "d"].map(|n| p.id(n));
        let read = |p: &mut Page, i: usize, name: &str| {
            p.engine
                .computed_style_property(&p.dom, p.document, ids[i], None, name, false)
                .unwrap()
        };
        // (No effect before the first frame.)
        assert_eq!(read(&mut p, 0, "opacity"), "1");
        p.engine.tick_animations(&p.dom, p.document, 16.0);
        assert_eq!(read(&mut p, 0, "opacity"), "0");
        assert_eq!(read(&mut p, 1, "width"), "100px");
        assert_eq!(read(&mut p, 3, "opacity"), "1");
        assert_eq!(p.engine.animation_deadline(), None);
        // The document is 1600 px high, the viewport 600.
        p.engine.scroll = (0.0, 250.0);
        assert_eq!(p.engine.animation_deadline(), Some(16.0));
        p.engine.tick_animations(&p.dom, p.document, 32.0);
        assert_eq!(read(&mut p, 0, "opacity"), "0.25");
        assert_eq!(read(&mut p, 1, "width"), "125px");
        // `#c` begins at 800: half in when 250 is scrolled.
        assert_eq!(read(&mut p, 2, "opacity"), "0.5");
        assert_eq!(p.engine.animation_deadline(), None);
        p.engine.scroll = (0.0, 1000.0);
        p.engine.tick_animations(&p.dom, p.document, 48.0);
        assert_eq!(read(&mut p, 0, "opacity"), "1");
        assert_eq!(read(&mut p, 2, "opacity"), "1");
    }
}
