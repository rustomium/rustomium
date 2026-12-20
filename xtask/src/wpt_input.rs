//! User input for WPT runs: `test_driver.click()`, `send_keys()` and
//! `action_sequence()` (and `set_permission()`, queued the same way).
//!
//! The runner's `testdriver-vendor.js` queues each request as flat steps
//! in viewport coordinates (pointer moves, button and key presses, wheel
//! turns, tick boundaries). Between tasks, [`pump`] takes the next request
//! and performs it the way the renderer handles input from the browser
//! (`crates/renderer/src/renderer.rs` and `forms_input.rs`): hit testing
//! (inert content passes the event to its nearest non-inert ancestor),
//! pointer capture, boundary events, trusted pointer, mouse, keyboard and
//! input events through [`Page::dispatch_input`], focus on press and
//! sequential focus navigation, light dismiss and `Escape`, text control
//! editing, keyboard activation and implicit submission, and editing of
//! editable content (`editInput`). Then it settles the request's promise.

use rustomium_dom::{Dom, NodeId};
use rustomium_forms::{Editor, Widget, owner, types, value, widget};
use rustomium_script::{InitValue, Page, ScrollSnap, ViewHost};
use serde_json::Value;

use crate::wpt_serve::WptView;

/// Double clicks: presses at most this far apart (ms of page time, px).
const DOUBLE_CLICK_MS: f64 = 500.0;
const DOUBLE_CLICK_PX: f64 = 4.0;
/// Animation frames during `pause()` ticks: every 16 ms (as `wpt::drive`).
const FRAME_MS: f64 = 16.0;
/// How long transient user activation lasts (as in the renderer).
const ACTIVATION_DURATION: std::time::Duration = std::time::Duration::from_secs(5);

/// The input devices' state, kept across requests (WebDriver's input
/// state).
#[derive(Debug, Default)]
pub(crate) struct InputState {
    /// The pointer position (viewport coordinates).
    pointer: Option<(f64, f64)>,
    /// The delta of the move being dispatched (`movementX`/`movementY`).
    movement: (f64, f64),
    /// The element under the pointer.
    hover: Option<NodeId>,
    /// The element being pressed (`:active`).
    active: Option<NodeId>,
    /// Pressed buttons (`MouseEvent.buttons` bits).
    buttons: u16,
    /// The target of the last press, for the `click` after the release.
    press_target: Option<NodeId>,
    /// `pointerdown` was canceled: no compatibility mouse events until the
    /// release (Pointer Events §11.1).
    prevent_mouse: bool,
    /// The last click: button, page time, position and count.
    last_click: Option<(i16, f64, f64, f64, u32)>,
    /// Pressed modifier keys (`Shift`, `Control`, `Alt`, `Meta`).
    modifiers: Vec<String>,
    /// The text control being edited and its value when editing began
    /// (`change` fires when it loses the focus or on Enter).
    editing: Option<(NodeId, String)>,
    /// The last interaction was with a pointer (`:focus-visible`).
    pointer_modality: bool,
    /// The `pointerType` of the pointer events being dispatched.
    pointer_type: String,
    /// Touch input sources (`action_sequence()` sources of `pointerType`
    /// "touch", by source id): position, touching, contact id.
    touches: Vec<(String, (f64, f64), bool, u64)>,
    /// Contact ids handed out so far.
    touch_contacts: u64,
    /// The compatibility mouse events of a tap are being dispatched: no
    /// pointer events (the touch contact had its own), no capture.
    compat_mouse: bool,
    /// When the page last got transient user activation (a press or a
    /// key down; HTML "activation triggering input event").
    activation: Option<std::time::Instant>,
    /// The page has had user activation (sticky activation).
    sticky: bool,
    /// Activation-triggering input events so far.
    pub(crate) activations: u64,
}

impl InputState {
    fn modifier(&self, name: &str) -> bool {
        self.modifiers.iter().any(|m| m == name)
    }

    /// Records an activation-triggering input event.
    pub(crate) fn activate(&mut self) {
        self.activations += 1;
        self.activation = Some(std::time::Instant::now());
        self.sticky = true;
    }

    /// Whether the page has transient user activation (consuming it
    /// when `consume`).
    pub(crate) fn transient_activation(&mut self, consume: bool) -> bool {
        let active = self
            .activation
            .is_some_and(|t| t.elapsed() < ACTIVATION_DURATION);
        if consume {
            self.activation = None;
        }
        active
    }

    /// Whether the page has had user activation.
    pub(crate) fn sticky_activation(&self) -> bool {
        self.sticky
    }

    /// Whether a newly focused element shows a focus indicator.
    pub(crate) fn focus_visible(&self) -> bool {
        !self.pointer_modality
    }
}

/// Performs the next queued input request of the page, if any; returns
/// whether one was performed.
pub(crate) fn pump(page: &mut Page, view: &WptView) -> bool {
    let request = page.with_vm(|vm| {
        let realm = vm.realm;
        let v = vm
            .eval_script_in(
                "typeof __rustomium_input === 'object' ? __rustomium_input.take() : ''",
                realm,
            )
            .ok()?;
        let s = rustomium_bindings::rt::conv::dom_string(vm, &v, false).ok()?;
        (!s.is_empty()).then_some(s)
    });
    let Some(request) = request else {
        return false;
    };
    let Ok(request) = serde_json::from_str::<Value>(&request) else {
        return false;
    };
    let id = request["id"].as_u64().unwrap_or(0);
    let mut value = Value::Null;
    let error = match request["steps"].as_array() {
        Some(steps) => perform(page, view, steps, &mut value).err(),
        None => Some("malformed input request".to_owned()),
    };
    let error = match error {
        Some(e) => serde_json::to_string(&e).unwrap_or_else(|_| "\"error\"".into()),
        None => "null".into(),
    };
    let _ = page.eval(&format!("__rustomium_input.done({id}, {error}, {value})"));
    true
}

fn perform(
    page: &mut Page,
    view: &WptView,
    steps: &[Value],
    value: &mut Value,
) -> Result<(), String> {
    for step in steps {
        if page.is_halted() {
            return Err("the page stopped".into());
        }
        let num = |k: &str| step[k].as_f64().unwrap_or(0.0);
        let text = |k: &str| step[k].as_str().unwrap_or("").to_owned();
        if let Some(t) = step["pointerType"].as_str() {
            view.input.borrow_mut().pointer_type = t.to_owned();
        }
        let kind = step["t"].as_str().unwrap_or("");
        if step["pointerType"].as_str() == Some("touch") && matches!(kind, "move" | "down" | "up") {
            let src = step["src"].as_str().unwrap_or("default");
            touch_step(page, view, src, kind, num("x"), num("y"));
            sync_state(view);
            continue;
        }
        match kind {
            "move" => pointer_move(page, view, num("x"), num("y")),
            "down" => button(page, view, true, num("button") as i16),
            "up" => button(page, view, false, num("button") as i16),
            "kdown" => key(
                page,
                view,
                true,
                &text("key"),
                &text("code"),
                num("location"),
            ),
            "kup" => key(
                page,
                view,
                false,
                &text("key"),
                &text("code"),
                num("location"),
            ),
            "wheel" => wheel(page, view, num("x"), num("y"), num("dx"), num("dy")),
            "tick" => {
                // The tasks the actions queued run between ticks; a tick
                // lasts as long as its longest action, with the animation
                // frames due in that time (scroll events, `pause()`).
                let ms = num("ms");
                let end = page.time() + ms.max(0.0);
                let mut t = page.time() + FRAME_MS;
                while t <= end && page.has_animation_frame_callbacks() {
                    page.run_virtual(t);
                    page.run_animation_frame(t);
                    view.tick_animations(page);
                    page.update_resize_observations();
                    page.update_intersection_observations();
                    t += FRAME_MS;
                }
                page.set_time(end.max(page.time()));
                page.run_virtual(end);
            }
            // `test_driver.set_permission()` (not input; queued alike so it
            // takes effect in order with the page's tasks).
            "permission" => view.set_permission(&text("name"), &text("state")),
            // `test_driver`'s WebAuthn commands: their result is the
            // request's value.
            "webauthn" => *value = view.webauthn_command(step)?,
            other => return Err(format!("unknown input step {other:?}")),
        }
        sync_state(view);
    }
    page.run_virtual(page.time());
    Ok(())
}

// ---------------------------------------------------------------- helpers

/// The `MouseEvent.button` value's `buttons` bit.
fn button_bit(button: i16) -> u16 {
    match button {
        0 => 1,
        1 => 4,
        2 => 2,
        3 => 8,
        4 => 16,
        _ => 0,
    }
}

/// The element under a viewport point: the hit node, its parent element
/// for text, and the nearest non-inert ancestor of inert content (as the
/// renderer's `Document::element_at`).
fn element_at(page: &Page, view: &WptView, x: f64, y: f64) -> Option<NodeId> {
    // While the pointer is locked every mouse event goes to the lock
    // target (Pointer Lock 2.0 §4).
    if let Some(t) = page.with_dom(|dom, _| dom.pointer_lock_element()) {
        return Some(t);
    }
    let (sx, sy) = view.scroll_offset();
    page.with_dom(|dom, document| {
        let n = view.hit_test(dom, document, x + sx, y + sy)?;
        let mut n = if dom.element(n).is_some() {
            n
        } else {
            dom.parent_element(n)?
        };
        while dom.is_inert(n) {
            n = dom.parent_element(n)?;
        }
        Some(n)
    })
}

/// Inclusive ancestor elements of `n`, from `n` up.
fn element_chain(page: &Page, n: Option<NodeId>) -> Vec<NodeId> {
    let Some(n) = n else { return Vec::new() };
    page.with_dom(|dom, _| {
        if !dom.contains(n) {
            return Vec::new();
        }
        std::iter::once(n)
            .chain(dom.ancestors(n))
            .filter(|&a| dom.element(a).is_some())
            .collect()
    })
}

/// Init members of mouse and pointer events at viewport point (x, y).
fn mouse_init(
    page: &Page,
    view: &WptView,
    target: NodeId,
    (x, y): (f64, f64),
    button: i16,
    detail: u32,
    related: Option<NodeId>,
) -> Vec<(&'static str, InitValue)> {
    let state = view.input.borrow();
    let pointer_type = state.pointer_type.as_str();
    let (sx, sy) = view.scroll_offset();
    let padding = page.with_dom(|dom, document| {
        view.element_metrics(dom, document, target)
            .and_then(|m| m.padding_box)
    });
    let (ox, oy) = padding.map_or((x, y), |p| (x + sx - p.x, y + sy - p.y));
    let n = InitValue::Number;
    let b = InitValue::Bool;
    vec![
        ("clientX", n(x)),
        ("clientY", n(y)),
        ("screenX", n(x)),
        ("screenY", n(y)),
        ("pageX", n(x + sx)),
        ("pageY", n(y + sy)),
        ("offsetX", n(ox)),
        ("offsetY", n(oy)),
        ("button", n(f64::from(button))),
        ("buttons", n(f64::from(state.buttons))),
        ("detail", n(f64::from(detail))),
        ("ctrlKey", b(state.modifier("Control"))),
        ("shiftKey", b(state.modifier("Shift"))),
        ("altKey", b(state.modifier("Alt"))),
        ("metaKey", b(state.modifier("Meta"))),
        ("relatedTarget", InitValue::Node(related)),
        ("movementX", n(state.movement.0)),
        ("movementY", n(state.movement.1)),
        ("pointerId", n(1.0)),
        (
            "pointerType",
            InitValue::Str(if pointer_type.is_empty() {
                "mouse".into()
            } else {
                pointer_type.to_owned()
            }),
        ),
        ("isPrimary", b(true)),
        ("width", n(1.0)),
        ("height", n(1.0)),
        ("pressure", n(if state.buttons != 0 { 0.5 } else { 0.0 })),
    ]
}

/// The hover / active / focus state for style (`:hover`, `:active`,
/// `:focus-visible`).
fn sync_state(view: &WptView) {
    let (hover, active) = {
        let s = view.input.borrow();
        (s.hover, s.active)
    };
    view.layout_host().set_pointer_state(hover, active);
}

/// Dispatches a trusted input event (pointer events not while the
/// compatibility mouse events of a tap are dispatched); returns `false`
/// if canceled.
fn dispatch(
    page: &mut Page,
    view: &WptView,
    target: NodeId,
    ty: &str,
    init: &[(&'static str, InitValue)],
) -> bool {
    if ty.starts_with("pointer") && view.input.borrow().compat_mouse {
        return true;
    }
    page.dispatch_input(target, ty, init)
}

/// Pointer capture processing before a pointer event over `hit`: the
/// capture target, if the pointer is captured.
fn capture_target(
    page: &mut Page,
    view: &WptView,
    hit: Option<NodeId>,
    release: bool,
) -> Option<NodeId> {
    if view.input.borrow().compat_mouse {
        return None;
    }
    let (probe, pos) = {
        let s = view.input.borrow();
        (hit.or(s.hover), s.pointer.unwrap_or((0.0, 0.0)))
    };
    let init = mouse_init(page, view, probe?, pos, 0, 0, None);
    page.process_pointer_capture(&init, release)
}

/// Boundary events for the pointer moving onto `target`.
fn boundary(page: &mut Page, view: &WptView, target: Option<NodeId>) {
    let (old, pos) = {
        let s = view.input.borrow();
        (s.hover, s.pointer.unwrap_or((0.0, 0.0)))
    };
    if target == old {
        return;
    }
    // `:hover` follows before the boundary events (as in the renderer).
    let active = view.input.borrow().active;
    view.layout_host().set_pointer_state(target, active);
    let old_chain = element_chain(page, old);
    let new_chain = element_chain(page, target);
    let fire = |page: &mut Page, n: NodeId, ty: &str, related: Option<NodeId>| {
        let init = mouse_init(page, view, n, pos, 0, 0, related);
        dispatch(page, view, n, ty, &init);
    };
    if let Some(&o) = old_chain.first() {
        fire(page, o, "pointerout", target);
        fire(page, o, "mouseout", target);
        for &a in old_chain.iter().filter(|a| !new_chain.contains(a)) {
            fire(page, a, "pointerleave", target);
            fire(page, a, "mouseleave", target);
        }
    }
    if let Some(&t) = new_chain.first() {
        fire(page, t, "pointerover", old);
        fire(page, t, "mouseover", old);
        for &a in new_chain.iter().rev().filter(|a| !old_chain.contains(a)) {
            fire(page, a, "pointerenter", old);
            fire(page, a, "mouseenter", old);
        }
    }
    view.input.borrow_mut().hover = target;
}

// ---------------------------------------------------------------- pointer

fn pointer_move(page: &mut Page, view: &WptView, x: f64, y: f64) {
    let movement = {
        let mut s = view.input.borrow_mut();
        let m = s.pointer.map_or((0.0, 0.0), |(ox, oy)| (x - ox, y - oy));
        s.pointer = Some((x, y));
        m
    };
    // Locked: the move goes to the lock target, without boundary events.
    if let Some(t) = page.with_dom(|dom, _| dom.pointer_lock_element()) {
        view.input.borrow_mut().movement = movement;
        let init = mouse_init(page, view, t, (x, y), 0, 0, None);
        view.input.borrow_mut().movement = (0.0, 0.0);
        dispatch(page, view, t, "pointermove", &init);
        dispatch(page, view, t, "mousemove", &init);
        return;
    }
    let hit = element_at(page, view, x, y);
    let target = capture_target(page, view, hit, false).or(hit);
    let chain = element_chain(page, target);
    boundary(page, view, target);
    // A target that boundary event listeners removed passes the move to
    // its nearest ancestor still in the document.
    let target = page.with_dom(|dom, _| {
        chain
            .iter()
            .copied()
            .find(|&n| dom.contains(n) && dom.is_connected(n))
    });
    if let Some(t) = target {
        view.input.borrow_mut().movement = movement;
        let init = mouse_init(page, view, t, (x, y), 0, 0, None);
        view.input.borrow_mut().movement = (0.0, 0.0);
        let prevent = view.input.borrow().prevent_mouse;
        dispatch(page, view, t, "pointermove", &init);
        if !prevent {
            dispatch(page, view, t, "mousemove", &init);
        }
    }
}

fn button(page: &mut Page, view: &WptView, down: bool, button: i16) {
    let pos = {
        let mut s = view.input.borrow_mut();
        s.pointer_modality = true;
        if down {
            // A mouse press activates the page (pointerdown of a mouse).
            s.activate();
            s.buttons |= button_bit(button);
        } else {
            s.buttons &= !button_bit(button);
        }
        s.pointer.unwrap_or((0.0, 0.0))
    };
    let hit = element_at(page, view, pos.0, pos.1);
    if button == 0 {
        view.input.borrow_mut().active = if down { hit } else { None };
        // `:active` changes before the press / release events.
        sync_state(view);
    }
    let captured = capture_target(page, view, hit, false);
    let Some(target) = captured.or(hit) else {
        return;
    };
    // Boundary events first when the element under the pointer changed
    // (it moved, or the last one was removed).
    boundary(page, view, Some(target));
    let detail = if down {
        press_count(page, view, pos, button)
    } else {
        0
    };
    let init = mouse_init(page, view, target, pos, button, detail.max(1), None);
    if down {
        let p = dispatch(page, view, target, "pointerdown", &init);
        if button == 0 {
            page.call_hook("lightDismiss", &[InitValue::Node(Some(target))]);
        }
        let m = if p {
            dispatch(page, view, target, "mousedown", &init)
        } else {
            view.input.borrow_mut().prevent_mouse = true;
            true
        };
        if m && button == 0 {
            change_on_blur(page, view, Some(target));
            page.focus_at(Some(target));
        }
        view.input.borrow_mut().press_target = Some(target);
        return;
    }
    dispatch(page, view, target, "pointerup", &init);
    let after = capture_target(page, view, hit, true);
    if captured.is_some() && after.is_none() {
        boundary(page, view, hit);
    }
    let prevent = std::mem::take(&mut view.input.borrow_mut().prevent_mouse);
    if !prevent {
        dispatch(page, view, target, "mouseup", &init);
    }
    // `click` goes to the nearest common inclusive ancestor of the press
    // and release targets (UI Events §3.5).
    let pressed = view.input.borrow_mut().press_target.take();
    let Some(pressed) = pressed else { return };
    let common = page.with_dom(|dom, _| {
        if !dom.contains(pressed) || !dom.contains(target) {
            return None;
        }
        std::iter::once(pressed)
            .chain(dom.ancestors(pressed))
            .find(|&a| a == target || dom.ancestors(target).any(|t| t == a))
    });
    let Some(common) = common else { return };
    let count = click_count(page, view, pos, button);
    let init = mouse_init(page, view, common, pos, button, count, None);
    match button {
        0 => {
            // A link is followed like the browser's renderer does (frames
            // and same-document navigations; the runner has no top-level
            // navigation).
            if dispatch(page, view, common, "click", &init) {
                let _ = page.follow_link(common, None);
            }
            if count == 2 {
                dispatch(page, view, common, "dblclick", &init);
            }
        }
        2 => {
            dispatch(page, view, common, "contextmenu", &init);
            dispatch(page, view, common, "auxclick", &init);
        }
        _ => {
            dispatch(page, view, common, "auxclick", &init);
        }
    }
}

// ---------------------------------------------------------------- touch

/// A step of a touch input source (as the renderer's `touch`): the
/// page's `touchInput` hook dispatches pointer and touch events and pans;
/// a tap then gets the compatibility mouse events and `click`.
fn touch_step(page: &mut Page, view: &WptView, src: &str, kind: &str, x: f64, y: f64) {
    let (phase, id, (x, y)) = {
        let mut s = view.input.borrow_mut();
        let i = match s.touches.iter().position(|t| t.0 == src) {
            Some(i) => i,
            None => {
                s.touches.push((src.to_owned(), (0.0, 0.0), false, 0));
                s.touches.len() - 1
            }
        };
        let next = s.touch_contacts + 1;
        let t = &mut s.touches[i];
        let phase = match kind {
            "move" => {
                t.1 = (x, y);
                if !t.2 {
                    return;
                }
                "move"
            }
            "down" => {
                if t.2 {
                    return;
                }
                t.2 = true;
                t.3 = next;
                "start"
            }
            _ => {
                if !t.2 {
                    return;
                }
                t.2 = false;
                "end"
            }
        };
        let r = (phase, t.3, t.1);
        if phase == "start" {
            s.touch_contacts = next;
        }
        r
    };
    // (Activation-triggering input: the end of a touch.)
    if phase == "end" {
        view.input.borrow_mut().activate();
    }
    let hit = element_at(page, view, x, y);
    let (sx, sy) = view.scroll_offset();
    let (ctrl, shift, alt, meta) = {
        let s = view.input.borrow();
        (
            s.modifier("Control"),
            s.modifier("Shift"),
            s.modifier("Alt"),
            s.modifier("Meta"),
        )
    };
    let n = InitValue::Number;
    let args = [
        InitValue::Str(phase.into()),
        n(id as f64),
        InitValue::Node(hit),
        n(x),
        n(y),
        n(x + sx),
        n(y + sy),
        InitValue::Bool(ctrl),
        InitValue::Bool(shift),
        InitValue::Bool(alt),
        InitValue::Bool(meta),
    ];
    if !page.call_hook("touchInput", &args).unwrap_or(false) {
        return;
    }
    let mouse = page.call_hook("touchTapMouse", &[]).unwrap_or(true);
    // The compatibility mouse events (Touch Events §8): a move there, a
    // press and a release, then `click` (the release's).
    // Taps are single clicks (no `dblclick`).
    let (saved, last_click) = {
        let mut s = view.input.borrow_mut();
        s.compat_mouse = true;
        (
            std::mem::replace(&mut s.pointer_type, "touch".into()),
            s.last_click.take(),
        )
    };
    if mouse {
        pointer_move(page, view, x, y);
        button(page, view, true, 0);
        button(page, view, false, 0);
    } else {
        // `click` only (`pointerdown` was canceled).
        if let Some(t) = element_at(page, view, x, y) {
            let init = mouse_init(page, view, t, (x, y), 0, 1, None);
            if page.dispatch_input(t, "click", &init) {
                let _ = page.follow_link(t, None);
            }
        }
    }
    let mut s = view.input.borrow_mut();
    s.compat_mouse = false;
    s.pointer_type = saved;
    s.last_click = last_click;
}

/// The click count a press of `button` at `pos` has (double and triple
/// clicks).
fn press_count(page: &Page, view: &WptView, pos: (f64, f64), button: i16) -> u32 {
    match view.input.borrow().last_click {
        Some((b, at, x, y, n))
            if b == button
                && page.time() - at < DOUBLE_CLICK_MS
                && (x - pos.0).abs() <= DOUBLE_CLICK_PX
                && (y - pos.1).abs() <= DOUBLE_CLICK_PX =>
        {
            n + 1
        }
        _ => 1,
    }
}

/// Counts a click of `button` at `pos`; returns its click count.
fn click_count(page: &Page, view: &WptView, pos: (f64, f64), button: i16) -> u32 {
    let count = press_count(page, view, pos, button);
    view.input.borrow_mut().last_click = Some((button, page.time(), pos.0, pos.1, count));
    count
}

fn wheel(page: &mut Page, view: &WptView, x: f64, y: f64, dx: f64, dy: f64) {
    if view.input.borrow().pointer != Some((x, y)) {
        pointer_move(page, view, x, y);
    }
    let Some(target) = element_at(page, view, x, y) else {
        return;
    };
    let mut init = mouse_init(page, view, target, (x, y), 0, 0, None);
    init.push(("deltaX", InitValue::Number(dx)));
    init.push(("deltaY", InitValue::Number(dy)));
    init.push(("deltaZ", InitValue::Number(0.0)));
    init.push(("deltaMode", InitValue::Number(0.0)));
    if !page.dispatch_input(target, "wheel", &init) {
        return;
    }
    // The default action: the innermost scroller under the pointer that
    // can move that way, else the document.
    let scrolled = page.with_dom(|dom, document| {
        let mut n = Some(target);
        while let Some(el) = n {
            if let Some(m) = view.element_metrics(dom, document, el)
                && let Some(p) = m.padding_box
                && dom.element(el).is_some()
            {
                let (ox, oy) = m.scroll_offset;
                let (w, h) = m.scroll_size;
                let can_x = (dx > 0.0 && ox + p.width < w) || (dx < 0.0 && ox > 0.0);
                let can_y = (dy > 0.0 && oy + p.height < h) || (dy < 0.0 && oy > 0.0);
                let scroller = view
                    .computed_style_property(dom, document, el, None, "overflow-y", false)
                    .is_some_and(|v| v == "auto" || v == "scroll")
                    || view
                        .computed_style_property(dom, document, el, None, "overflow-x", false)
                        .is_some_and(|v| v == "auto" || v == "scroll");
                if scroller && (can_x || can_y) && dom.parent_element(el).is_some() {
                    view.scroll_element(
                        dom,
                        document,
                        el,
                        ox + dx,
                        oy + dy,
                        ScrollSnap::Directional,
                    );
                    return Some(el);
                }
            }
            n = dom.parent_element(el);
        }
        let (sx, sy) = view.scroll_offset();
        view.scroll_to(dom, document, sx + dx, sy + dy, ScrollSnap::Directional);
        ((sx, sy) != view.scroll_offset()).then_some(document)
    });
    match scrolled {
        Some(n) if page.with_dom(|_, d| d != n) => page.dispatch_simple_event(n, "scroll", false),
        Some(_) => page.notify_scrolled(),
        None => {}
    }
}

// ---------------------------------------------------------------- keys

/// `KeyboardEvent.keyCode` of a key (US layout).
fn key_code(key: &str) -> u32 {
    let mut chars = key.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return match c {
            'a'..='z' => u32::from(c.to_ascii_uppercase()),
            'A'..='Z' | '0'..='9' => u32::from(c),
            ' ' => 32,
            ';' | ':' => 186,
            '=' | '+' => 187,
            ',' | '<' => 188,
            '-' | '_' => 189,
            '.' | '>' => 190,
            '/' | '?' => 191,
            '`' | '~' => 192,
            '[' | '{' => 219,
            '\\' | '|' => 220,
            ']' | '}' => 221,
            '\'' | '"' => 222,
            ')' => 48,
            '!' => 49,
            '@' => 50,
            '#' => 51,
            '$' => 52,
            '%' => 53,
            '^' => 54,
            '&' => 55,
            '*' => 56,
            '(' => 57,
            _ => 0,
        };
    }
    match key {
        "Backspace" => 8,
        "Tab" => 9,
        "Enter" => 13,
        "Shift" => 16,
        "Control" => 17,
        "Alt" => 18,
        "Pause" => 19,
        "Escape" => 27,
        "PageUp" => 33,
        "PageDown" => 34,
        "End" => 35,
        "Home" => 36,
        "ArrowLeft" => 37,
        "ArrowUp" => 38,
        "ArrowRight" => 39,
        "ArrowDown" => 40,
        "Insert" => 45,
        "Delete" => 46,
        "Meta" => 91,
        f if f.len() > 1 && f.starts_with('F') => f[1..].parse::<u32>().map_or(0, |n| 111 + n),
        _ => 0,
    }
}

/// The element key events go to: the focused element, else the body.
fn key_target(page: &mut Page) -> Option<NodeId> {
    page.focused().or_else(|| {
        page.with_dom(|dom, document| {
            let root = dom.document_element(document)?;
            dom.children(root)
                .find(|&n| dom.is_html_element(n, "body"))
                .or(Some(root))
        })
    })
}

fn key(page: &mut Page, view: &WptView, down: bool, key: &str, code: &str, location: f64) {
    let is_modifier = matches!(key, "Shift" | "Control" | "Alt" | "Meta");
    {
        let mut s = view.input.borrow_mut();
        s.pointer_modality = false;
        // A key down activates the page, Escape and modifier keys
        // excepted.
        if down && key != "Escape" && !is_modifier {
            s.activate();
        }
        if is_modifier {
            if down {
                if !s.modifier(key) {
                    s.modifiers.push(key.to_owned());
                }
            } else {
                s.modifiers.retain(|m| m != key);
            }
        }
    }
    let Some(target) = key_target(page) else {
        return;
    };
    let (ctrl, shift, alt, meta) = {
        let s = view.input.borrow();
        (
            s.modifier("Control"),
            s.modifier("Shift"),
            s.modifier("Alt"),
            s.modifier("Meta"),
        )
    };
    let code_num = f64::from(key_code(key));
    let mut init = vec![
        ("key", InitValue::Str(key.to_owned())),
        ("code", InitValue::Str(code.to_owned())),
        ("location", InitValue::Number(location)),
        ("repeat", InitValue::Bool(false)),
        ("ctrlKey", InitValue::Bool(ctrl)),
        ("shiftKey", InitValue::Bool(shift)),
        ("altKey", InitValue::Bool(alt)),
        ("metaKey", InitValue::Bool(meta)),
        ("keyCode", InitValue::Number(code_num)),
        ("which", InitValue::Number(code_num)),
        ("charCode", InitValue::Number(0.0)),
    ];
    let not_canceled = page.dispatch_input(target, if down { "keydown" } else { "keyup" }, &init);
    if !down || !not_canceled {
        return;
    }
    let mut chars = key.chars();
    let printable = match (chars.next(), chars.next()) {
        (Some(c), None) if !c.is_control() && !ctrl && !meta => Some(c),
        _ => None,
    };
    if let Some(c) = printable {
        let cc = f64::from(u32::from(c));
        for (k, v) in init.iter_mut() {
            if matches!(*k, "keyCode" | "which" | "charCode") {
                *v = InitValue::Number(cc);
            }
        }
        if !page.dispatch_input(target, "keypress", &init) {
            return;
        }
    }
    let m = Mods {
        ctrl,
        shift,
        alt,
        meta,
    };
    key_default(page, view, target, key, printable, m);
}

#[derive(Debug, Clone, Copy)]
struct Mods {
    ctrl: bool,
    shift: bool,
    alt: bool,
    meta: bool,
}

/// The default action of a key press that was not canceled.
fn key_default(
    page: &mut Page,
    view: &WptView,
    target: NodeId,
    key: &str,
    printable: Option<char>,
    m: Mods,
) {
    if key == "Escape" {
        page.call_hook("escape", &[]);
        return;
    }
    if key == "Tab" && !m.ctrl && !m.alt && !m.meta {
        tab(page, view, m.shift);
        return;
    }
    // Copy, cut and paste shortcuts (the browser's: `copy` / `cut` /
    // `paste` events and the run's clipboard).
    if (m.ctrl || m.meta) && !m.alt && clipboard_shortcut(page, view, key) {
        return;
    }
    let focused = page.focused();
    // A listener moved the focus: the key acts on neither element.
    if focused.is_some_and(|f| f != target) {
        return;
    }
    let widget = focused.and_then(|el| page.with_dom(|d, _| widget::widget_for(d, el)));
    if let (Some(el), Some(w)) = (focused, widget) {
        if text_control_key(page, view, el, w, key, printable, m) {
            return;
        }
    } else if let Some(el) = focused {
        // Buttons and links: Enter (and Space for buttons) activate.
        let (button, link) = page.with_dom(|d, _| {
            (
                types::is_html(d, el, "button") || d.get_attribute(el, "role") == Some("button"),
                (types::is_html(d, el, "a") || types::is_html(d, el, "area"))
                    && d.has_attribute(el, "href"),
            )
        });
        if (button && (key == "Enter" || key == " ")) || (link && key == "Enter") {
            keyboard_click(page, view, el);
            return;
        }
    }
    // Editable content (`contenteditable`, `designMode`).
    let word = m.ctrl || m.alt;
    let edit = match key {
        "Backspace" if word => Some(("deleteWordBackward", None)),
        "Backspace" => Some(("deleteContentBackward", None)),
        "Delete" if word => Some(("deleteWordForward", None)),
        "Delete" => Some(("deleteContentForward", None)),
        "Enter" if m.shift => Some(("insertLineBreak", None)),
        "Enter" => Some(("insertParagraph", None)),
        _ => printable.map(|c| ("insertText", Some(c.to_string()))),
    };
    if let Some((ty, data)) = edit {
        page.call_hook(
            "editInput",
            &[
                InitValue::Str(ty.to_owned()),
                data.map_or(InitValue::Node(None), InitValue::Str),
            ],
        );
        return;
    }
    if matches!(key, "ArrowLeft" | "ArrowRight") {
        let args = [
            InitValue::Str(if m.shift { "extend" } else { "move" }.into()),
            InitValue::Str(
                if key == "ArrowRight" {
                    "forward"
                } else {
                    "backward"
                }
                .into(),
            ),
            InitValue::Str(if word { "word" } else { "character" }.into()),
        ];
        page.call_hook("modifySelection", &args);
    }
}

/// Ctrl+C, Ctrl+X and Ctrl+V: returns whether `key` was one.
fn clipboard_shortcut(page: &mut Page, view: &WptView, key: &str) -> bool {
    let action = match key {
        "c" | "C" => "copy",
        "x" | "X" => "cut",
        "v" | "V" => "paste",
        _ => return false,
    };
    // A text control's selection (the renderer's `forms_selected_text`).
    let control = page.focused().filter(|&el| {
        page.with_dom(|d, _| {
            matches!(
                widget::widget_for(d, el),
                Some(Widget::TextField(_) | Widget::TextArea)
            )
        })
    });
    if action == "paste" {
        let data = view.clipboard_contents();
        let text = data.text.clone().unwrap_or_default();
        let args = [
            InitValue::Str("paste".into()),
            InitValue::Str(text.clone()),
            data.html.map_or(InitValue::Node(None), InitValue::Str),
            data.png.map_or(InitValue::Node(None), InitValue::Bytes),
        ];
        let go = page.call_hook("clipboardAction", &args).unwrap_or(true);
        if go && let Some(el) = control {
            edit(page, view, el, |ed| ed.insert(&text, "insertFromPaste"));
        }
        return true;
    }
    let selected = control.map(|el| {
        page.with_dom(|d, _| {
            let ed = editor_for(d, el);
            ed.text
                .get(ed.sel.start..ed.sel.end)
                .unwrap_or("")
                .to_owned()
        })
    });
    let mut args = vec![InitValue::Str(action.into())];
    if let Some(t) = &selected {
        args.push(InitValue::Str(t.clone()));
    }
    let done = page.call_hook("clipboardAction", &args).unwrap_or(false);
    if done
        && action == "cut"
        && let Some(el) = control
    {
        edit(page, view, el, |ed| ed.delete(false, false));
    }
    true
}

/// A trusted `click` from the keyboard (activation behaviour runs).
fn keyboard_click(page: &mut Page, view: &WptView, el: NodeId) {
    let mut init = mouse_init(page, view, el, (0.0, 0.0), 0, 0, None);
    for (k, v) in init.iter_mut() {
        if *k == "pointerId" {
            *v = InitValue::Number(-1.0);
        }
        if *k == "pointerType" {
            *v = InitValue::Str(String::new());
        }
    }
    page.dispatch_input(el, "click", &init);
}

/// Fires `change` at the text control being edited if its value changed
/// and the focus moves to `to`.
fn change_on_blur(page: &mut Page, view: &WptView, to: Option<NodeId>) {
    let editing = view.input.borrow().editing.clone();
    let Some((el, before)) = editing else { return };
    if to == Some(el) {
        return;
    }
    view.input.borrow_mut().editing = None;
    let now = page.with_dom(|d, _| d.contains(el).then(|| value::value(d, el)));
    if now.is_some_and(|v| v != before) {
        fire(page, el, "change", true, false, Vec::new());
    }
}

fn fire(
    page: &mut Page,
    el: NodeId,
    ty: &str,
    bubbles: bool,
    cancelable: bool,
    extra: Vec<(&'static str, InitValue)>,
) -> bool {
    let mut init = vec![
        ("bubbles", InitValue::Bool(bubbles)),
        ("cancelable", InitValue::Bool(cancelable)),
    ];
    init.extend(extra);
    page.dispatch_input(el, ty, &init)
}

/// Tab / Shift+Tab: sequential focus navigation among rendered elements.
fn tab(page: &mut Page, view: &WptView, back: bool) {
    let focused = page.focused();
    let order = page.with_dom(|dom, document| {
        owner::sequential_order(dom, document, |n| {
            !dom.is_inert(n)
                && view
                    .element_metrics(dom, document, n)
                    .is_some_and(|m| !m.border_boxes.is_empty())
        })
    });
    if order.is_empty() {
        return;
    }
    let next = match focused.and_then(|f| order.iter().position(|&n| n == f)) {
        Some(i) if back => order.get(i.wrapping_sub(1)).or(order.last()).copied(),
        Some(i) => order.get(i + 1).or(order.first()).copied(),
        None if back => order.last().copied(),
        None => order.first().copied(),
    };
    change_on_blur(page, view, next);
    page.focus_at(next);
    // A newly focused text field has its text selected.
    if let Some(n) = next {
        let env = page.env().clone();
        let mut dom = env.dom.borrow_mut();
        if dom.contains(n) && matches!(widget::widget_for(&dom, n), Some(Widget::TextField(_))) {
            let len = value::raw_value(&dom, n).len();
            value::set_selection(
                &mut dom,
                n,
                rustomium_dom::forms::TextSelection {
                    start: 0,
                    end: len,
                    direction: rustomium_dom::forms::SelectionDirection::Forward,
                },
            );
        }
    }
}

/// Keys in a focused form control with a widget; `true` if handled.
fn text_control_key(
    page: &mut Page,
    view: &WptView,
    el: NodeId,
    w: Widget,
    key: &str,
    printable: Option<char>,
    m: Mods,
) -> bool {
    let word = m.ctrl || m.alt;
    match w {
        Widget::TextField(_) | Widget::TextArea => {
            let multiline = w == Widget::TextArea;
            match key {
                "Backspace" => edit(page, view, el, |ed| ed.delete(false, word)),
                "Delete" => edit(page, view, el, |ed| ed.delete(true, word)),
                "ArrowLeft" | "ArrowRight" => {
                    caret(page, el, |ed| {
                        ed.move_horizontal(key == "ArrowRight", word, m.shift);
                    });
                }
                "Home" | "End" => caret(page, el, |ed| {
                    if m.ctrl || !multiline {
                        ed.move_document_edge(key == "End", m.shift);
                    } else {
                        ed.move_line_edge(key == "End", m.shift);
                    }
                }),
                "Enter" if multiline => edit(page, view, el, Editor::insert_line_break),
                "Enter" => {
                    change_on_blur(page, view, None);
                    if let Some(form) = page.with_dom(|d, _| owner::form_owner(d, el)) {
                        page.implicit_submission(form);
                    }
                }
                "a" | "A" if m.ctrl || m.meta => caret(page, el, Editor::select_all),
                _ => match printable {
                    Some(c) => {
                        let s = c.to_string();
                        edit(page, view, el, |ed| ed.insert(&s, "insertText"));
                    }
                    None => return false,
                },
            }
            true
        }
        Widget::Checkbox | Widget::Radio | Widget::InputButton | Widget::Color | Widget::File => {
            match key {
                " " => keyboard_click(page, view, el),
                "Enter" if w == Widget::InputButton => keyboard_click(page, view, el),
                "Enter" if matches!(w, Widget::Checkbox | Widget::Radio) => {
                    if let Some(form) = page.with_dom(|d, _| owner::form_owner(d, el)) {
                        page.implicit_submission(form);
                    }
                }
                _ => return false,
            }
            true
        }
        _ => false,
    }
}

fn editor_for(dom: &Dom, el: NodeId) -> Editor {
    let multiline = types::is_html(dom, el, "textarea");
    let mut ed = Editor::new(
        value::raw_value(dom, el),
        value::selection(dom, el),
        multiline,
    );
    ed.max_length = dom
        .get_attribute(el, "maxlength")
        .and_then(|v| v.trim().parse::<usize>().ok());
    ed
}

/// Moves the caret / selection of a text control.
fn caret(page: &mut Page, el: NodeId, op: impl FnOnce(&mut Editor)) {
    let env = page.env().clone();
    let mut dom = env.dom.borrow_mut();
    let mut ed = editor_for(&dom, el);
    op(&mut ed);
    value::set_selection(&mut dom, el, ed.sel);
}

/// A user edit of a text control: `beforeinput` (cancelable), the change,
/// `input`.
fn edit(
    page: &mut Page,
    view: &WptView,
    el: NodeId,
    op: impl FnOnce(&mut Editor) -> Option<rustomium_forms::Edit>,
) {
    let (mutable, mut ed, before) = page.with_dom(|d, _| {
        (
            owner::is_mutable(d, el),
            editor_for(d, el),
            value::value(d, el),
        )
    });
    if !mutable {
        return;
    }
    let Some(e) = op(&mut ed) else { return };
    {
        let mut s = view.input.borrow_mut();
        if s.editing.as_ref().is_none_or(|(n, _)| *n != el) {
            s.editing = Some((el, before));
        }
    }
    let data = e.data.clone().map_or(InitValue::Node(None), InitValue::Str);
    let extra = || {
        vec![
            ("inputType", InitValue::Str(e.input_type.into())),
            ("data", data.clone()),
        ]
    };
    if !fire(page, el, "beforeinput", true, true, extra()) {
        return;
    }
    {
        let env = page.env().clone();
        let mut dom = env.dom.borrow_mut();
        if !dom.contains(el) {
            return;
        }
        value::set_user_value(&mut dom, el, ed.text.clone(), ed.sel);
    }
    page.invalidate_layout();
    fire(page, el, "input", true, false, extra());
}
