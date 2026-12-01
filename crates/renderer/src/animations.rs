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

use std::collections::HashMap;
use std::sync::Arc;

use rustomium_base::trace::{self, Category};
use rustomium_dom::{Dom, NodeId};
use rustomium_layout::PseudoElement as LayoutPseudo;
use rustomium_style::computed::{ComputedValues, StyleLookup};
use rustomium_style::selectors::PseudoElement;
use rustomium_style::timeline::{AnimKey, AnimationEvent};

use crate::engine::Engine;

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
            return Tick::Idle;
        }
        if update.inherited {
            self.restyle_without_layout(dom, document);
            return Tick::Repaint;
        }
        // Elements without boxes (inside `display: none`) or outside the
        // painted tree change nothing on screen: no repaint.
        let patched = self.patch_animated(dom, &update.changing);
        span.arg("patched_fragments", patched);
        if patched == 0 {
            Tick::Idle
        } else {
            Tick::Repaint
        }
    }

    /// Has the next layout restyle what `update` changed: the elements
    /// whose effects started or ended and those animating (each with its
    /// descendants where its values change), or everything when the
    /// timeline cannot tell which elements changed.
    fn restyle_animated(&mut self, update: &rustomium_style::timeline::Update) {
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
        rustomium_layout::restyle_fragments(layout, dom, &mut |node, pseudo, _text, current| {
            let (old, new) = changed.get(&(node, style_pseudo(pseudo)?))?;
            let hit = Arc::ptr_eq(old, current);
            patched += usize::from(hit);
            hit.then(|| new.clone())
        });
        patched
    }

    /// Restyles the whole document (with the animations at the current
    /// time) and patches the fragments, without relayout.
    fn restyle_without_layout(&mut self, dom: &Dom, document: NodeId) {
        let new = self.resolve_styles_for_animation(dom, document);
        let Some((old, layout)) = self.styles_and_layout_mut() else {
            return;
        };
        rustomium_layout::restyle_fragments(layout, dom, &mut |node, pseudo, text, current| {
            let pseudo = style_pseudo(pseudo)?;
            let was = style_for(old, node, pseudo)?;
            if !Arc::ptr_eq(was, current) {
                // Text inside anonymous boxes or derived styles: keep.
                return None;
            }
            let _ = text;
            style_for(&new, node, pseudo).cloned()
        });
        *old = new;
    }

    /// When the timelines of this document and its frame documents need
    /// the next frame (ms on the page clock).
    pub(crate) fn animation_deadline(&self) -> Option<f64> {
        let own = self.timeline.borrow().next_frame_time();
        self.children
            .values()
            .filter_map(|c| c.engine.animation_deadline())
            .chain(own)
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
        .map(|(offset, e, text)| ScriptKeyframe {
            offset: *offset,
            easing: easing(e),
            block: Arc::new(DeclarationBlock::parse_style_attribute(text)),
        })
        .collect();
    keyframes.sort_by(|a, b| a.offset.total_cmp(&b.offset));
    let finite = |v: f64, d: f64| if v.is_finite() { v } else { d };
    ScriptAnimation {
        id: spec.id,
        target: (spec.target, pseudo),
        keyframes,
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
    }
}
