//! Web-compatibility additions: small Web APIs that real sites assume
//! exist (`new Image()`, `Blob`, `performance.timing`, `element.animate()`,
//! SVG element members, `<img>` load state, ...). The API is written in
//! JavaScript ([`COMPAT_PRELUDE`]); the natives here expose embedder state
//! it needs.

use oxide_js::vm::{CallCtx, JsResult, Value, Vm};
use rustomium_dom::NodeId;
use rustomium_style::scroll_timeline::{
    Axis, RangeBound, RangeName, script_inset, script_place, script_range,
};
use rustomium_style::timeline::TimelineSource;

/// The script-facing implementation, in JavaScript.
pub const COMPAT_PRELUDE: &str = include_str!("compat.js");

/// `N.imageStatus(img)`: `undefined` while the image of an `<img>` has no
/// resource or is loading, else `[loaded, naturalWidth, naturalHeight]`
/// (see [`crate::ViewHost::image_status`]).
fn n_image_status(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(node) = crate::rt::wrap::node_of_value(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let Some(host) = crate::view::host_of(vm) else {
        return Ok(Value::Undefined);
    };
    Ok(match crate::view::image_status_now(vm, &*host, node) {
        None => Value::Undefined,
        Some((loaded, w, h)) => Value::Object(vm.new_array(vec![
            Value::Bool(loaded),
            Value::Number(w),
            Value::Number(h),
        ])),
    })
}

/// `N.setCssom(style, base, text)`: records the CSSOM text of a `<style>`
/// element's sheet (created from text content `base`); `text === null`
/// clears it.
fn n_set_cssom(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(node) = crate::rt::wrap::node_of_value(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let value = match c.arg(2) {
        Value::Null | Value::Undefined => None,
        t => {
            let base = vm.to_string(&c.arg(1))?.to_rust_string();
            let text = vm.to_string(&t)?.to_rust_string();
            Some((base, text))
        }
    };
    crate::dom::node::with_dom_mut(vm, |d| {
        if d.contains(node) {
            d.set_style_cssom_text(node, value);
        }
    });
    Ok(Value::Undefined)
}

/// `N.linkSheetEpoch()`: changes whenever the embedder records the
/// stylesheet text of a `<link>` (see [`n_link_sheet_text`]).
fn n_link_sheet_epoch(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let v = crate::state::env(vm).dom.borrow().link_sheets_epoch();
    Ok(Value::Number((v % (1 << 52)) as f64))
}

/// `N.linkSheetText(link)`: the text of the stylesheet loaded for a
/// `<link>` element, `null` while none is (its CSSOM rules).
fn n_link_sheet_text(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(node) = crate::rt::wrap::node_of_value(vm, &c.arg(0)) else {
        return Ok(Value::Null);
    };
    let text = crate::state::env(vm)
        .dom
        .borrow()
        .link_sheet_text(node)
        .map(str::to_owned);
    Ok(text.map_or(Value::Null, |t| Value::str(&t)))
}

/// `N.svgPath(d, distance, what)`: of SVG path data, the length (`what` 0)
/// or the x (1) or y (2) of the point at `distance` (`null`: no path).
pub(crate) fn n_svg_path(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let d = vm.to_string(&c.arg(0))?.to_rust_string();
    let distance = vm.to_number(&c.arg(1))?;
    let what = vm.to_number(&c.arg(2))?;
    let (length, at) = rustomium_canvas::svg_path_measure(&d, distance);
    Ok(match (what as u8, at) {
        (0, _) => Value::Number(length),
        (_, None) => Value::Null,
        (1, Some((x, _))) => Value::Number(x),
        (_, Some((_, y))) => Value::Number(y),
    })
}

/// `N.domVersion()`: the DOM version (changes with every mutation), for
/// caches in the compat layer.
pub(crate) fn n_dom_version(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let v = crate::state::env(vm).dom.borrow().version();
    Ok(Value::Number((v % (1 << 52)) as f64))
}

/// An `element.animate()` animation handed to the embedder's document
/// timeline (see [`crate::ViewHost::set_script_animation`]). Times are in
/// ms on the page clock (not `performance.now()`, whose origin is earlier).
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptAnimationSpec {
    /// Script-side identity.
    pub id: u64,
    /// The target element.
    pub target: NodeId,
    /// `"::before"`, `"::after"` or empty.
    pub pseudo: String,
    /// Keyframes: (computed offset, easing text, declarations text).
    pub keyframes: Vec<(f64, String, String)>,
    /// The keyframes are those it has already.
    pub same_keyframes: bool,
    /// Those in a named range of a view timeline: (range, fraction of it),
    /// easing text, declarations text.
    pub placed_keyframes: Vec<((RangeName, f64), String, String)>,
    /// `delay`.
    pub delay: f64,
    /// `endDelay`.
    pub end_delay: f64,
    /// `duration`.
    pub duration: f64,
    /// `iterations` (may be infinite).
    pub iterations: f64,
    /// `iterationStart`.
    pub iteration_start: f64,
    /// `direction` keyword.
    pub direction: String,
    /// `fill` keyword.
    pub fill: String,
    /// The effect's easing text.
    pub easing: String,
    /// Start time, or `None` while held.
    pub start: Option<f64>,
    /// Held current time (paused / finished).
    pub hold: Option<f64>,
    /// Playback rate.
    pub rate: f64,
    /// The page clock when the script made the change: the document
    /// timeline is at least this far (the script's clock runs on between
    /// frames, so `start` can be later than the last frame's time).
    pub now: f64,
    /// The progress timeline it is attached to, and the range (`None`: the
    /// document's timeline). Times are percentages then.
    pub attached: Option<(TimelineSource, (RangeBound, RangeBound))>,
    /// `duration` is `auto`.
    pub auto_duration: bool,
}

fn num_arg(vm: &mut Vm, v: &Value) -> JsResult<f64> {
    vm.to_number(v)
}

fn opt_num(vm: &mut Vm, v: &Value) -> JsResult<Option<f64>> {
    Ok(match v {
        Value::Null | Value::Undefined => None,
        v => Some(vm.to_number(v)?),
    })
}

fn str_arg(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

/// Reads element `i` of a JS array.
fn index(vm: &mut Vm, arr: &Value, i: u32) -> JsResult<Value> {
    match arr {
        Value::Object(o) => vm.get(*o, &oxide_js::vm::PropertyKey::from(i), arr),
        _ => Ok(Value::Undefined),
    }
}

/// A script's progress timeline: `[subject or source, axis, inset]`, the
/// inset (CSS text) only of a view timeline.
fn timeline_arg(vm: &mut Vm, v: &Value) -> JsResult<Option<TimelineSource>> {
    let at = index(vm, v, 0)?;
    let node = crate::rt::wrap::node_of_value(vm, &at);
    let axis = index(vm, v, 1)?;
    let axis = Axis::from_name(&str_arg(vm, &axis)?).unwrap_or_default();
    Ok(match index(vm, v, 2)? {
        Value::Undefined => Some(TimelineSource::Scroll(node, axis)),
        inset => {
            let inset = script_inset(&str_arg(vm, &inset)?);
            node.map(|n| TimelineSource::View(n, axis, inset))
        }
    })
}

/// `N.timelineProgress(timeline, rangeStart, rangeEnd)`: `[offset, start,
/// end, …]` of a progress timeline in px of scrolling (`undefined`: it is
/// inactive), then the start and end of the attachment range, and whether
/// the scroller stands at an end.
fn n_timeline_progress(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let source = timeline_arg(vm, &c.arg(0))?;
    let mut bound = |i: usize| match c.arg(i) {
        Value::Undefined => Ok(None),
        v => str_arg(vm, &v).map(|t| script_range(&t, i == 2)),
    };
    let range = (bound(1)?, bound(2)?);
    let (Some(source), Some(host)) = (source, crate::view::host_of(vm)) else {
        return Ok(Value::Undefined);
    };
    let at = crate::view::document(vm).and_then(|document| {
        let env = crate::state::env(vm);
        let dom = env.dom.borrow();
        host.timeline_progress(&dom, document, source)
    });
    Ok(match at {
        Some(p) => {
            let span = p.attachment(&range.0, &range.1);
            Value::Object(vm.new_array(vec![
                Value::Number(p.offset),
                Value::Number(p.range.0),
                Value::Number(p.range.1),
                Value::Number(span.0),
                Value::Number(span.1),
                Value::Bool(p.at_boundary()),
            ]))
        }
        None => Value::Undefined,
    })
}

/// `N.nearestScroller(element)`: the scroll container it scrolls in
/// (`null`: the document).
fn n_nearest_scroller(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let node = crate::rt::wrap::node_of_value(vm, &c.arg(0));
    let (Some(node), Some(host)) = (node, crate::view::host_of(vm)) else {
        return Ok(Value::Null);
    };
    let at = crate::view::document(vm).and_then(|document| {
        let env = crate::state::env(vm);
        let dom = env.dom.borrow();
        host.nearest_scroller(&dom, document, node)
    });
    Ok(match at {
        Some(n) => Value::Object(crate::rt::wrap::wrap_node(vm, n)),
        None => Value::Null,
    })
}

/// `N.setAnimation(id, target, pseudo, frames, timing, start, hold, rate,
/// now, attached)`: `frames` is `[[offset, easing, cssText], …]` (an offset
/// can be text: `entry 25%`; `undefined`: as before), `timing` is `[delay, endDelay, duration,
/// iterations, iterationStart, direction, fill, easing]`; on a progress
/// timeline `attached` is `[timeline, rangeStart, rangeEnd, duration is
/// auto]`.
fn n_set_animation(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(target) = crate::rt::wrap::node_of_value(vm, &c.arg(1)) else {
        return Ok(Value::Undefined);
    };
    let Some(host) = crate::view::host_of(vm) else {
        return Ok(Value::Undefined);
    };
    let id = num_arg(vm, &c.arg(0))?;
    let pseudo = str_arg(vm, &c.arg(2))?;
    let frames = c.arg(3);
    let len = match &frames {
        Value::Object(o) => {
            let l = vm.get(
                *o,
                &oxide_js::vm::PropertyKey::from_static("length"),
                &frames,
            )?;
            vm.to_number(&l)?.clamp(0.0, 1000.0) as u32
        }
        _ => 0,
    };
    let (mut keyframes, mut placed_keyframes) = (Vec::new(), Vec::new());
    for i in 0..len {
        let f = index(vm, &frames, i)?;
        let o = index(vm, &f, 0)?;
        let e = index(vm, &f, 1)?;
        let t = index(vm, &f, 2)?;
        let place = match &o {
            Value::String(s) => script_place(&s.to_rust_string()),
            _ => None,
        };
        let offset = num_arg(vm, &o)?;
        let easing = str_arg(vm, &e)?;
        let text = str_arg(vm, &t)?;
        if text.len() > 64 * 1024 {
            continue;
        }
        match place {
            Some(place) => placed_keyframes.push((place, easing, text)),
            None => keyframes.push((offset, easing, text)),
        }
    }
    let timing = c.arg(4);
    let mut tv = Vec::new();
    for i in 0..8 {
        tv.push(index(vm, &timing, i)?);
    }
    let on = c.arg(9);
    let (mut attached, mut auto_duration) = (None, false);
    if matches!(on, Value::Object(_)) {
        let timeline = index(vm, &on, 0)?;
        let source = timeline_arg(vm, &timeline)?.unwrap_or(TimelineSource::Scroll(None, Axis::X));
        let (start, end) = (index(vm, &on, 1)?, index(vm, &on, 2)?);
        let range = (
            script_range(&str_arg(vm, &start)?, false),
            script_range(&str_arg(vm, &end)?, true),
        );
        attached = Some((source, range));
        let auto = index(vm, &on, 3)?;
        auto_duration = matches!(auto, Value::Bool(true));
    }
    let spec = ScriptAnimationSpec {
        id: id as u64,
        target,
        pseudo,
        keyframes,
        same_keyframes: matches!(frames, Value::Undefined),
        placed_keyframes,
        delay: num_arg(vm, &tv[0])?,
        end_delay: num_arg(vm, &tv[1])?,
        duration: num_arg(vm, &tv[2])?,
        iterations: num_arg(vm, &tv[3])?,
        iteration_start: num_arg(vm, &tv[4])?,
        direction: str_arg(vm, &tv[5])?,
        fill: str_arg(vm, &tv[6])?,
        easing: str_arg(vm, &tv[7])?,
        start: opt_num(vm, &c.arg(5))?,
        hold: opt_num(vm, &c.arg(6))?,
        rate: num_arg(vm, &c.arg(7))?,
        // The script's animation time (compat.js `animationNow`), else
        // the clock.
        now: match opt_num(vm, &c.arg(8))? {
            Some(t) if t.is_finite() => t,
            _ => crate::dom::events::clock(vm),
        },
        attached,
        auto_duration,
    };
    host.set_script_animation(spec);
    Ok(Value::Undefined)
}

/// `N.removeAnimation(id)`.
fn n_remove_animation(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = num_arg(vm, &c.arg(0))?;
    if let Some(host) = crate::view::host_of(vm) {
        host.remove_script_animation(id as u64);
    }
    Ok(Value::Undefined)
}

/// `N.objectUrl(url, minted)`: `URL.createObjectURL` returned `url`
/// (`minted`), or `URL.revokeObjectURL(url)` was called (see
/// [`crate::workers::note_object_url`]).
fn n_object_url(_vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Value::String(s) = c.arg(0) {
        let minted = c.arg(1).to_boolean();
        crate::workers::note_object_url(&s.to_rust_string(), minted);
    }
    Ok(Value::Undefined)
}

/// `N.stepMark(name)`: a `performance.mark()` of the page, for the timed
/// step windows of benchmarks (see [`rustomium_base::steps`]).
pub(crate) fn n_step_mark(_vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Value::String(s) = c.arg(0) {
        rustomium_base::steps::mark(&s.to_rust_string());
    }
    Ok(Value::Undefined)
}

/// `N.uaData()`: the User-Agent Client Hints of the user-agent string as
/// JSON (`null`: it claims no Chrome version, so there are none).
fn n_ua_data(_vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    use rustomium_base::client_hints as ch;
    let ua = rustomium_base::user_agent();
    let (Some(brands), Some(full)) = (ch::brands(&ua, false), ch::brands(&ua, true)) else {
        return Ok(Value::Null);
    };
    let list = |l: &[ch::Brand]| {
        l.iter()
            .map(|b| serde_json::json!({ "brand": b.brand, "version": b.version }))
            .collect::<Vec<_>>()
    };
    let chrome = full
        .iter()
        .find(|b| b.brand == "Chromium")
        .map_or(String::new(), |b| b.version.clone());
    let json = serde_json::json!({
        "brands": list(&brands),
        "fullVersionList": list(&full),
        "platform": ch::platform(),
        "platformVersion": ch::platform_version(),
        "architecture": ch::architecture(),
        "bitness": ch::bitness(),
        "uaFullVersion": chrome,
        "formFactors": ["Desktop"],
    });
    Ok(Value::str(&json.to_string()))
}

/// The natives of the engine's timeline (for `animations.js`).
pub(crate) const ANIMATION_NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("setAnimation", 8, n_set_animation),
    ("timelineProgress", 3, n_timeline_progress),
    ("nearestScroller", 1, n_nearest_scroller),
    ("removeAnimation", 1, n_remove_animation),
];

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("objectUrl", 2, n_object_url),
    ("uaData", 0, n_ua_data),
    ("beacon", 0, crate::loadtiming::n_beacon),
    ("stepMark", 1, n_step_mark),
    ("imageStatus", 1, n_image_status),
    ("setCssom", 3, n_set_cssom),
    ("cssPropertyRule", 1, crate::view::n_css_property_rule),
    ("fontDescriptor", 2, crate::fonts::n_descriptor),
    ("lazyGlobal", 3, crate::view::n_lazy_global),
    ("cssSplitRules", 2, crate::cssom_rules::n_css_split_rules),
    ("cssBlockStart", 1, crate::cssom_rules::n_css_block_start),
    ("cssSelector", 3, crate::cssom_text::n_css_selector),
    ("cssMediaList", 1, crate::cssom_text::n_css_media_list),
    ("domVersion", 0, n_dom_version),
    ("svgPath", 3, n_svg_path),
    ("linkSheetEpoch", 0, n_link_sheet_epoch),
    ("linkSheetText", 1, n_link_sheet_text),
    ("setHook", 2, crate::view::n_set_hook),
    ("dispatch", 2, crate::view::n_dispatch),
    ("trusted", 1, crate::view::n_trusted),
    ("registerRealmHook", 2, crate::frames::n_register_realm_hook),
    ("nonce", 1, crate::csp::n_nonce),
    ("setNonce", 2, crate::csp::n_set_nonce),
    ("styleRefused", 1, crate::csp::n_style_refused),
    ("lazySvg", 0, crate::workers::lazy::n_lazy_svg),
    ("htmlMembers", 0, crate::dom::svg::n_html_members),
];

/// Runs [`COMPAT_PRELUDE`] in the current realm.
pub(crate) fn install_compat_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:compat", COMPAT_PRELUDE, NATIVES);
}
