//! Windows and realms: the main window and the nested browsing contexts of
//! `<iframe>` elements (requirement JS-011, realms part).
//!
//! Every window has its own realm (global object, intrinsics and interface
//! objects) in the same `oxide-js` agent and shares the one DOM arena. A
//! node's wrapper is created in the realm of its node document's window, so
//! `iframe.contentDocument.createElement('x') instanceof
//! iframe.contentWindow.Element` holds; operations throw exceptions from
//! the realm of the function called.
//!
//! A frame starts with `about:blank` and is then navigated to its
//! `srcdoc` (parsed in place) or `src` (loaded through
//! [`crate::ScriptHooks::load_frame`], usually asynchronously; the document
//! arrives with [`navigate_frame`]). The script runtime runs the new
//! document's scripts in the frame's realm and fires its load events
//! ([`crate::ScriptHooks::frame_document_ready`]); all windows share the one
//! event loop of the page.
//!
//! **Origins and cross-origin access.** Every window records the origin of
//! its document (`about:blank`/`srcdoc` inherit the creator's; a `sandbox`
//! without `allow-same-origin` gives a unique opaque origin, and without
//! `allow-scripts` the document's scripts do not run). Scripts reach other
//! windows through [`window_value`]: a same-origin window is handed out
//! directly, a cross-origin one as a restricted wrapper created in the
//! accessing realm (see `frames.js`) that only exposes the cross-origin
//! members of `WindowProxy`/`Location`; `contentDocument` is `null` for
//! cross-origin frames. All frames live in the renderer of the top-level
//! document for now; with out-of-process iframes (P4) a cross-site frame
//! will get its own renderer and the wrapper becomes a remote proxy whose
//! `postMessage` goes over IPC instead of the shared task queue.
//!
//! The `allow` attribute (permissions policy) is ignored.

use oxide_js::vm::{
    CallCtx, HostData, JsResult, ObjRef, ObjectKind, PropertyKey, RealmId, Value, Vm,
};
use rustomium_dom::NodeId;

use crate::state::{Env, WindowInfo, env};

/// Deepest nesting of browsing contexts (`iframe` inside `iframe` …);
/// frames deeper than this stay empty.
pub const MAX_FRAME_DEPTH: usize = 16;

/// Installs the interfaces and the `Window` global object in `realm`.
pub(crate) fn setup_window_realm(vm: &mut Vm, realm: RealmId) -> ObjRef {
    // The new browsing context's time origin, coarsened like the times
    // measured from it (a top-level document created at the event loop's
    // time 0 would otherwise start a few µs of real time later, and its
    // animation frame at 16 ms would see 15.9999).
    let origin = (crate::dom::events::clock(vm) / 0.1).floor() * 0.1;
    env(vm)
        .state
        .borrow_mut()
        .time_origins
        .insert(realm, origin);
    let _span =
        rustomium_base::trace::span(rustomium_base::trace::Category::Js, "Set up window realm");
    let saved = vm.realm;
    vm.realm = realm;
    let global = vm.current_realm().global;
    // Interface objects and prototypes are built as one batch (see
    // `Vm::begin_building`).
    vm.begin_building();
    let span =
        rustomium_base::trace::span(rustomium_base::trace::Category::Js, "Install interfaces");
    crate::rt::install::install_all(vm, global, crate::generated::INTERFACES);
    crate::rt::install::install_all(vm, global, crate::dom::svg::INTERFACES);
    crate::dom::svg::install_shared_members(vm);
    drop(span);
    let proto = crate::rt::interface_proto(vm, &crate::generated::WINDOW_SPEC);
    let mut hd = HostData::new(&crate::generated::WINDOW_CLASS);
    hd.payload = Some(Box::new(crate::dom::events::EventTargetData::default()));
    hd.slots = vec![Value::Undefined; 6];
    vm.set_proto_raw(global, Some(proto));
    let obj = vm.obj_mut(global);
    obj.kind = ObjectKind::Host(Box::new(hd));
    install_named_properties(vm, global);
    // The preludes add to the prototypes and define their own classes.
    crate::view::install_prelude(vm);
    vm.end_building();
    vm.realm = saved;
    global
}

/// The window whose realm is `realm`.
pub fn window_for_realm(env: &Env, realm: RealmId) -> Option<WindowInfo> {
    env.windows
        .borrow()
        .iter()
        .find(|w| w.realm == realm)
        .cloned()
}

/// The window whose global object is `global`.
/// The target name of the navigable whose active window is `global`
/// (`window.name`): what the page set, or its container's `name`
/// attribute.
pub fn navigable_name(env: &Env, global: ObjRef) -> String {
    let w = window_for_global(env, global);
    let frame = w.as_ref().and_then(|w| w.frame);
    if let Some(f) = frame {
        return frame_target_name(env, f).unwrap_or_default();
    }
    if let Some(n) = env.state.borrow().top_name.clone() {
        return n;
    }
    // An out-of-process frame is named by its iframe's `name`.
    if w.is_some_and(|w| crate::oopif::is_frame_root(env, &w)) {
        return crate::oopif::context(env)
            .map(|c| c.name)
            .unwrap_or_default();
    }
    String::new()
}

/// The target name of the nested navigable of the container `frame`:
/// what its page set (while the `name` attribute stayed), or the `name`
/// attribute. `None` without either (or once the element is gone).
pub(crate) fn frame_target_name(env: &Env, frame: NodeId) -> Option<String> {
    let attr = {
        let dom = env.dom.borrow();
        if !dom.contains(frame) {
            return None;
        }
        dom.get_attribute(frame, "name").map(str::to_owned)
    };
    if let Some((at, name)) = env.state.borrow().frame_names.get(&frame)
        && *at == attr
    {
        return Some(name.clone());
    }
    attr
}

/// Sets the target name of the navigable whose active window is `global`.
pub fn set_navigable_name(env: &Env, global: ObjRef, name: String) {
    let Some(w) = window_for_global(env, global) else {
        return;
    };
    match w.frame {
        Some(f) => {
            let attr = env.dom.borrow().get_attribute(f, "name").map(str::to_owned);
            env.state.borrow_mut().frame_names.insert(f, (attr, name));
        }
        None => env.state.borrow_mut().top_name = Some(name),
    }
}

/// The top-level navigable's target name if a page set it (to keep it for
/// the next document of the navigable).
pub fn top_name(env: &Env) -> Option<String> {
    env.state.borrow().top_name.clone()
}

/// Gives the top-level navigable the target name `name` (kept from the
/// previous document: same-site navigations keep it, see HTML's
/// navigation and browsing context names).
pub fn set_top_name(env: &Env, name: Option<String>) {
    env.state.borrow_mut().top_name = name;
}

pub fn window_for_global(env: &Env, global: ObjRef) -> Option<WindowInfo> {
    env.windows
        .borrow()
        .iter()
        .find(|w| w.global == global)
        .cloned()
}

/// The window whose document is `doc`.
pub fn window_for_document(env: &Env, doc: NodeId) -> Option<WindowInfo> {
    env.windows
        .borrow()
        .iter()
        .find(|w| w.document.get() == Some(doc))
        .cloned()
}

/// The realm and global object of the window whose document is `doc`
/// (without cloning the window's record, as [`window_for_document`] does).
pub fn window_ids_for_document(
    env: &Env,
    doc: NodeId,
) -> Option<(oxide_js::vm::RealmId, oxide_js::vm::ObjRef)> {
    env.windows
        .borrow()
        .iter()
        .find(|w| w.document.get() == Some(doc))
        .map(|w| (w.realm, w.global))
}

/// The realm of the window whose document is `doc`.
pub fn window_realm_for_document(env: &Env, doc: NodeId) -> Option<oxide_js::vm::RealmId> {
    window_ids_for_document(env, doc).map(|(r, _)| r)
}

/// The window of the current realm.
pub fn current_window(vm: &Vm) -> Option<WindowInfo> {
    window_for_realm(&env(vm), vm.realm)
}

/// The window of an `iframe` element's nested browsing context.
pub fn window_for_frame(env: &Env, frame: NodeId) -> Option<WindowInfo> {
    env.windows
        .borrow()
        .iter()
        .find(|w| w.frame == Some(frame))
        .cloned()
}

fn about_blank(vm: &mut Vm) -> NodeId {
    crate::dom::node::with_dom_mut(vm, |d| {
        let doc = d.create_document();
        let html = d.create_html_element(doc, "html");
        let _ = d.append_child(doc, html);
        let head = d.create_html_element(doc, "head");
        let _ = d.append_child(html, head);
        let body = d.create_html_element(doc, "body");
        let _ = d.append_child(html, body);
        // No URL: `about:blank`, inheriting its creator's base URL.
        doc
    })
}

static OPAQUE_ORIGINS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A new opaque origin (`null#<n>`, never equal to another one).
pub fn opaque_origin() -> String {
    let n = OPAQUE_ORIGINS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("null#{n}")
}

/// The origin of a document at `url` (ASCII serialization; opaque origins
/// are unique `null#<n>` values). `about:blank` and `about:srcdoc` inherit
/// `creator`'s origin.
pub fn origin_of_url(url: &str, creator: Option<&str>) -> String {
    match rustomium_url::Url::parse(url) {
        Ok(u) if u.scheme() == "about" => creator.map_or_else(opaque_origin, str::to_owned),
        Ok(u) => {
            let o = u.origin();
            if o.is_opaque() {
                // file: URLs share one origin here (a local page and its
                // frames), as in most browsers' default policy.
                if u.scheme() == "file" {
                    "file://".into()
                } else {
                    opaque_origin()
                }
            } else {
                o.ascii_serialization()
            }
        }
        Err(_) => opaque_origin(),
    }
}

/// The serialization of an origin as scripts see it (`null` for opaque).
pub fn display_origin(origin: &str) -> &str {
    if origin.starts_with("null#") {
        "null"
    } else {
        origin
    }
}

/// The origin requests of `document` are made from, serialized (`null` for
/// an opaque one, or without a window).
pub fn document_origin(env: &Env, document: NodeId) -> String {
    window_for_document(env, document)
        .map(|w| w.origin.borrow().clone())
        .filter(|o| o.contains("://"))
        .unwrap_or_else(|| "null".to_owned())
}

/// The origin of the window whose global is `global`.
pub fn window_origin(env: &Env, global: ObjRef) -> String {
    window_for_global(env, global)
        .map(|w| w.origin.borrow().clone())
        .unwrap_or_else(opaque_origin)
}

/// Whether the windows `a` and `b` are same origin (ignoring
/// `document.domain`; see [`same_origin_domain`]).
pub fn same_origin(env: &Env, a: ObjRef, b: ObjRef) -> bool {
    a == b || window_origin(env, a) == window_origin(env, b)
}

/// The domain `document.domain` gave the origin of the window's current
/// document, if any.
pub fn window_domain(w: &WindowInfo) -> Option<String> {
    w.domain
        .borrow()
        .as_ref()
        .filter(|(doc, _)| w.document.get() == Some(*doc))
        .map(|(_, d)| d.clone())
}

/// The scheme of a serialized tuple origin.
fn origin_scheme(origin: &str) -> &str {
    origin.split_once("://").map_or(origin, |(s, _)| s)
}

/// Whether the windows `a` and `b` are "same origin-domain": same origin
/// when neither document set `document.domain`, or the same scheme and
/// the same domain when both did (whatever their ports and hosts).
///
/// Agent clusters are site-keyed (the HTML default without
/// `Origin-Agent-Cluster: ?1`, as in Firefox and Safari; Chrome keys by
/// origin unless `?0`), so `document.domain` relaxes these checks between
/// same-site documents. Such documents share a renderer (the process lock
/// is a site), so the check is always local.
///
/// <https://html.spec.whatwg.org/multipage/browsers.html#same-origin-domain>
pub fn same_origin_domain(env: &Env, a: ObjRef, b: ObjRef) -> bool {
    if a == b {
        return true;
    }
    let (Some(wa), Some(wb)) = (window_for_global(env, a), window_for_global(env, b)) else {
        return same_origin(env, a, b);
    };
    let oa = wa.origin.borrow().clone();
    let ob = wb.origin.borrow().clone();
    match (window_domain(&wa), window_domain(&wb)) {
        (None, None) => oa == ob,
        (Some(da), Some(db)) => {
            da == db && origin_scheme(&oa) == origin_scheme(&ob) && !oa.starts_with("null")
        }
        _ => false,
    }
}

/// The effective domain of the origin of `doc` (the domain set by
/// `document.domain`, else the host); `None` for an opaque origin. A
/// document without a browsing context has the origin of the window that
/// created it.
///
/// <https://html.spec.whatwg.org/multipage/browsers.html#concept-origin-effective-domain>
pub fn effective_domain(vm: &Vm, doc: NodeId) -> Option<String> {
    let w = window_for_document(&env(vm), doc).or_else(|| current_window(vm))?;
    if let Some(d) = window_domain(&w) {
        return Some(d);
    }
    origin_host(&w.origin.borrow()).map(|h| h.to_string())
}

/// The host of a serialized tuple origin (`None` when opaque).
pub fn origin_host(origin: &str) -> Option<rustomium_url::Host> {
    if origin.starts_with("null") {
        return None;
    }
    rustomium_url::Url::parse(origin).ok()?.host().cloned()
}

/// Whether the current realm's window may access the window `target`
/// directly (otherwise only the cross-origin subset is available): they
/// are same origin-domain.
pub fn can_access(vm: &Vm, target: ObjRef) -> bool {
    let env = env(vm);
    // Windows in other processes (out-of-process iframes, proxies).
    if crate::oopif::remote_object(&env, target).is_some() {
        return false;
    }
    match current_window(vm) {
        Some(w) => same_origin_domain(&env, w.global, target),
        None => true,
    }
}

/// The value scripts in the current realm get for the window `target`:
/// the window itself when same origin, else its cross-origin wrapper
/// (`WindowProxy` restrictions: only `postMessage`, `location` (set),
/// `close`, `focus`, `blur`, `closed`, `frames`, `length`, `top`, `parent`,
/// `opener`, `window`, `self` and indexed frames; anything else throws a
/// `SecurityError`).
pub fn window_value(vm: &mut Vm, target: ObjRef) -> ObjRef {
    let realm = vm.realm;
    if can_access(vm, target) {
        // A window that became accessible (`document.domain`) after this
        // realm got its wrapper: the same (now forwarding) wrapper.
        let wrapped = env(vm)
            .state
            .borrow()
            .cross_origin_wrapped
            .contains(&(realm, target));
        if wrapped
            && let Some(f) = realm_hook(vm, realm, "existingWrapper")
            && let Ok(Value::Object(o)) = vm.call(&f, Value::Undefined, &[Value::Object(target)])
        {
            return o;
        }
        return target;
    }
    if let Some(f) = realm_hook(vm, realm, "crossOriginWindow")
        && let Ok(Value::Object(o)) = vm.call(&f, Value::Undefined, &[Value::Object(target)])
    {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        if !st.cross_origin_wrapped.contains(&(realm, target)) {
            st.cross_origin_wrapped.push((realm, target));
        }
        return o;
    }
    // Without the prelude, hand out nothing useful.
    vm.new_object()
}

/// Per-realm functions registered by the frames prelude.
pub(crate) fn realm_hook(vm: &Vm, realm: RealmId, name: &str) -> Option<Value> {
    let env = env(vm);
    let st = env.state.borrow();
    st.realm_hooks
        .iter()
        .find(|(r, n, _)| *r == realm && n == name)
        .map(|(_, _, f)| f.clone())
}

/// Depth of the window `global` (0 for the top-level window).
pub fn frame_depth(env: &Env, global: ObjRef) -> usize {
    let mut depth = 0;
    let mut cur = window_for_global(env, global).and_then(|w| w.parent);
    while let Some(p) = cur {
        depth += 1;
        if depth > MAX_FRAME_DEPTH + 1 {
            break;
        }
        cur = window_for_global(env, p).and_then(|w| w.parent);
    }
    depth
}

/// Updates the shared copy of a window's fields.
fn update_window(env: &Env, global: ObjRef, f: impl FnOnce(&WindowInfo)) {
    if let Some(w) = env.windows.borrow().iter().find(|w| w.global == global) {
        f(w);
    }
}

/// Parses `text` as the `srcdoc` document of a frame.
fn srcdoc_document(vm: &mut Vm, text: &str, scripting: bool) -> NodeId {
    crate::dom::node::with_dom_mut(vm, |d| {
        let doc = rustomium_dom::parse_document(
            d,
            text,
            rustomium_dom::ParseOptions {
                scripting,
                iframe_srcdoc: true,
            },
        );
        if let Some(data) = d.document_data_mut(doc) {
            data.url = Some("about:srcdoc".into());
            data.scripting_enabled = scripting;
        }
        doc
    })
}

/// Creates the nested browsing context of a connected `iframe` (once) and
/// starts loading its document (`srcdoc`, `src` or `about:blank`).
pub fn connect_frame(vm: &mut Vm, frame: NodeId) {
    let env = env(vm);
    if window_for_frame(&env, frame).is_some() {
        return;
    }
    let parent_doc = {
        let dom = env.dom.borrow();
        if !dom.contains(frame) || !dom.is_connected(frame) {
            return;
        }
        dom.node_document(frame)
    };
    let Some(parent) = window_for_document(&env, parent_doc) else {
        return;
    };
    if frame_depth(&env, parent.global) >= MAX_FRAME_DEPTH {
        return;
    }
    let realm = vm.create_realm();
    let global = setup_window_realm(vm, realm);
    let doc = about_blank(vm);
    if let Some(h) = vm.host_data_mut(global) {
        h.external = Some(doc.to_bits());
    }
    let index = env
        .windows
        .borrow()
        .iter()
        .filter(|w| w.parent == Some(parent.global))
        .count();
    let parent_origin = parent.origin.borrow().clone();
    env.windows.borrow_mut().push(WindowInfo {
        realm,
        global,
        document: std::cell::Cell::new(Some(doc)),
        frame: Some(frame),
        parent: Some(parent.global),
        origin: std::cell::RefCell::new(parent_origin),
        sandbox: std::cell::Cell::new(crate::state::Sandbox::default()),
        provisional: std::cell::Cell::new(false),
        id: std::cell::Cell::new(0),
        remote: std::cell::Cell::new(0),
        remote_url: std::cell::RefCell::default(),
        remote_load: std::cell::Cell::default(),
        script_url: std::cell::Cell::new(None),
        refused: std::cell::Cell::new(false),
        fallback: std::cell::Cell::new(false),
        domain: std::cell::RefCell::new(None),
    });
    define_frame_index(vm, parent.global, index);
    frames_changed(vm);
    crate::csp::inherit(&env, Some(parent_doc), Some(doc));
    process_frame_attributes(vm, frame, true);
}

/// Tells the view host the in-process frames and their documents (see
/// `ViewHost::frames_changed`).
fn frames_changed(vm: &Vm) {
    let Some(host) = crate::view::host_of(vm) else {
        return;
    };
    let frames: Vec<(NodeId, NodeId)> = env(vm)
        .windows
        .borrow()
        .iter()
        // Out-of-process frames render elsewhere; objects showing their
        // fallback content render no document.
        .filter(|w| w.remote.get() == 0 && !w.fallback.get())
        .filter_map(|w| Some((w.frame?, w.document.get()?)))
        .collect();
    host.frames_changed(frames);
}

/// "Process the iframe attributes": navigates the frame to its `srcdoc`,
/// its `src` or (initially) `about:blank`.
pub fn process_frame_attributes(vm: &mut Vm, frame: NodeId, initial: bool) {
    let env = env(vm);
    let Some(w) = window_for_frame(&env, frame) else {
        return;
    };
    let (src, srcdoc, sandbox_attr, base) = {
        let dom = env.dom.borrow();
        if !dom.contains(frame) {
            return;
        }
        let parent_doc = dom.node_document(frame);
        let base = dom
            .document_data(parent_doc)
            .and_then(|d| d.url.as_deref().map(str::to_owned))
            .unwrap_or_else(|| env.url.borrow().clone());
        let src_attr = if dom.is_html_element(frame, "object") {
            "data"
        } else {
            "src"
        };
        (
            dom.get_attribute(frame, src_attr).map(str::to_owned),
            dom.is_html_element(frame, "iframe")
                .then(|| dom.get_attribute(frame, "srcdoc").map(str::to_owned))
                .flatten(),
            dom.get_attribute(frame, "sandbox").map(str::to_owned),
            base,
        )
    };
    let base = if base.starts_with("about:") {
        env.url.borrow().clone()
    } else {
        base
    };
    if initial {
        // (The element had another window before, which waited for one.)
        drop_frame_load(&env, frame);
    }
    let sandbox = crate::state::Sandbox::parse(sandbox_attr.as_deref());
    let parent_origin = w
        .parent
        .map(|p| window_origin(&env, p))
        .unwrap_or_else(opaque_origin);
    let creator = if sandbox.active && !sandbox.same_origin {
        opaque_origin()
    } else {
        parent_origin
    };
    if let Some(text) = srcdoc {
        crate::submission::superseded(&env, crate::submission::Target::Frame(frame));
        drop_frame_load(&env, frame);
        // `srcdoc` documents are in-process (a remote frame comes back).
        crate::oopif::navigate_frame(vm, &w, frame, "about:srcdoc", None);
        let doc = srcdoc_document(vm, &text, sandbox.allows_scripts());
        let parent = env.dom.borrow().node_document(frame);
        crate::csp::inherit(&env, Some(parent), Some(doc));
        let sandbox = crate::csp::sandboxed(&env, doc, sandbox);
        let creator = if sandbox.active && !sandbox.same_origin {
            opaque_origin()
        } else {
            creator
        };
        set_frame_document(vm, frame, doc, &creator, sandbox);
        if let Some(h) = env.hooks() {
            h.frame_document_ready(vm, frame, sandbox.allows_scripts());
        }
        return;
    }
    let url = src
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| rustomium_url::Url::parse(&base).ok()?.join(s).ok())
        .map(|u| u.href());
    // An `<object>` without data shows its fallback content.
    if url.is_none() && is_object(vm, frame) {
        object_load_failed(vm, frame);
        return;
    }
    match url {
        // (The document that is there, at first about:blank, runs it.)
        Some(u) if crate::javascript_url::is_one(&u) => {
            let p = crate::navigation::NavParams {
                source_element: Some(frame),
                ..Default::default()
            };
            crate::javascript_url::navigate(vm, Some(frame), &u, &p, initial);
            if initial {
                update_window(&env, w.global, |w| {
                    w.sandbox.set(sandbox);
                    *w.origin.borrow_mut() = creator.clone();
                });
                crate::crypto::apply_secure_context(vm, w.realm);
            }
        }
        Some(mut u) if u != "about:blank" => {
            let same_document = !initial && goes_to_fragment(&env, &w, &u);
            if same_document && w.remote.get() == 0 {
                let current = document_url(&env, &w).unwrap_or_default();
                navigate_frame_fragment(vm, &w, &current, &u);
                return;
            }
            if !same_document {
                crate::submission::superseded(&env, crate::submission::Target::Frame(frame));
                drop_frame_load(&env, frame);
            }
            if !same_document && crate::csp::frame(&env, frame, &mut u) {
                crate::oopif::navigate_frame(vm, &w, frame, "about:blank", None);
                fail_frame(vm, frame, &u, None, true);
                return;
            }
            // A cross-site document loads in its own process.
            if crate::oopif::navigate_frame(vm, &w, frame, &u, None) {
                update_window(&env, w.global, |w| w.sandbox.set(sandbox));
                return;
            }
            update_window(&env, w.global, |w| {
                w.sandbox.set(sandbox);
                // The initial `about:blank` shown until the document
                // arrives already has the sandbox's opaque origin.
                if initial {
                    *w.origin.borrow_mut() = creator.clone();
                }
            });
            env.state.borrow_mut().frame_attributes = true;
            let result = match env.hooks() {
                Some(h) => h.load_frame(vm, frame, &u),
                None => crate::state::FrameLoad::Failed,
            };
            env.state.borrow_mut().frame_attributes = false;
            match result {
                crate::state::FrameLoad::Document(doc) => {
                    navigate_frame(vm, frame, doc, &u);
                }
                result => frame_not_loaded(vm, frame, &u, result, true),
            }
        }
        _ => {
            crate::oopif::navigate_frame(vm, &w, frame, "about:blank", None);
            if !initial {
                crate::submission::superseded(&env, crate::submission::Target::Frame(frame));
                drop_frame_load(&env, frame);
                let doc = about_blank(vm);
                let parent = env.dom.borrow().node_document(frame);
                crate::csp::inherit(&env, Some(parent), Some(doc));
                set_frame_document(vm, frame, doc, &creator, sandbox);
            } else {
                update_window(&env, w.global, |w| {
                    w.sandbox.set(sandbox);
                    *w.origin.borrow_mut() = creator.clone();
                });
                crate::crypto::apply_secure_context(vm, w.realm);
            }
            // The initial about:blank of an iframe fires `load` right away
            // ("iframe load event steps" during insertion); a later change
            // back to about:blank fires it as a task.
            if initial {
                let w = crate::rt::wrap_node(vm, frame);
                let _ = crate::dom::events::fire_event(vm, w, "load", false, false);
            } else if let Some(h) = env.hooks() {
                h.frame_loaded(vm, frame);
            }
        }
    }
}

/// Another navigation of `frame` replaces the one that loads.
fn drop_frame_load(env: &Env, frame: NodeId) {
    if let Some(h) = env.hooks() {
        h.frame_load_dropped(frame);
    }
}

/// Whether the frame window `w` is on its way to a document that the script
/// runtime has not heard of: one in another process, or what a
/// `javascript:` URL makes.
pub fn loads_elsewhere(env: &Env, w: &WindowInfo) -> bool {
    if w.remote.get() != 0 && w.remote_load.get().busy {
        return true;
    }
    // (The task may have gone with the window it was for.)
    w.script_url.get().is_some_and(|f| {
        let st = env.state.borrow();
        let mut timers = st.timers.iter();
        timers.any(|t| matches!(t.callback, Value::Object(o) if o == f))
    })
}

/// The frames in other processes are not waited for any more.
pub fn stop_remote_loads(env: &Env) {
    for w in env.windows.borrow().iter() {
        stop_remote_load(w);
    }
}

fn stop_remote_load(w: &WindowInfo) {
    let load = w.remote_load.get();
    w.remote_load.set(crate::state::RemoteLoad {
        busy: false,
        ..load
    });
}

/// `window.stop()`: the navigations of the window `global`, if it is a
/// frame's, and of the frames in it are given up.
pub(crate) fn stop_navigations(env: &Env, global: ObjRef) {
    let mut inside = vec![global];
    let mut frames = Vec::new();
    // (A window comes after its parent.)
    for w in env.windows.borrow().iter() {
        if w.parent.is_some_and(|p| inside.contains(&p)) {
            inside.push(w.global);
        }
        if inside.contains(&w.global)
            && let Some(f) = w.frame
        {
            stop_remote_load(w);
            frames.push(f);
        }
    }
    for f in frames {
        drop_frame_load(env, f);
    }
}

/// Installs `doc` as the frame's document with the given origin.
fn set_frame_document(
    vm: &mut Vm,
    frame: NodeId,
    doc: NodeId,
    origin: &str,
    sandbox: crate::state::Sandbox,
) {
    let env = env(vm);
    let Some(w) = window_for_frame(&env, frame) else {
        return;
    };
    update_window(&env, w.global, |w| {
        w.document.set(Some(doc));
        w.refused.set(false);
        *w.origin.borrow_mut() = origin.to_owned();
        w.sandbox.set(sandbox);
    });
    if let Some(h) = vm.host_data_mut(w.global) {
        h.external = Some(doc.to_bits());
    }
    crate::loadtiming::document_set(vm, w.realm, doc);
    crate::crypto::apply_secure_context(vm, w.realm);
    connect_frames_in(vm, doc);
    crate::media::connect_media_in(vm, doc);
    frames_changed(vm);
}

/// A frame's document arrived (a [`crate::FrameLoad::Pending`] load or a
/// synchronous one): installs it (its origin from `url`, or opaque when
/// sandboxed), then runs its scripts and load events through the hooks.
pub fn navigate_frame(vm: &mut Vm, frame: NodeId, doc: NodeId, url: &str) {
    // (Where the redirects led, which `url` may not know.)
    let led = {
        let env = env(vm);
        let dom = env.dom.borrow();
        dom.document_data(doc)
            .and_then(|d| d.url.as_deref())
            .filter(|u| u.starts_with("http") && url.starts_with("http"))
            .map(str::to_owned)
    };
    navigate_frame_as(vm, frame, doc, led.as_deref().unwrap_or(url), None, false);
}

/// The frame cannot or may not show `url`: it shows an error page (`page`;
/// `None`: the embedder's, if it has one) of an opaque origin, with the
/// usual load events. An `<object>` shows its fallback content instead if
/// this is the load of its `own` attributes.
pub fn fail_frame(vm: &mut Vm, frame: NodeId, url: &str, page: Option<&str>, own: bool) {
    if own && object_load_failed(vm, frame) {
        return;
    }
    let theirs = match page {
        Some(_) => None,
        None => env(vm).hooks().and_then(|h| h.error_page(url)),
    };
    let doc = match page.or(theirs.as_deref()) {
        Some(page) => crate::dom::node::with_dom_mut(vm, |d| {
            rustomium_dom::parse_document(d, page, rustomium_dom::ParseOptions::default())
        }),
        None => about_blank(vm),
    };
    crate::dom::node::with_dom_mut(vm, |d| {
        if let Some(data) = d.document_data_mut(doc) {
            data.url = Some(url.into());
        }
    });
    navigate_frame_as(vm, frame, doc, url, None, true);
}

/// What the frame does when [`crate::ScriptHooks::load_frame`] had no
/// document for `url`.
fn frame_not_loaded(
    vm: &mut Vm,
    frame: NodeId,
    url: &str,
    result: crate::state::FrameLoad,
    own: bool,
) {
    use crate::state::FrameLoad;
    match result {
        FrameLoad::Refused | FrameLoad::Failed => fail_frame(vm, frame, url, None, own),
        FrameLoad::Nothing => {
            if own {
                object_load_failed(vm, frame);
            }
        }
        FrameLoad::Document(_) | FrameLoad::Pending => {}
    }
}

/// Whether the answer to a navigation of `frame` may be downloaded.
pub fn download_allowed(vm: &mut Vm, frame: NodeId) -> bool {
    let window = window_for_frame(&env(vm), frame);
    window.is_some_and(|w| crate::submission::downloads_allowed(vm, &w))
}

/// Whether `node`'s document may start a download (`<a download>`).
pub fn download_allowed_from(vm: &mut Vm, node: NodeId) -> bool {
    let env = env(vm);
    let document = env.dom.borrow().node_document(node);
    let window = window_for_document(&env, document);
    window.is_none_or(|w| crate::submission::downloads_allowed(vm, &w))
}

/// [`navigate_frame`]; an `about:blank` document gets the origin and the
/// policies of `initiator`, who navigated the frame, or without one its
/// parent's. `error`: the document says why there is none at `url`.
fn navigate_frame_as(
    vm: &mut Vm,
    frame: NodeId,
    doc: NodeId,
    url: &str,
    initiator: Option<WindowInfo>,
    error: bool,
) {
    let env = env(vm);
    let Some(mut w) = window_for_frame(&env, frame) else {
        return;
    };
    // Only the initial about:blank document hands its Window over to the
    // document that replaces it; any other navigation gets a new Window
    // (realm, global object, listeners), or the previous document's
    // `load` listeners and globals would see the new one.
    let initial = w.provisional.get() || frame_shows_initial_document(vm, &w);
    let left = (!initial).then(|| {
        let since = crate::loadtiming::start_clock(&env);
        (since, w.origin.borrow().clone())
    });
    if !initial {
        w = new_window_for(vm, &w);
    }
    if !error
        && ["about:", "blob:", "data:"]
            .iter()
            .any(|s| url.starts_with(s))
    {
        let from = initiator
            .as_ref()
            .and_then(|w| w.document.get())
            .unwrap_or_else(|| env.dom.borrow().node_document(frame));
        crate::csp::inherit(&env, Some(from), Some(doc));
    }
    // (Not the window's: those may be of the policies of the last document.)
    let sandbox = {
        let dom = env.dom.borrow();
        crate::state::Sandbox::parse(dom.get_attribute(frame, "sandbox"))
    };
    let sandbox = crate::csp::sandboxed(&env, doc, sandbox);
    let origin = if error || (sandbox.active && !sandbox.same_origin) {
        opaque_origin()
    } else {
        let creator = initiator
            .map(|w| w.origin.borrow().clone())
            .or_else(|| w.parent.map(|p| window_origin(&env, p)));
        match creator {
            // (Object URLs are `data:` URLs here; it may be revoked by now.)
            Some(creator) if crate::workers::was_object_url(url) => creator,
            creator => origin_of_url(url, creator.as_deref()),
        }
    };
    crate::dom::node::with_dom_mut(vm, |d| {
        if let Some(data) = d.document_data_mut(doc) {
            data.scripting_enabled = sandbox.allows_scripts();
        }
    });
    update_window(&env, w.global, |w| w.fallback.set(false));
    if let Some((since, last)) = left {
        crate::loadtiming::unloaded(&env, doc, since, last == origin);
    }
    set_frame_document(vm, frame, doc, &origin, sandbox);
    update_window(&env, w.global, |w| {
        w.provisional.set(initial);
        w.refused.set(error);
    });
    if initial {
        crate::workers::service::replace_client_document(vm, w.realm);
    }
    if let Some(h) = env.hooks() {
        h.frame_document_ready(vm, frame, sandbox.allows_scripts());
    }
}

/// Whether the window `w` still shows its initial `about:blank` document.
fn frame_shows_initial_document(vm: &Vm, w: &WindowInfo) -> bool {
    w.document.get().is_none_or(|d| {
        crate::dom::node::with_dom(vm, |dom| {
            dom.document_data(d).is_none_or(|data| data.url.is_none())
        })
    })
}

/// Whether the frame `frame` still shows its initial `about:blank`
/// document (its first navigation has not completed).
pub fn frame_is_initial(vm: &Vm, frame: NodeId) -> bool {
    window_for_frame(&env(vm), frame).is_some_and(|w| frame_shows_initial_document(vm, &w))
}

/// Whether the frame's document is provisional (see
/// [`WindowInfo::provisional`]).
pub fn frame_is_provisional(env: &Env, frame: NodeId) -> bool {
    window_for_frame(env, frame).is_some_and(|w| w.provisional.get())
}

/// The frame's `load` event fired: its document is no longer provisional.
pub fn frame_load_fired(env: &Env, frame: NodeId) {
    if let Some(w) = env.windows.borrow().iter().find(|w| w.frame == Some(frame)) {
        w.provisional.set(false);
    }
}

/// Replaces the Window of a frame's browsing context (`w`) with a new one
/// (a new realm and global object) and returns it.
fn new_window_for(vm: &mut Vm, w: &WindowInfo) -> WindowInfo {
    let env = env(vm);
    let realm = vm.create_realm();
    let global = setup_window_realm(vm, realm);
    let mut out = w.clone();
    if let Some(slot) = env
        .windows
        .borrow_mut()
        .iter_mut()
        .find(|x| x.global == w.global)
    {
        slot.realm = realm;
        slot.global = global;
        slot.provisional.set(false);
        slot.script_url.set(None);
        out = slot.clone();
    }
    // Windows whose parent was the replaced one follow it (their documents
    // are discarded with the old document anyway).
    for x in env.windows.borrow_mut().iter_mut() {
        if x.parent == Some(w.global) {
            x.parent = Some(global);
        }
    }
    if let Some(p) = w.parent {
        reindex_frames(vm, p);
    }
    discard_window(vm, w, false);
    out
}

/// The document of the window whose global object is `global`, also after
/// the window was discarded (a Window's document never changes; scripts of
/// a discarded window may still hold it).
pub fn window_document(vm: &Vm, global: ObjRef) -> Option<NodeId> {
    let env = env(vm);
    if let Some(d) = window_for_global(&env, global).and_then(|w| w.document.get()) {
        return Some(d);
    }
    let bits = vm.host_data(global).and_then(|h| h.external)?;
    let d = NodeId::from_bits(bits);
    env.dom.borrow().contains(d).then_some(d)
}

/// Queues `pagehide` and `unload` for removed frame window `global` in a
/// task.
fn queue_removed_frame_unload(vm: &mut Vm, global: ObjRef) {
    let f = vm.new_native_with_slots(
        "unloadRemovedFrame",
        0,
        |vm: &mut Vm, c: &oxide_js::vm::CallCtx<'_>| {
            if let Some(Value::Object(g)) = vm.native_slots(c.callee).first().cloned() {
                crate::dom::events::fire_page_transition(vm, g, "pagehide", false)?;
                crate::dom::events::fire_event(vm, g, "unload", false, false)?;
            }
            Ok(Value::Undefined)
        },
        false,
        vec![Value::Object(global)],
    );
    crate::dom::window::add_timer(vm, Value::Object(f), Vec::new(), 0.0, false);
}

/// Discards the window `w` (removed from [`Env::windows`] or replaced
/// there): drops what the page keeps for it (timers, animation frame
/// callbacks, per-realm hooks, custom element registry, its document's
/// selection and focus) and detaches its realm, so the window, its
/// document and everything its scripts built become garbage once nothing
/// else refers to them. Scripts of other windows may still hold its
/// objects; those keep working.
///
/// <https://html.spec.whatwg.org/multipage/document-lifecycle.html#destroy-a-document>
/// `detached`: the frame was removed (not navigated to a new document).
fn discard_window(vm: &mut Vm, w: &WindowInfo, detached: bool) {
    // The Navigation API of a removed frame aborts its ongoing navigation
    // and rejects its pending traversals ("inform the navigation API about
    // child navigable destruction").
    // "Unload a document": `pagehide` and `unload` (the Navigation API
    // refuses new navigations meanwhile). A removed frame's document is
    // unloaded in a task ("destroy a document and its descendants"): no
    // script runs while the removal is still going on. With nothing to
    // observe the events, no task is queued (it would keep the removed
    // window's realm alive until timers run).
    if detached {
        if crate::dom::events::window_listens(vm, w.global, &["pagehide", "unload"]) {
            queue_removed_frame_unload(vm, w.global);
        }
    } else {
        let saved = vm.realm;
        vm.realm = w.realm;
        if let Some(f) = realm_hook(vm, w.realm, "unloading") {
            let _ = vm.call(&f, Value::Undefined, &[Value::Bool(true)]);
        }
        let _ = crate::dom::events::fire_page_transition(vm, w.global, "pagehide", false);
        let _ = crate::dom::events::fire_event(vm, w.global, "unload", false, false);
        if let Some(f) = realm_hook(vm, w.realm, "unloading") {
            let _ = vm.call(&f, Value::Undefined, &[Value::Bool(false)]);
        }
        vm.realm = saved;
    }
    if let Some(f) = realm_hook(vm, w.realm, "destroy") {
        let saved = vm.realm;
        vm.realm = w.realm;
        if let Err(t) = vm.call(&f, Value::Undefined, &[Value::Bool(detached)]) {
            let _ = crate::dom::events::report_exception(vm, t);
        }
        vm.realm = saved;
    }
    crate::browser::refuse_fullscreen_requests(vm, w.realm);
    // Its Web Locks are released, its lock requests dropped.
    crate::locks::release_realm(vm, w.realm);
    // Its screen wake locks too.
    crate::wakelock::discard_realm(vm, w.realm);
    crate::geolocation::discard_realm(vm, w.realm);
    crate::pip::discard_realm(vm, w.realm);
    crate::speech::discard_realm(vm, w.realm);
    crate::desktop::discard_realm(vm, w.realm);
    // Its recordings end.
    crate::mediajobs::discard_realm(vm, w.realm);
    let env = env(vm);
    let realm = w.realm;
    let doc = w.document.get();
    let callbacks = {
        let mut st = env.state.borrow_mut();
        // "Clear the map of active timers" (and the tasks queued for the
        // window: message events, storage results).
        st.timers.retain(|t| t.realm != Some(realm));
        st.realm_hooks.retain(|(r, _, _)| *r != realm);
        st.cross_origin_wrapped
            .retain(|(r, g)| *r != realm && *g != w.global);
        st.layout_observers.retain(|o| o.realm != realm);
        st.script_realms.retain(|(_, r)| *r != realm);
        st.reporting.discard_realm(realm);
        crate::websocket::discard_realm(&env, realm);
        crate::netstream::discard_realm(&env, realm);
        crate::webrtc::discard_realm(&env, realm);
        crate::webaudio::discard_realm(&env, realm);
        st.time_origins.remove(&realm);
        st.opaque_sheets.remove(&realm);
        if let (Some(f), Some(d)) = (st.focused, doc) {
            let dom = env.dom.borrow();
            if !dom.contains(f) || dom.node_document(f) == d {
                st.focused = None;
            }
        }
        (
            std::mem::take(&mut st.animation_frame_callbacks),
            std::mem::take(&mut st.net_callbacks),
        )
    };
    let (callbacks, net_callbacks) = callbacks;
    let mut theirs = |cb: &Value| {
        cb.as_object()
            .is_some_and(|o| vm.get_function_realm(o).is_ok_and(|r| r == realm))
    };
    // Animation frame callbacks belong to the document of their realm.
    let mut keep: Vec<(u32, Value)> = callbacks
        .into_iter()
        .filter(|(_, cb)| !theirs(cb))
        .collect();
    // "Abort the document's fetch group": the responses of the requests
    // its scripts started (`fetch()`, XHR, event sources, also the answers
    // to its requests to the browser) are dropped when they arrive. Until
    // then, which is never for a stream that stays open, the callbacks
    // would keep the window's realm alive.
    let mut keep_net: Vec<(u64, Value)> = net_callbacks
        .into_iter()
        .filter(|(_, cb)| !theirs(cb))
        .collect();
    {
        let mut st = env.state.borrow_mut();
        keep.append(&mut st.animation_frame_callbacks);
        st.animation_frame_callbacks = keep;
        keep_net.append(&mut st.net_callbacks);
        st.net_callbacks = keep_net;
    }
    crate::dom::custom_elements::discard_registry(&env, w.global);
    crate::media::discard_realm(&env, realm);
    let _ = crate::workers::service::discard_client_realm(vm, realm);
    crate::workers::discard_realm(vm, realm);
    if let Some(d) = doc {
        let mut dom = env.dom.borrow_mut();
        if dom.contains(d) {
            dom.remove_selection(d);
        }
    }
    vm.detach_realm(realm);
}

/// Whether `el` is an `<object>` element.
fn is_object(vm: &Vm, el: NodeId) -> bool {
    crate::dom::node::with_dom(vm, |d| d.contains(el) && d.is_html_element(el, "object"))
}

/// An `<object>`'s data could not be shown as a document (it failed to
/// load, was not a document type, or there is none): the element shows its
/// fallback content and gets an `error` event. Returns false for other
/// elements.
pub fn object_load_failed(vm: &mut Vm, el: NodeId) -> bool {
    if !is_object(vm, el) {
        return false;
    }
    let env = env(vm);
    if let Some(w) = window_for_frame(&env, el) {
        update_window(&env, w.global, |w| w.fallback.set(true));
        frames_changed(vm);
    }
    let has_data = crate::dom::node::with_dom(vm, |d| {
        d.get_attribute(el, "data")
            .is_some_and(|v| !v.trim().is_empty())
    });
    if has_data {
        let w = crate::rt::wrap_node(vm, el);
        let _ = crate::dom::events::fire_event(vm, w, "error", false, false);
    }
    true
}

/// The document a frame element (`iframe`, or `object` showing a document)
/// exposes to scripts: `None` for cross-origin documents and objects that
/// show their fallback content.
pub fn frame_content_document(vm: &Vm, el: NodeId) -> Option<NodeId> {
    let env = env(vm);
    window_for_frame(&env, el)
        .filter(|w| !w.fallback.get() && can_access(vm, w.global))
        .and_then(|w| w.document.get())
}

/// The `WindowProxy` of a frame element (see [`frame_content_document`]).
pub fn frame_content_window(vm: &mut Vm, el: NodeId) -> Option<ObjRef> {
    let env = env(vm);
    window_for_frame(&env, el)
        .filter(|w| !w.fallback.get())
        .map(|w| window_value(vm, w.global))
}

/// `getSVGDocument()`: the content document if it is an SVG document
/// (loaded as `image/svg+xml`).
pub fn frame_svg_document(vm: &Vm, el: NodeId) -> Option<NodeId> {
    let doc = frame_content_document(vm, el)?;
    crate::dom::node::with_dom(vm, |d| {
        d.document_data(doc)
            .is_some_and(|data| data.content_type.as_deref() == Some("image/svg+xml"))
    })
    .then_some(doc)
}

/// The `src` / `srcdoc` attribute of a connected frame (or the `data`
/// attribute of an `<object>`) changed.
pub fn frame_attribute_changed(vm: &mut Vm, el: NodeId, local: &str) {
    if local == "data" && is_object(vm, el) {
        if window_for_frame(&env(vm), el).is_some() {
            process_frame_attributes(vm, el, false);
        } else {
            connect_frame(vm, el);
        }
        return;
    }
    if !matches!(local, "src" | "srcdoc") {
        return;
    }
    // An `<embed>` gets its nested document (a PDF viewer, an SVG or HTML
    // document) once it has a `src`.
    if local == "src"
        && crate::dom::node::with_dom(vm, |d| d.contains(el) && d.is_html_element(el, "embed"))
    {
        if window_for_frame(&env(vm), el).is_some() {
            process_frame_attributes(vm, el, false);
        } else {
            connect_frame(vm, el);
        }
        return;
    }
    let is_frame = crate::dom::node::with_dom(vm, |d| {
        d.contains(el) && (d.is_html_element(el, "iframe") || d.is_html_element(el, "frame"))
    });
    if is_frame && window_for_frame(&env(vm), el).is_some() {
        process_frame_attributes(vm, el, false);
    }
}

/// Discards the browsing contexts of frames that are no longer connected.
pub fn disconnect_frames(vm: &mut Vm) {
    let env = env(vm);
    let gone: Vec<WindowInfo> = {
        let dom = env.dom.borrow();
        env.windows
            .borrow()
            .iter()
            .filter(|w| {
                w.frame
                    .is_some_and(|f| !dom.contains(f) || !dom.is_connected(f))
            })
            .cloned()
            .collect()
    };
    if gone.is_empty() {
        return;
    }
    let parents: Vec<ObjRef> = gone.iter().filter_map(|w| w.parent).collect();
    let mut unloaded: Vec<NodeId> = gone.iter().filter_map(|w| w.document.get()).collect();
    let mut discarded = gone.clone();
    env.windows
        .borrow_mut()
        .retain(|w| !gone.iter().any(|g| g.global == w.global));
    // Descendants of discarded windows go too.
    loop {
        let orphans: Vec<ObjRef> = env
            .windows
            .borrow()
            .iter()
            .filter(|w| {
                w.parent
                    .is_some_and(|p| window_for_global(&env, p).is_none())
            })
            .map(|w| w.global)
            .collect();
        if orphans.is_empty() {
            break;
        }
        unloaded.extend(
            env.windows
                .borrow()
                .iter()
                .filter(|w| orphans.contains(&w.global))
                .filter_map(|w| w.document.get()),
        );
        discarded.extend(
            env.windows
                .borrow()
                .iter()
                .filter(|w| orphans.contains(&w.global))
                .cloned(),
        );
        env.windows
            .borrow_mut()
            .retain(|w| !orphans.contains(&w.global));
    }
    // "Unload a document": a visible document becomes hidden
    // (`visibilitychange`, queued here: the removal is still running).
    if !env.state.borrow().hidden && !unloaded.is_empty() {
        let targets: Vec<Value> = unloaded
            .into_iter()
            .map(|d| Value::Object(crate::rt::wrap_node(vm, d)))
            .collect();
        let f = vm.new_native_with_slots(
            "unloadVisibility",
            0,
            |vm: &mut Vm, c: &oxide_js::vm::CallCtx<'_>| {
                for t in vm.native_slots(c.callee).to_vec() {
                    if let Value::Object(o) = t {
                        crate::dom::events::fire_event(vm, o, "visibilitychange", true, false)?;
                    }
                }
                Ok(Value::Undefined)
            },
            false,
            targets,
        );
        crate::dom::window::add_timer(vm, Value::Object(f), Vec::new(), 0.0, false);
    }
    for p in parents {
        reindex_frames(vm, p);
    }
    for w in &discarded {
        crate::oopif::discarded(&env, w);
        discard_window(vm, w, true);
    }
}

/// Redefines the indexed properties (`window[i]`) of the window `global`.
fn reindex_frames(vm: &mut Vm, global: ObjRef) {
    let env = env(vm);
    let children: Vec<ObjRef> = env
        .windows
        .borrow()
        .iter()
        .filter(|w| w.parent == Some(global))
        .map(|w| w.global)
        .collect();
    for i in children.len()..children.len() + MAX_FRAME_DEPTH * 8 {
        let key = PropertyKey::from_u64(i as u64);
        if !matches!(vm.get_own_property(global, &key), Ok(Some(_))) {
            break;
        }
        let _ = vm.delete(global, &key);
    }
    for i in 0..children.len() {
        define_frame_index(vm, global, i);
    }
}

/// The frame named `name` among the descendants of the window `global`
/// (for `target` / `window.open` navigation), breadth first.
pub fn find_named_frame(env: &Env, global: ObjRef, name: &str) -> Option<NodeId> {
    let mut queue = vec![global];
    let mut seen = 0;
    while let Some(g) = queue.first().copied() {
        queue.remove(0);
        seen += 1;
        if seen > 4096 {
            break;
        }
        for c in env.windows.borrow().iter().filter(|w| w.parent == Some(g)) {
            if let Some(f) = c.frame
                && frame_target_name(env, f).as_deref() == Some(name)
            {
                return Some(f);
            }
            queue.push(c.global);
        }
    }
    None
}

/// Navigates the frame `frame` to `url` (relative to the frame's
/// document), as for `location.href = url` or a link with a matching
/// `target`.
pub fn navigate_frame_to(vm: &mut Vm, frame: NodeId, url: &str) {
    navigate_frame_with(vm, frame, url, &crate::navigation::NavParams::default());
}

/// [`navigate_frame_to`] with the navigation's history handling and
/// initiator: unless `params.hook` is false, the frame window's
/// Navigation API sees the navigation first (it handles same-document
/// navigations itself and may cancel or intercept the others).
pub fn navigate_frame_with(
    vm: &mut Vm,
    frame: NodeId,
    url: &str,
    params: &crate::navigation::NavParams,
) {
    let env = env(vm);
    let Some(w) = window_for_frame(&env, frame) else {
        return;
    };
    let base = w
        .document
        .get()
        .and_then(|d| {
            env.dom
                .borrow()
                .document_data(d)
                .and_then(|d| d.url.as_deref().map(str::to_owned))
        })
        .filter(|u| !u.starts_with("about:"))
        .unwrap_or_else(|| env.url.borrow().clone());
    let Some(abs) = rustomium_url::Url::parse(&base)
        .ok()
        .and_then(|b| b.join(url.trim()).ok())
    else {
        return;
    };
    let mut href = abs.href();
    if crate::javascript_url::is_one(&href) {
        crate::javascript_url::navigate(vm, Some(frame), &href, params, false);
        return;
    }
    let asks = params.hook && !params.continued;
    if asks && !crate::navigation::nav_hook(vm, w.realm, &href, params) {
        return;
    }
    // A fragment navigation stays in the document (and its Window).
    let reloads = params.cross_document || params.continued || params.posts();
    let same_document = !reloads && goes_to_fragment(&env, &w, &href);
    if same_document && w.remote.get() == 0 {
        let current = document_url(&env, &w).unwrap_or_default();
        navigate_frame_fragment(vm, &w, &current, &href);
        return;
    }
    if !same_document && params.form.is_none() {
        crate::submission::superseded(&env, crate::submission::Target::Frame(frame));
    }
    if !same_document && !params.continued {
        crate::unload::before_unload_frame(vm, w.global);
        if window_for_frame(&env, frame).is_none_or(|now| now.realm != w.realm) {
            // Its handlers removed the frame, or showed something else there.
            return;
        }
    }
    if !same_document {
        drop_frame_load(&env, frame);
    }
    if !same_document && crate::csp::frame(&env, frame, &mut href) {
        crate::oopif::navigate_frame(vm, &w, frame, "about:blank", None);
        fail_frame(vm, frame, &href, None, false);
        return;
    }
    if crate::oopif::navigate_frame(vm, &w, frame, &href, params.form.as_deref()) {
        return;
    }
    if href == "about:blank" {
        let initiator = params.initiator.and_then(|r| window_for_realm(&env, r));
        let doc = about_blank(vm);
        navigate_frame_as(vm, frame, doc, &href, initiator, false);
        return;
    }
    // The document of the frame's `srcdoc`, again.
    if href == "about:srcdoc"
        && env.dom.borrow().is_html_element(frame, "iframe")
        && env.dom.borrow().get_attribute(frame, "srcdoc").is_some()
    {
        process_frame_attributes(vm, frame, false);
        return;
    }
    env.state.borrow_mut().frame_navigation =
        crate::loadtiming::NavigationType::of(params.handling);
    env.state
        .borrow_mut()
        .frame_submission
        .clone_from(&params.form);
    let result = match env.hooks() {
        Some(h) => h.load_frame(vm, frame, &href),
        None => crate::state::FrameLoad::Failed,
    };
    env.state.borrow_mut().frame_navigation = Default::default();
    env.state.borrow_mut().frame_submission = None;
    match result {
        crate::state::FrameLoad::Document(doc) => navigate_frame(vm, frame, doc, &href),
        result => frame_not_loaded(vm, frame, &href, result, false),
    }
}

/// The URL of the document of the window `w`.
pub(crate) fn document_url(env: &Env, w: &WindowInfo) -> Option<String> {
    let dom = env.dom.borrow();
    let url = dom.document_data(w.document.get()?)?.url.as_deref()?;
    Some(url.to_owned())
}

/// Whether `url` is a place in the document the frame window `w` shows: such
/// a navigation loads nothing, and no policy has a say in it.
fn goes_to_fragment(env: &Env, w: &WindowInfo, url: &str) -> bool {
    if !url.contains('#') || w.refused.get() {
        return false;
    }
    if w.remote.get() != 0 {
        return strip_fragment(&w.remote_url.borrow()) == strip_fragment(url);
    }
    document_url(env, w).is_some_and(|u| strip_fragment(&u) == strip_fragment(url))
}

fn strip_fragment(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

/// Navigates the frame window `w` from `old` to `new`, a URL of the same
/// document with another fragment: updates the document's URL and queues a
/// `hashchange` event at the window (none when the URL is unchanged).
///
/// <https://html.spec.whatwg.org/multipage/browsing-the-web.html#scroll-to-fragid>
fn navigate_frame_fragment(vm: &mut Vm, w: &WindowInfo, old: &str, new: &str) {
    if old == new {
        return;
    }
    if let Some(d) = w.document.get() {
        crate::dom::node::with_dom_mut(vm, |dom| {
            if let Some(data) = dom.document_data_mut(d) {
                data.url = Some(new.into());
            }
        });
    }
    let f = vm.new_native_with_slots(
        "hashchange",
        0,
        |vm: &mut Vm, c: &CallCtx<'_>| {
            let slots = vm.native_slots(c.callee).to_vec();
            let (Some(Value::Object(g)), Some(old), Some(new)) =
                (slots.first(), slots.get(1), slots.get(2))
            else {
                return Ok(Value::Undefined);
            };
            let Some(w) = window_for_global(&env(vm), *g) else {
                return Ok(Value::Undefined);
            };
            let saved = vm.realm;
            vm.realm = w.realm;
            let proto = crate::rt::interface_proto(vm, &crate::generated::HASH_CHANGE_EVENT_SPEC);
            let e = crate::dom::events::new_event_object(
                vm,
                &crate::generated::HASH_CHANGE_EVENT_CLASS,
                proto,
                "hashchange",
                true,
                false,
            );
            crate::dom::events::set_field(vm, e, "oldURL", old.clone());
            crate::dom::events::set_field(vm, e, "newURL", new.clone());
            let r = crate::dom::events::dispatch(vm, w.global, e);
            vm.realm = saved;
            r.map(|_| Value::Undefined)
        },
        false,
        vec![Value::Object(w.global), Value::str(old), Value::str(new)],
    );
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    st.next_timer_id = st.next_timer_id.wrapping_add(1).max(1);
    st.timer_seq += 1;
    let (id, seq, due) = (st.next_timer_id, st.timer_seq, st.now);
    st.timers.push(crate::state::Timer {
        id,
        due,
        seq,
        callback: Value::Object(f),
        args: Vec::new(),
        repeat: None,
        nesting: 0,
        throttle: false,
        realm: Some(w.realm),
        priority: crate::scheduler::PRIORITY_NORMAL,
    });
}

/// Connects every `iframe` in `root`'s subtree, and every `<object>` with
/// data (its document is a nested browsing context, as in browsers; an
/// object whose data is not a document shows its fallback content).
pub fn connect_frames_in(vm: &mut Vm, root: NodeId) {
    let frames: Vec<NodeId> = crate::dom::node::with_dom(vm, |d| {
        if !d.contains(root) {
            return Vec::new();
        }
        d.descendants(root)
            .filter(|&n| {
                d.is_html_element(n, "iframe")
                    || (d.is_html_element(n, "object")
                        && d.get_attribute(n, "data")
                            .is_some_and(|v| !v.trim().is_empty()))
                    || (d.is_html_element(n, "embed")
                        && d.get_attribute(n, "src")
                            .is_some_and(|v| !v.trim().is_empty()))
            })
            .collect()
    });
    for f in frames {
        connect_frame(vm, f);
    }
}

/// The named properties object of a window
/// (<https://html.spec.whatwg.org/multipage/nav-history-apis.html#named-access-on-the-window-object>):
/// elements with an `id` (or a `name`, for some elements) are properties of
/// the global object.
static WINDOW_PROPERTIES_CLASS: oxide_js::vm::HostClass = oxide_js::vm::HostClass {
    name: "WindowProperties",
    parent: None,
    exotic: Some(oxide_js::vm::HostExotic {
        get_own: named_get_own,
        define_own: |_, _, _, _| Ok(Some(false)),
        set: |_, _, _, _| Ok(None),
        delete: |_, _, _| Ok(None),
        own_keys: |_, _| Ok(Vec::new()),
        prevent_extensions_fails: true,
        named: oxide_js::vm::HostNamed::Opaque,
    }),
};

/// The names an element has on its window: its `id`, and the `name` of
/// `embed`, `form`, `img` and `object` elements.
fn named_keys(e: &rustomium_dom::ElementData) -> [Option<&str>; 2] {
    let name = (e.namespace == Some(rustomium_dom::Namespace::Html)
        && matches!(&*e.local_name, "embed" | "form" | "img" | "object"))
    .then(|| e.attribute("name"))
    .flatten();
    [e.attribute("id"), name]
}

fn named_get_own(
    vm: &mut Vm,
    o: ObjRef,
    key: &PropertyKey,
    ignore_named: bool,
) -> oxide_js::vm::JsResult<Option<oxide_js::vm::PropertyDescriptor>> {
    if ignore_named || key.is_symbol() {
        return Ok(None);
    }
    let Some(Value::Object(global)) = vm.host_data(o).and_then(|h| h.slots.first().cloned()) else {
        return Ok(None);
    };
    let env = env(vm);
    let Some(w) = window_for_global(&env, global) else {
        return Ok(None);
    };
    let Some(doc) = w.document.get() else {
        return Ok(None);
    };
    let name = key.to_js_string().to_rust_string();
    if name.is_empty() {
        return Ok(None);
    }
    // Child browsing contexts by name.
    let frames: Vec<WindowInfo> = env
        .windows
        .borrow()
        .iter()
        .filter(|c| c.parent == Some(global))
        .cloned()
        .collect();
    for f in frames {
        // A removed frame's element may already be collected.
        if let Some(fr) = f.frame
            && frame_target_name(&env, fr).as_deref() == Some(name.as_str())
        {
            let value = window_value(vm, f.global);
            return Ok(Some(oxide_js::vm::PropertyDescriptor::data(
                Value::Object(value),
                crate::rt::attrs::WRITABLE | crate::rt::attrs::CONFIGURABLE,
            )));
        }
    }
    let found = crate::dom::node::with_dom(vm, |d| {
        if !d.contains(doc) {
            return None;
        }
        // Scripts probe many global names that are not defined
        // (`typeof x`), each a walk of the whole document without it.
        let cache = &mut env.lookups.window_names.borrow_mut();
        crate::dom::idmap::lookup(cache, d, doc, named_keys, &name)
    });
    Ok(found.map(|n| {
        oxide_js::vm::PropertyDescriptor::data(
            Value::Object(crate::rt::wrap_node(vm, n)),
            crate::rt::attrs::WRITABLE | crate::rt::attrs::CONFIGURABLE,
        )
    }))
}

/// Inserts the named properties object between `Window.prototype` and
/// `EventTarget.prototype`.
fn install_named_properties(vm: &mut Vm, global: ObjRef) {
    let window_proto = crate::rt::interface_proto(vm, &crate::generated::WINDOW_SPEC);
    let parent = vm.obj(window_proto).proto();
    let mut hd = HostData::new(&WINDOW_PROPERTIES_CLASS);
    hd.slots = vec![Value::Object(global)];
    let props = vm.new_object_with(parent, ObjectKind::Host(Box::new(hd)));
    let tag = PropertyKey::Symbol(vm.symbols.to_string_tag.clone());
    vm.define_value(
        props,
        tag,
        Value::str("WindowProperties"),
        crate::rt::attrs::CONFIGURABLE,
    );
    vm.set_proto_raw(window_proto, Some(props));
}

// ------------------------------------------------------------ frames prelude

/// The script-facing part of frames, in JavaScript: the cross-origin
/// `WindowProxy`/`Location` wrappers, `postMessage`, `MessageEvent` and
/// `structuredClone` (a structured serialize/deserialize in JS).
pub const FRAMES_PRELUDE: &str = include_str!("frames.js");

fn global_arg(vm: &Vm, v: &Value) -> Option<ObjRef> {
    match v {
        Value::Object(o) if window_for_global(&env(vm), *o).is_some() => Some(*o),
        _ => None,
    }
}

fn opt_window(vm: &mut Vm, w: Option<ObjRef>) -> Value {
    match w {
        Some(g) => Value::Object(window_value(vm, g)),
        None => Value::Null,
    }
}

/// The `i`-th child window of `global`.
fn child_window(env: &Env, global: ObjRef, i: usize) -> Option<ObjRef> {
    env.windows
        .borrow()
        .iter()
        .filter(|w| w.parent == Some(global))
        .nth(i)
        .map(|w| w.global)
}

/// `N.frameOf(win)`: the frame element of a window, as an opaque
/// string (`undefined`: a top-level window).
fn n_frame_of(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let window = global_arg(vm, &c.arg(0)).and_then(|g| window_for_global(&env(vm), g));
    Ok(match window.and_then(|w| w.frame) {
        Some(frame) => Value::str(&frame.to_bits().to_string()),
        None => Value::Undefined,
    })
}

/// `N.windowOf(frame, win)`: the window the frame element shows now, or
/// `win` when it shows none.
fn n_window_of(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let bits = vm.to_string(&c.arg(0))?.to_rust_string();
    let frame = bits.parse().map(NodeId::from_bits);
    let window = frame.ok().and_then(|f| window_for_frame(&env(vm), f));
    Ok(window.map_or_else(|| c.arg(1), |w| Value::Object(w.global)))
}

/// `N.registerRealmHook(name, fn)`.
pub(crate) fn n_register_realm_hook(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let name = vm.to_string(&c.arg(0))?.to_rust_string();
    let realm = vm.realm;
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    st.realm_hooks
        .retain(|(r, n, _)| !(*r == realm && *n == name));
    st.realm_hooks.push((realm, name, c.arg(1)));
    Ok(Value::Undefined)
}

/// The child windows (by window id) of the window in another process
/// `id`, from the replicated frame tree.
fn remote_children(vm: &Vm, id: u64) -> Vec<(u64, String)> {
    crate::oopif::tree_children(&env(vm), id)
}

/// The value for the window with id `id` as the current realm sees it.
fn window_by_id(vm: &mut Vm, id: u64) -> Value {
    let o = crate::oopif::object_for(vm, id);
    Value::Object(window_value(vm, o))
}

/// The local window (an embedder's out-of-process frame) `v`, if any.
fn local_global(vm: &Vm, v: &Value) -> Option<WindowInfo> {
    match v {
        Value::Object(o) => window_for_global(&env(vm), *o),
        _ => None,
    }
}

/// `N.isRemote(win)`: whether `win` is a window in another process.
fn n_is_remote(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Bool(
        crate::oopif::remote_id(vm, &c.arg(0)).is_some(),
    ))
}

/// `N.child(win, i)`: the `i`-th child window (wrapped), or `undefined`.
fn n_child(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(id) = crate::oopif::remote_id(vm, &c.arg(0)) {
        let i = vm.to_number(&c.arg(1))?;
        if !(i >= 0.0 && i.fract() == 0.0) {
            return Ok(Value::Undefined);
        }
        return Ok(match remote_children(vm, id).get(i as usize) {
            Some((child, _)) => window_by_id(vm, *child),
            None => Value::Undefined,
        });
    }
    let Some(g) = global_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let i = vm.to_number(&c.arg(1))?;
    if !(i >= 0.0 && i.fract() == 0.0) {
        return Ok(Value::Undefined);
    }
    let env = env(vm);
    Ok(match child_window(&env, g, i as usize) {
        Some(w) => Value::Object(window_value(vm, w)),
        None => Value::Undefined,
    })
}

/// `N.childNamed(win, name)`: the child window whose frame element is
/// named `name` (wrapped), or `undefined`. Cross-origin windows expose
/// their children by name (HTML, the WindowProxy's \[\[GetOwnProperty\]\]:
/// "document-tree child navigable target name property set").
fn n_child_named(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(id) = crate::oopif::remote_id(vm, &c.arg(0)) {
        let name = vm.to_string(&c.arg(1))?.to_rust_string();
        if name.is_empty() {
            return Ok(Value::Undefined);
        }
        let child = remote_children(vm, id)
            .into_iter()
            .find(|(_, n)| *n == name);
        return Ok(match child {
            Some((child, _)) => window_by_id(vm, child),
            None => Value::Undefined,
        });
    }
    let Some(g) = global_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let name = vm.to_string(&c.arg(1))?.to_rust_string();
    if name.is_empty() {
        return Ok(Value::Undefined);
    }
    let env = env(vm);
    let child = env
        .windows
        .borrow()
        .iter()
        .filter(|w| w.parent == Some(g))
        .find(|w| {
            w.frame
                .is_some_and(|f| frame_target_name(&env, f).as_deref() == Some(name.as_str()))
        })
        .map(|w| w.global);
    Ok(match child {
        Some(w) => Value::Object(window_value(vm, w)),
        None => Value::Undefined,
    })
}

/// `N.count(win)`: number of child windows.
fn n_count(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(id) = crate::oopif::remote_id(vm, &c.arg(0)) {
        return Ok(Value::Number(remote_children(vm, id).len() as f64));
    }
    let Some(g) = global_arg(vm, &c.arg(0)) else {
        return Ok(Value::Number(0.0));
    };
    let env = env(vm);
    let n = env
        .windows
        .borrow()
        .iter()
        .filter(|w| w.parent == Some(g))
        .count();
    Ok(Value::Number(n as f64))
}

/// `N.parent(win)` (wrapped).
fn n_parent(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(id) = crate::oopif::remote_id(vm, &c.arg(0)) {
        // An embedder's own remote frame: its parent is local.
        if let Some(p) = local_global(vm, &c.arg(0)).and_then(|w| w.parent) {
            return Ok(opt_window(vm, Some(p)));
        }
        let p = crate::oopif::tree_parent(&env(vm), id).unwrap_or(id);
        return Ok(window_by_id(vm, p));
    }
    let Some(g) = global_arg(vm, &c.arg(0)) else {
        return Ok(Value::Null);
    };
    let env = env(vm);
    if let Some(p) = crate::oopif::root_parent(&env, g) {
        return Ok(window_by_id(vm, p));
    }
    let p = window_for_global(&env, g)
        .and_then(|w| w.parent)
        .unwrap_or(g);
    Ok(opt_window(vm, Some(p)))
}

/// `N.top(win)` (wrapped).
fn n_top(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let env = env(vm);
    let remote = crate::oopif::remote_id(vm, &c.arg(0)).is_some();
    if (remote || crate::oopif::context(&env).is_some())
        && let Some(top) = crate::oopif::top_id(&env)
    {
        return Ok(window_by_id(vm, top));
    }
    let Some(mut g) = global_arg(vm, &c.arg(0)) else {
        return Ok(Value::Null);
    };
    for _ in 0..=MAX_FRAME_DEPTH + 1 {
        match window_for_global(&env, g).and_then(|w| w.parent) {
            Some(p) => g = p,
            None => break,
        }
    }
    Ok(opt_window(vm, Some(g)))
}

/// `N.wrap(win)`: the window as the current realm may see it.
/// `N.accessible(win)`: the window itself when the current realm may
/// access it (same origin-domain, in this process), else null.
fn n_accessible(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if crate::oopif::remote_id(vm, &c.arg(0)).is_some() {
        return Ok(Value::Null);
    }
    Ok(match global_arg(vm, &c.arg(0)) {
        Some(g) if can_access(vm, g) => Value::Object(g),
        _ => Value::Null,
    })
}

fn n_wrap(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(id) = crate::oopif::remote_id(vm, &c.arg(0)) {
        return Ok(window_by_id(vm, id));
    }
    let g = global_arg(vm, &c.arg(0));
    Ok(opt_window(vm, g))
}

/// `N.origin(win)`: the window's origin as scripts see it (`win`
/// undefined: the current window's).
fn n_origin(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let env = env(vm);
    if let Some(id) = crate::oopif::remote_id(vm, &c.arg(0)) {
        return Ok(Value::str(&crate::oopif::tree_origin(&env, id)));
    }
    let g = global_arg(vm, &c.arg(0)).or_else(|| current_window(vm).map(|w| w.global));
    let o = g
        .map(|g| window_origin(&env, g))
        .unwrap_or_else(opaque_origin);
    Ok(Value::str(display_origin(&o)))
}

/// `N.navigate(win, url)`: navigates a window (cross-origin `location`
/// setter).
fn n_navigate(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(id) = crate::oopif::remote_id(vm, &c.arg(0)) {
        let url = vm.to_string(&c.arg(1))?.to_rust_string();
        let url = resolved_by_script(vm, &url);
        let replace = c.arg(2).to_boolean();
        // An embedder's own remote frame navigates like an in-process one
        // (the embedder decides where its document goes).
        match local_global(vm, &c.arg(0)).and_then(|w| w.frame) {
            Some(f) => navigate_frame_to(vm, f, &url),
            None => crate::oopif::navigate_remote(vm, id, &url, replace, None),
        }
        return Ok(Value::Undefined);
    }
    let Some(g) = global_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let url = vm.to_string(&c.arg(1))?.to_rust_string();
    let url = resolved_by_script(vm, &url);
    let w = window_for_global(&env(vm), g);
    match w.and_then(|w| w.frame) {
        Some(frame) => {
            let params = crate::navigation::NavParams {
                initiator: incumbent_window(vm).map(|w| w.realm),
                ..Default::default()
            };
            navigate_frame_with(vm, frame, &url, &params);
        }
        None => crate::view::navigate_top(vm, &url),
    }
    Ok(Value::Undefined)
}

/// `url` relative to the document of the script that navigates another
/// window, not of the one that is navigated.
/// <https://html.spec.whatwg.org/#dom-location-href>
fn resolved_by_script(vm: &Vm, url: &str) -> String {
    let base = incumbent_window(vm)
        .and_then(|w| w.document.get())
        .map(|d| crate::dom::document::document_base_url(vm, d))
        .and_then(|b| rustomium_url::Url::parse(&b).ok());
    base.and_then(|b| b.join(url.trim()).ok())
        .map_or_else(|| url.to_owned(), |u| u.href())
}

/// `N.post(target, payload, targetOrigin)`: queues a `message` event at the
/// window `target` (a task in its realm) if `targetOrigin` matches its
/// origin; the payload is deserialized by the target realm's
/// `receiveMessage` hook.
fn n_post(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(target) = global_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let env = env(vm);
    let Some(source) = incumbent_window(vm) else {
        return Ok(Value::Undefined);
    };
    let target_origin = vm.to_string(&c.arg(2))?.to_rust_string();
    let source_origin = source.origin.borrow().clone();
    let target_actual = window_origin(&env, target);
    let allowed = match target_origin.as_str() {
        "*" => true,
        "/" => source_origin == target_actual,
        o => match rustomium_url::Url::parse(o) {
            Ok(u) => u.origin().ascii_serialization() == target_actual,
            Err(_) => {
                return Err(crate::rt::dom_exception(
                    vm,
                    "SyntaxError",
                    &format!("Invalid target origin '{o}' in a call to 'postMessage'."),
                ));
            }
        },
    };
    if !allowed {
        return Ok(Value::Undefined);
    }
    let Some(realm) = window_for_global(&env, target).map(|w| w.realm) else {
        return Ok(Value::Undefined);
    };
    let Some(receiver) = realm_hook(vm, realm, "receiveMessage") else {
        return Ok(Value::Undefined);
    };
    let mut st = env.state.borrow_mut();
    st.next_timer_id = st.next_timer_id.wrapping_add(1).max(1);
    st.timer_seq += 1;
    let (id, seq, due) = (st.next_timer_id, st.timer_seq, st.now);
    st.timers.push(crate::state::Timer {
        id,
        due,
        seq,
        callback: receiver,
        args: vec![
            c.arg(1),
            Value::str(display_origin(&source_origin)),
            Value::Object(source.global),
        ],
        repeat: None,
        nesting: 0,
        throttle: false,
        realm: Some(realm),
        priority: crate::scheduler::PRIORITY_NORMAL,
    });
    Ok(Value::Undefined)
}

/// Records that scripts at `path` run in `realm` (see
/// `incumbent_window`).
pub fn register_script_realm(env: &Env, path: &str, realm: RealmId) {
    let mut st = env.state.borrow_mut();
    st.script_realms.retain(|(p, _)| p != path);
    if st.script_realms.len() >= 1024 {
        st.script_realms.remove(0);
    }
    st.script_realms.push((path.to_owned(), realm));
}

/// The realm recorded for the script (or inline module) at `path`; none for
/// those of the top-level window.
pub fn script_realm(env: &Env, path: &str) -> Option<RealmId> {
    let path = path
        .split_once("#inline-module-")
        .map_or(path, |(url, _)| url);
    let st = env.state.borrow();
    let mut realms = st.script_realms.iter().rev();
    realms.find(|(p, _)| p == path).map(|(_, r)| *r)
}

/// The script path that makes code compiled for `doc` (event handler
/// content attributes) count as that document's window in
/// `incumbent_window`, if one does: the document's URL when scripts at that
/// URL are recorded for its window, or when it is the top-level document
/// and the URL is not recorded for another window (unknown paths mean the
/// top-level window). `None` when the URL is ambiguous (e.g. several
/// `about:blank` frames).
pub(crate) fn script_path_for_document(vm: &Vm, doc: NodeId) -> Option<String> {
    let env = env(vm);
    let window = window_for_document(&env, doc)?;
    let url = crate::dom::document::document_url(vm, doc);
    let recorded = env
        .state
        .borrow()
        .script_realms
        .iter()
        .rev()
        .find(|(p, _)| *p == url)
        .map(|(_, r)| *r);
    let top = env
        .windows
        .borrow()
        .first()
        .is_some_and(|w| w.realm == window.realm);
    match recorded {
        Some(r) if r == window.realm => Some(url),
        None if top => Some(url),
        _ => None,
    }
}

/// The window of the script that called into the current native function
/// (the "incumbent"): that of the innermost stack frame outside the
/// preludes. The current realm cannot tell, as functions run in their own (a
/// same-origin `parent.postMessage` runs the parent's function).
pub(crate) fn incumbent(vm: &Vm) -> Option<WindowInfo> {
    incumbent_window(vm)
}

fn incumbent_window(vm: &Vm) -> Option<WindowInfo> {
    let env = env(vm);
    if let Some(realm) = vm.script_realm() {
        return window_for_realm(&env, realm).or_else(|| env.windows.borrow().first().cloned());
    }
    current_window(vm)
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("registerRealmHook", 2, n_register_realm_hook),
    ("frameOf", 1, n_frame_of),
    ("windowOf", 2, n_window_of),
    ("child", 2, n_child),
    ("childNamed", 2, n_child_named),
    ("count", 1, n_count),
    ("parent", 1, n_parent),
    ("top", 1, n_top),
    ("wrap", 1, n_wrap),
    ("accessible", 1, n_accessible),
    ("origin", 1, n_origin),
    ("navigate", 3, n_navigate),
    ("isRemote", 1, n_is_remote),
    ("errorStack", 1, crate::workers::clone::n_error_stack),
    ("setErrorStack", 2, crate::workers::clone::n_set_error_stack),
    (
        "isDOMException",
        1,
        crate::workers::clone::n_is_dom_exception,
    ),
    ("post", 3, n_post),
    ("trusted", 1, crate::view::n_trusted),
    ("dispatch", 2, crate::view::n_dispatch),
];

/// Runs [`FRAMES_PRELUDE`] in the current realm.
pub(crate) fn install_frames_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:frames", FRAMES_PRELUDE, NATIVES);
}

fn frame_index_getter(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let slots = vm.native_slots(c.callee).to_vec();
    let (Some(Value::Object(g)), Some(Value::Number(i))) = (slots.first(), slots.get(1)) else {
        return Ok(Value::Undefined);
    };
    let env = env(vm);
    Ok(match child_window(&env, *g, *i as usize) {
        Some(w) => Value::Object(window_value(vm, w)),
        None => Value::Undefined,
    })
}

/// Defines `window[i]` on the window `global` as an accessor returning the
/// `i`-th child window as the accessing realm may see it.
fn define_frame_index(vm: &mut Vm, global: ObjRef, i: usize) {
    let saved = vm.realm;
    if let Some(w) = window_for_global(&env(vm), global) {
        vm.realm = w.realm;
    }
    let getter = vm.new_native_closure(
        frame_index_getter,
        vec![Value::Object(global), Value::Number(i as f64)],
        0,
    );
    vm.realm = saved;
    vm.define_accessor(
        global,
        PropertyKey::from_u64(i as u64),
        Some(getter),
        None,
        crate::rt::attrs::CONFIGURABLE,
    );
}
