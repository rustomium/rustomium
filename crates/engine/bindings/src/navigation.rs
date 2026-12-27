//! The native side of the Navigation API and session history (the script
//! side, `History` and `Navigation`, is in `prelude.js`).
//!
//! Navigations started by the user agent (`location` setters, link
//! activation, form submission, `location.reload()`) are first offered to
//! the target window's `navigate` realm hook ([`nav_hook`]): it fires the
//! `navigate` event, performs same-document navigations itself, and tells
//! the caller whether a cross-document navigation should go ahead.
//! Navigations the script side starts itself go through the natives here,
//! which skip the hook.
//!
//! Each navigable (the top-level one, or a frame element) keeps its
//! session history as the script side serializes it
//! ([`crate::state::LoopState::nav_sessions`]), so the next document loaded
//! in a frame continues the same history (keys, entries, the pending
//! navigation's type).

use oxide_js::vm::{CallCtx, JsResult, Value, Vm};
use rustomium_dom::NodeId;

use crate::state::env;

/// How a navigation reaches [`crate::view::navigate_with`] /
/// [`crate::frames::navigate_frame_with`].
#[derive(Debug, Clone)]
pub struct NavParams {
    /// `"auto"`, `"push"`, `"replace"` or `"reload"`.
    pub handling: &'static str,
    /// The initiator: `"location"`, `"link"`, `"form"` or `"other"`.
    pub source: &'static str,
    /// The element that started the navigation (link, form).
    pub source_element: Option<NodeId>,
    /// What a form submission's request says.
    pub form: Option<std::rc::Rc<crate::submission::Submission>>,
    /// The navigation goes on after a redirect to another site: everybody
    /// here was asked before.
    pub continued: bool,
    /// Offer the navigation to the window's Navigation API first.
    pub hook: bool,
    /// Load a new document even when only the fragment differs (reloads
    /// and traversals to another document).
    pub cross_document: bool,
    /// Started by the user (a trusted click on a link).
    pub user_initiated: bool,
    /// The realm of the script that navigates a frame: `about:blank` gets
    /// its origin (without one, the frame's parent's).
    pub initiator: Option<oxide_js::vm::RealmId>,
}

impl Default for NavParams {
    fn default() -> Self {
        NavParams {
            handling: "auto",
            source: "other",
            source_element: None,
            form: None,
            continued: false,
            hook: true,
            initiator: None,
            cross_document: false,
            user_initiated: false,
        }
    }
}

impl NavParams {
    /// Whether the request has a body.
    pub fn posts(&self) -> bool {
        self.form.as_ref().is_some_and(|f| f.post.is_some())
    }
}

/// Offers the navigation to `url` (absolute) to the Navigation API of the
/// window of `realm`. Returns whether the caller should carry on with a
/// cross-document navigation (no hook: always).
pub fn nav_hook(vm: &mut Vm, realm: oxide_js::vm::RealmId, url: &str, p: &NavParams) -> bool {
    let Some(f) = crate::frames::realm_hook(vm, realm, "navigate") else {
        return true;
    };
    let saved = vm.realm;
    vm.realm = realm;
    let el = match p.source_element {
        Some(n) if env(vm).dom.borrow().contains(n) => Value::Object(crate::rt::wrap_node(vm, n)),
        _ => Value::Null,
    };
    let args = [
        Value::str(url),
        Value::str(p.handling),
        Value::str(p.source),
        el,
        Value::Bool(p.posts()),
        Value::Bool(p.user_initiated),
    ];
    let r = vm.call(&f, Value::Undefined, &args);
    let out = match r {
        Ok(v) => v.to_boolean(),
        Err(oxide_js::vm::Throw::Halt(_)) => false,
        Err(t) => {
            let _ = crate::dom::events::report_exception(vm, t);
            true
        }
    };
    vm.realm = saved;
    out
}

/// Calls the hook `name` of the top-level window's script side with
/// `args`; `None` without one (or if it threw).
fn top_hook(vm: &mut Vm, name: &str, args: &[Value]) -> Option<Value> {
    let realm = env(vm).windows.borrow().first().map(|w| w.realm)?;
    let f = crate::frames::realm_hook(vm, realm, name)?;
    let saved = std::mem::replace(&mut vm.realm, realm);
    let r = vm.call(&f, Value::Undefined, args);
    vm.realm = saved;
    match r {
        Ok(v) => Some(v),
        Err(oxide_js::vm::Throw::Halt(_)) => None,
        Err(t) => {
            let _ = crate::dom::events::report_exception(vm, t);
            None
        }
    }
}

/// The browser goes back or forward to entry `index` of the tab's history,
/// at `url`: returns whether the document has that entry (it goes there in
/// a task, and reports [`crate::view::NavigationRequest::Traversed`]).
pub fn traverse(vm: &mut Vm, index: usize, url: &str) -> bool {
    let args = [Value::Number(index as f64), Value::str(url)];
    top_hook(vm, "traverse", &args).is_some_and(|v| v.to_boolean())
}

/// The top-level document is back, in the tab's history `seed` (as for
/// [`set_top_session`]).
pub fn restore(vm: &mut Vm, seed: &str) {
    top_hook(vm, "restore", &[Value::str(seed)]);
}

/// The browser goes to the fragment `url` of the document: its history gets
/// the entry (`replace`: in place of the current one).
pub(crate) fn fragment_entry(vm: &mut Vm, url: &str, replace: bool) {
    let handling = if replace { "replace" } else { "push" };
    top_hook(vm, "fragment", &[Value::str(url), Value::str(handling)]);
}

/// Gives the top-level document of `env` the tab's session history (what
/// `sessionFromSeed` in `prelude.js` reads), before its scripts run.
pub fn set_top_session(env: &crate::state::Env, seed: String) {
    env.state.borrow_mut().nav_sessions.insert(None, seed);
}

/// The user followed the link (`<a href>`, `<area href>`) at or around
/// `node` in the current tab or the frame its `target` names (the embedder
/// already handled new tabs, downloads and `_top`/`_parent` from frames):
/// a frame navigates here, and for the top-level window the Navigation API
/// fires `navigate` (`userInitiated`). Returns the URL the embedder should
/// load in the tab (a cross-document top-level navigation that was not
/// canceled), if any.
pub fn follow_link(vm: &mut Vm, node: NodeId, frame: Option<NodeId>) -> Option<String> {
    let link = {
        let env = env(vm);
        let dom = env.dom.borrow();
        if !dom.contains(node) {
            return None;
        }
        std::iter::once(node)
            .chain(dom.ancestors(node))
            .find(|&n| {
                (dom.is_html_element(n, "a") || dom.is_html_element(n, "area"))
                    && dom.get_attribute(n, "href").is_some()
            })?
    };
    let href = crate::rt::reflect::get_attr(vm, link, "href")?;
    let url = crate::dom::html::resolve_url(vm, link, &href);
    let target = crate::rt::reflect::get_attr(vm, link, "target").unwrap_or_default();
    let p = NavParams {
        source: "link",
        source_element: Some(link),
        user_initiated: true,
        ..NavParams::default()
    };
    let frame = frame.or_else(|| crate::submission::target_frame(vm, link, &target));
    if crate::javascript_url::is_one(&url) {
        if !target.trim().eq_ignore_ascii_case("_blank") {
            crate::javascript_url::navigate(vm, frame, &url, &p, false);
        }
        return None;
    }
    if let Some(frame) = frame {
        crate::frames::navigate_frame_with(vm, frame, &url, &p);
        return None;
    }
    let realm = env(vm).windows.borrow().first().map(|w| w.realm)?;
    if !nav_hook(vm, realm, &url, &p) {
        return None;
    }
    let strip = |u: &str| u.split('#').next().unwrap_or(u).to_owned();
    let env = env(vm);
    if !url.contains('#') || strip(&url) != strip(&env.url.borrow()) {
        crate::submission::superseded(&env, crate::submission::Target::Top);
    }
    Some(url)
}

/// `window.open(url, target)` where `target` names an existing window
/// (`_self`, `_parent`, `_top`, or a frame's name): navigates it and
/// returns its global object; `None` for a new window.
pub fn open_existing(
    vm: &mut Vm,
    this: oxide_js::vm::ObjRef,
    url: &str,
    target: &str,
) -> Option<oxide_js::vm::ObjRef> {
    let env = env(vm);
    let me = crate::frames::window_for_global(&env, this)?;
    let lower = target.trim().to_ascii_lowercase();
    let w = match lower.as_str() {
        "" | "_blank" | "noopener" => return None,
        "_self" => me.clone(),
        "_parent" => me
            .parent
            .and_then(|p| crate::frames::window_for_global(&env, p))
            .unwrap_or_else(|| me.clone()),
        "_top" => env.windows.borrow().first()?.clone(),
        name => {
            let dom = env.dom.borrow();
            let windows = env.windows.borrow();
            windows
                .iter()
                .find(|w| {
                    w.frame.is_some_and(|f| {
                        dom.contains(f)
                            && dom
                                .get_attribute(f, "name")
                                .is_some_and(|n| n.eq_ignore_ascii_case(name))
                    })
                })?
                .clone()
        }
    };
    // Relative to the document of the caller.
    let base = crate::frames::window_for_realm(&env, vm.realm)
        .and_then(|c| c.document.get())
        .map(|d| document_url(vm, d))
        .unwrap_or_else(|| env.url.borrow().clone());
    let abs = if url.is_empty() {
        "about:blank".to_owned()
    } else {
        rustomium_url::Url::parse(&base)
            .ok()?
            .join(url)
            .ok()?
            .href()
    };
    drop(env);
    let p = NavParams::default();
    match w.frame {
        Some(frame) => crate::frames::navigate_frame_with(vm, frame, &abs, &p),
        None => crate::view::navigate_with(vm, &abs, &p),
    }
    Some(w.global)
}

/// The window of the current realm: its frame element (`None` for the
/// top-level window) and document.
fn current(vm: &Vm) -> Option<(Option<NodeId>, Option<NodeId>)> {
    let w = crate::frames::window_for_realm(&env(vm), vm.realm)?;
    Some((w.frame, w.document.get()))
}

fn string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

fn document_url(vm: &Vm, doc: NodeId) -> String {
    env(vm)
        .dom
        .borrow()
        .document_data(doc)
        .and_then(|d| d.url.as_deref().map(str::to_owned))
        .unwrap_or_else(|| "about:blank".into())
}

/// `N.navUrl()`: the URL of the current realm's document.
fn n_url(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(match current(vm) {
        Some((Some(_), Some(doc))) => Value::str(&document_url(vm, doc)),
        Some((Some(_), None)) => Value::str("about:blank"),
        _ => Value::str(&env(vm).url.borrow().clone()),
    })
}

/// `N.navSetUrl(url, replace)`: changes the URL of the current realm's
/// document without navigating (same-document navigations); the
/// embedder hears about top-level changes.
fn n_set_url(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let url = string(vm, &c.arg(0))?;
    let replace = c.arg(1).to_boolean();
    if set_url(vm, &url)
        && let Some(h) = crate::view::host_of(vm)
    {
        h.navigate(crate::view::NavigationRequest::UrlChanged { url, replace });
    }
    Ok(Value::Undefined)
}

/// `N.navTraversed(url, delta, restoreScroll)`: the top-level document went
/// `delta` entries away in its history, to one of its own at `url`.
fn n_traversed(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let url = string(vm, &c.arg(0))?;
    let delta = vm.to_number(&c.arg(1))? as i32;
    let restore_scroll = c.arg(2).to_boolean();
    if set_url(vm, &url)
        && let Some(h) = crate::view::host_of(vm)
    {
        h.navigate(crate::view::NavigationRequest::Traversed {
            url,
            delta,
            restore_scroll,
        });
    }
    Ok(Value::Undefined)
}

/// `N.navReport(json)`: the top-level window's current history entry.
fn n_report(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let entry = string(vm, &c.arg(0))?;
    if let Some(h) = crate::view::host_of(vm) {
        h.navigate(crate::view::NavigationRequest::HistoryEntry(entry));
    }
    Ok(Value::Undefined)
}

/// Sets the URL of the current realm's document; whether it is the
/// top-level one.
fn set_url(vm: &mut Vm, url: &str) -> bool {
    crate::workers::service::client_url_changed(vm, vm.realm, url);
    let (frame, doc) = current(vm).unwrap_or((None, None));
    if let Some(doc) = doc {
        crate::dom::node::with_dom_mut(vm, |dom| {
            if let Some(d) = dom.document_data_mut(doc) {
                d.url = Some(url.into());
            }
        });
    }
    if frame.is_none() {
        *env(vm).url.borrow_mut() = url.to_owned();
    }
    frame.is_none()
}

/// `N.navNavigate(url, handling, crossDocument)`: the cross-document part
/// of a navigation the script side already fired `navigate` for.
fn n_navigate(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let url = string(vm, &c.arg(0))?;
    let handling = match string(vm, &c.arg(1))?.as_str() {
        "replace" => "replace",
        "reload" => "reload",
        "traverse" => "traverse",
        _ => "push",
    };
    let p = NavParams {
        handling,
        hook: false,
        cross_document: c.arg(2).to_boolean() || handling == "reload",
        ..NavParams::default()
    };
    match current(vm) {
        Some((Some(frame), _)) => crate::frames::navigate_frame_with(vm, frame, &url, &p),
        Some((None, _)) => crate::view::navigate_with(vm, &url, &p),
        None => {}
    }
    Ok(Value::Undefined)
}

/// `N.navGo(delta)`: a traversal the script side cannot do itself (to a
/// document it has no entries for): asks the embedder.
fn n_go(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let delta = vm.to_number(&c.arg(0))?;
    let delta = if delta.is_finite() { delta as i32 } else { 0 };
    if matches!(current(vm), Some((None, _)))
        && let Some(h) = crate::view::host_of(vm)
    {
        h.navigate(if delta == 0 {
            crate::view::NavigationRequest::Reload
        } else {
            crate::view::NavigationRequest::History(delta)
        });
    }
    Ok(Value::Undefined)
}

/// `N.navSession()`: the serialized session history of the current
/// realm's navigable, or null.
fn n_session(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let Some((frame, _)) = current(vm) else {
        return Ok(Value::Null);
    };
    let s = env(vm).state.borrow().nav_sessions.get(&frame).cloned();
    Ok(s.map_or(Value::Null, |s| Value::str(&s)))
}

/// `N.navSetSession(string)`.
fn n_set_session(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = string(vm, &c.arg(0))?;
    if let Some((frame, _)) = current(vm) {
        env(vm).state.borrow_mut().nav_sessions.insert(frame, s);
    }
    Ok(Value::Undefined)
}

/// `N.navState()`: `[fullyActive, isTopLevel]` for the current realm's
/// window: a frame's window stops being fully active when its frame is
/// removed or shows another document.
pub(crate) fn n_state(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let env = env(vm);
    let Some(w) = crate::frames::window_for_realm(&env, vm.realm) else {
        return Ok(Value::Object(
            vm.new_array(vec![Value::Bool(false), Value::Bool(false)]),
        ));
    };
    let active = match w.frame {
        None => true,
        Some(frame) => {
            let dom = env.dom.borrow();
            dom.contains(frame)
                && dom.is_connected(frame)
                && crate::frames::window_for_frame(&env, frame).is_some_and(|f| f.realm == w.realm)
        }
    };
    let top = w.frame.is_none();
    drop(env);
    Ok(Value::Object(
        vm.new_array(vec![Value::Bool(active), Value::Bool(top)]),
    ))
}

/// The natives `prelude.js` receives.
pub(crate) const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("navUrl", 0, n_url),
    ("navSetUrl", 2, n_set_url),
    ("navTraversed", 3, n_traversed),
    ("navReport", 1, n_report),
    ("navNavigate", 3, n_navigate),
    ("navGo", 1, n_go),
    ("navSession", 0, n_session),
    ("navSetSession", 1, n_set_session),
    ("navState", 0, n_state),
    ("navRegisterHook", 2, crate::frames::n_register_realm_hook),
];
