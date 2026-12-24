//! Web Animations (<https://drafts.csswg.org/web-animations-1/>): the
//! page side is `animations.js`, loaded at the first use; the effects run
//! on the engine's timeline ([`crate::ViewHost::set_script_animation`]).
//! Here are the CSS animations and transitions as scripts see them.

use oxide_js::vm::{CallCtx, JsResult, Value, Vm};
use rustomium_dom::NodeId;
use rustomium_style::timeline::Control;

/// The page side.
pub(crate) const ANIMATIONS_PRELUDE: &str = include_str!("animations.js");

/// The globals it defines.
pub(crate) const GLOBALS: &[&str] = &[
    "AnimationTimeline",
    "DocumentTimeline",
    "ScrollTimeline",
    "ViewTimeline",
    "AnimationEffect",
    "KeyframeEffect",
    "Animation",
    "CSSAnimation",
    "CSSTransition",
    "AnimationPlaybackEvent",
];

/// The timeline of a CSS animation.
#[derive(Debug, Clone, PartialEq)]
pub enum CssTimeline {
    /// The document's.
    Document,
    /// None (`none`, or a name nothing has).
    None,
    /// A scroll progress timeline: its source (`None`: the document) and
    /// axis.
    Scroll(Option<NodeId>, &'static str),
    /// A view progress timeline: subject, axis, inset.
    View(NodeId, &'static str, String),
}

/// A CSS animation or transition.
#[derive(Debug, Clone)]
pub struct CssAnimationInfo {
    /// Its identity.
    pub uid: u64,
    /// Its element.
    pub target: NodeId,
    /// `"::before"`, `"::after"` or empty.
    pub pseudo: &'static str,
    /// Whether it is a transition (`name`: its property).
    pub transition: bool,
    /// The name of the animation.
    pub name: String,
    /// Timeline time of the start.
    pub start: Option<f64>,
    /// The time held.
    pub hold: Option<f64>,
    /// Delay, end delay, duration (ms), iterations.
    pub timing: [f64; 4],
    /// The duration is `auto`.
    pub auto_duration: bool,
    /// `direction`.
    pub direction: &'static str,
    /// `fill`.
    pub fill: &'static str,
    /// The effect's easing.
    pub easing: String,
    /// Its timeline.
    pub timeline: CssTimeline,
    /// Start and end of the attachment range.
    pub range: (String, String),
}

/// A keyframe of a CSS animation or transition.
#[derive(Debug, Clone)]
pub struct CssKeyframeInfo {
    /// The offset.
    pub offset: f64,
    /// In a named range instead (`entry 25%`).
    pub place: Option<String>,
    /// The easing to the next.
    pub easing: String,
    /// The properties and their computed values.
    pub values: Vec<(String, String)>,
}

/// Asks the host about the current document.
fn ask<T>(
    vm: &Vm,
    f: impl FnOnce(&dyn crate::ViewHost, &rustomium_dom::Dom, NodeId) -> T,
) -> Option<T> {
    let host = crate::view::host_of(vm)?;
    let document = crate::view::document(vm)?;
    let env = crate::state::env(vm);
    let dom = env.dom.borrow();
    Some(f(&*host, &dom, document))
}

fn opt(v: Option<f64>) -> Value {
    v.map_or(Value::Null, Value::Number)
}

/// `N.cssAnimations()`: `[[uid, target, pseudo, is a transition, name,
/// start, hold, [delay, endDelay, duration, iterations, direction, fill,
/// easing, duration is auto], timeline, rangeStart, rangeEnd], …]`; the
/// timeline is `true` (the document's), `null` or `[source or subject,
/// axis, inset]`.
fn n_css_animations(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let list = ask(vm, |h, dom, doc| h.css_animations(dom, doc)).unwrap_or_default();
    let mut out = Vec::with_capacity(list.len());
    for a in list {
        let target = Value::Object(crate::rt::wrap::wrap_node(vm, a.target));
        let [delay, end_delay, duration, iterations] = a.timing.map(Value::Number);
        let timing = Value::Object(vm.new_array(vec![
            delay,
            end_delay,
            duration,
            iterations,
            Value::str(a.direction),
            Value::str(a.fill),
            Value::str(&a.easing),
            Value::Bool(a.auto_duration),
        ]));
        let timeline = match a.timeline {
            CssTimeline::Document => Value::Bool(true),
            CssTimeline::None => Value::Null,
            CssTimeline::Scroll(node, axis) => {
                let node = node.map_or(Value::Null, |n| {
                    Value::Object(crate::rt::wrap::wrap_node(vm, n))
                });
                Value::Object(vm.new_array(vec![node, Value::str(axis)]))
            }
            CssTimeline::View(node, axis, inset) => {
                let node = Value::Object(crate::rt::wrap::wrap_node(vm, node));
                Value::Object(vm.new_array(vec![node, Value::str(axis), Value::str(&inset)]))
            }
        };
        let item = vm.new_array(vec![
            Value::Number(a.uid as f64),
            target,
            Value::str(a.pseudo),
            Value::Bool(a.transition),
            Value::str(&a.name),
            opt(a.start),
            opt(a.hold),
            timing,
            timeline,
            Value::str(&a.range.0),
            Value::str(&a.range.1),
        ]);
        out.push(Value::Object(item));
    }
    Ok(Value::Object(vm.new_array(out)))
}

/// `N.cssAnimationTimes(uid)`: `[start, hold, paused by style]`, or `undefined` when it is
/// gone.
fn n_css_animation_times(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let uid = vm.to_number(&c.arg(0))? as u64;
    let times = ask(vm, |h, dom, doc| h.css_animation_times(dom, doc, uid)).flatten();
    Ok(match times {
        Some((start, hold, paused)) => {
            Value::Object(vm.new_array(vec![opt(start), opt(hold), Value::Bool(paused)]))
        }
        None => Value::Undefined,
    })
}

/// `N.cssKeyframes(uid)`: `[[offset or place, easing, name, value, name,
/// value, …], …]`.
fn n_css_keyframes(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let uid = vm.to_number(&c.arg(0))? as u64;
    let frames = ask(vm, |h, dom, doc| h.css_keyframes(dom, doc, uid)).unwrap_or_default();
    let mut out = Vec::with_capacity(frames.len());
    for f in frames {
        let mut item = vec![
            f.place.map_or(Value::Number(f.offset), |p| Value::str(&p)),
            Value::str(&f.easing),
        ];
        for (name, value) in f.values {
            item.push(Value::str(&name));
            item.push(Value::str(&value));
        }
        out.push(Value::Object(vm.new_array(item)));
    }
    Ok(Value::Object(vm.new_array(out)))
}

/// `N.controlCss(uid, start, hold, rate, state, now)`: `state` is 0 to play
/// it so, 1 to cancel it, 2 when a script animation takes its place.
fn n_control_css(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let uid = vm.to_number(&c.arg(0))? as u64;
    let mut time = |v: Value| match v {
        Value::Null | Value::Undefined => Ok(None),
        v => vm.to_number(&v).map(|n| Some(n).filter(|n| n.is_finite())),
    };
    let (start, hold) = (time(c.arg(1))?, time(c.arg(2))?);
    let rate = time(c.arg(3))?.unwrap_or(1.0);
    let state = time(c.arg(4))?.unwrap_or(0.0);
    let now = time(c.arg(5))?.unwrap_or(0.0);
    let control = Control {
        start,
        hold,
        rate,
        idle: state != 0.0,
        seen: now,
    };
    ask(vm, |h, dom, doc| {
        h.control_css_animation(dom, doc, uid, control, state == 2.0)
    });
    Ok(Value::Undefined)
}

/// `N.clockOrigin()`: the time origin of the window on the page's clock,
/// which is the engine's (ms).
fn n_clock_origin(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Number(crate::dom::events::clock_origin(vm)))
}

/// `N.easing(text)`: the easing as CSS writes it (`undefined`: it is none);
/// `N.easing(text, progress, before)`: its output.
fn n_easing(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let text = vm.to_string(&c.arg(0))?.to_rust_string();
    let Some(easing) = rustomium_style::easing::parse_easing_str(&text) else {
        return Ok(Value::Undefined);
    };
    Ok(match c.arg(1) {
        Value::Undefined => Value::str(&easing.to_css()),
        at => {
            let at = vm.to_number(&at)?;
            Value::Number(easing.evaluate(at, c.arg(2).to_boolean()))
        }
    })
}

/// Runs [`ANIMATIONS_PRELUDE`] in the current realm.
pub(crate) fn install_animations_prelude(vm: &mut Vm) {
    let mut natives = crate::compat::ANIMATION_NATIVES.to_vec();
    natives.extend([
        (
            "cssAnimations",
            0,
            n_css_animations as oxide_js::vm::NativeFn,
        ),
        ("cssAnimationTimes", 1, n_css_animation_times),
        ("cssKeyframes", 1, n_css_keyframes),
        ("controlCss", 6, n_control_css),
        ("easing", 3, n_easing),
        ("clockOrigin", 0, n_clock_origin),
    ]);
    crate::view::run_prelude_module(vm, "rustomium:animations", ANIMATIONS_PRELUDE, &natives);
}
