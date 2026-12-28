//! Out-of-process iframes, the script side (docs/design-oopif.md §6,
//! decision D-26).
//!
//! A cross-site `<iframe>` runs in another renderer process. Both sides
//! keep using the cross-origin `WindowProxy` machinery of [`crate::frames`]
//! (`frames.js` wrappers that expose only `postMessage`, `location`,
//! `frames`, `length`, `parent`, `top`, …); what changes is where the
//! window is:
//!
//! - **Embedder.** The frame keeps its [`WindowInfo`] (and the realm of its
//!   initial `about:blank`), flagged remote with its **window id**
//!   ([`WindowInfo::remote`]). Scripts that took the window before the
//!   swap keep a working object: `postMessage` on it is routed remotely.
//!   The renderer paints a placeholder for the frame and the browser puts
//!   the child process's picture there.
//! - **Child.** The renderer of the frame learns its [`FrameContext`]: the
//!   window id of its top-level window and of its parent and the tab's top
//!   window. Windows of other processes are *proxy tokens* (plain objects
//!   registered by id) handed to scripts through the same cross-origin
//!   wrapper; their `length`, `frames[i]`, `frames[name]`, `parent` and
//!   `top` come from the frame tree the browser replicates
//!   ([`ReplicatedFrame`]).
//!
//! Requests for the browser ([`OopifOut`]) queue here; the renderer takes
//! them after each task ([`take_out`]) and answers with [`deliver`],
//! [`remote_loaded`], [`remote_refused`] and [`navigate_local`].
//!
//! Window ids are unique in the browser: every renderer allocates them from
//! the range the browser gave it ([`enable`]); a frame's id is allocated by
//! its embedder, and the child's top-level window takes it over.

use std::cell::Cell;

use oxide_js::vm::{JsResult, ObjRef, Value, Vm};
use rustomium_dom::NodeId;

use crate::state::{Env, WindowInfo, env};

/// The element of an out-of-process frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FrameElement {
    /// An `<iframe>` or `<frame>`.
    #[default]
    Frame,
    /// An `<object>`: it has fallback content.
    Object,
    /// An `<embed>`.
    Embed,
}

/// Where this renderer's frame sits in the tab (sent by the browser to a
/// renderer that runs an out-of-process iframe, before its navigation).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameContext {
    /// The window id of this renderer's top-level window (the frame).
    pub window: u64,
    /// The window id of its parent (the iframe's document's window).
    pub parent: u64,
    /// The window id of the tab's top-level window.
    pub top: u64,
    /// The frame's name (the iframe's `name` attribute).
    pub name: String,
    /// The iframe's `sandbox` attribute, if any.
    pub sandbox: Option<String>,
    /// The iframe's `allow` attribute (permissions policy), if any.
    pub allow: Option<String>,
    /// The origin of the tab's top-level document.
    pub top_origin: String,
    /// The origins of the documents this frame is in, its parent's first
    /// (`null` if opaque).
    pub ancestors: Vec<String>,
}

/// Whether a cross-site frame may navigate the tab's top-level window
/// (decision D-26/Q4, Chrome's rules against frame busting): a sandboxed
/// frame only with `allow-top-navigation`, or with
/// `allow-top-navigation-by-user-activation` and transient activation; an
/// unsandboxed one only once the user has interacted with it (sticky
/// activation).
pub fn top_navigation_allowed(sandbox: Option<&str>, sticky: bool, transient: bool) -> bool {
    match sandbox {
        Some(s) => {
            let has = |t: &str| {
                s.split_ascii_whitespace()
                    .any(|x| x.eq_ignore_ascii_case(t))
            };
            has("allow-top-navigation")
                || (has("allow-top-navigation-by-user-activation") && transient)
        }
        None => sticky || transient,
    }
}

/// Chrome's console error for a blocked top navigation.
pub fn top_navigation_blocked_message(top_origin: &str, frame_url: &str) -> String {
    format!(
        "Unsafe attempt to initiate navigation for frame with origin '{top_origin}' from frame with URL '{frame_url}'. The frame attempting navigation of the top-level window is cross-origin or untrusted and the user has never interacted with the frame."
    )
}

/// One out-of-process frame of the tab, as every renderer of the tab knows
/// it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReplicatedFrame {
    /// The frame's window id.
    pub window: u64,
    /// Its parent's window id.
    pub parent: u64,
    /// Its name.
    pub name: String,
    /// Its document's origin (ASCII serialization, `null` for opaque).
    pub origin: String,
}

/// A window message crossing processes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CrossMessage {
    /// The target window id.
    pub target: u64,
    /// The sender's window id.
    pub source: u64,
    /// The sender's origin (`null` for opaque).
    pub source_origin: String,
    /// `*` or the origin the target must have.
    pub target_origin: String,
    /// The value ([`crate::workers::clone::encode`]).
    pub payload: Vec<u8>,
    /// One broker link per transferred `MessagePort`.
    pub links: Vec<u64>,
}

/// A request for the browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OopifOut {
    /// Start a process for the cross-site frame `frame` (a new window id)
    /// of window `parent` and navigate it to `url`.
    CreateFrame {
        /// The frame's window id.
        frame: u64,
        /// Its element, if that loads its own attributes.
        element: FrameElement,
        /// The window id of the iframe's document.
        parent: u64,
        /// The URL.
        url: String,
        /// What its request says, if it is not the frame's first or a plain
        /// one.
        submission: Option<Box<crate::submission::Submission>>,
        /// The iframe's `name`.
        name: String,
        /// The iframe's `sandbox` attribute.
        sandbox: Option<String>,
        /// The iframe's `allow` attribute.
        allow: Option<String>,
        /// See [`FrameContext::ancestors`].
        ancestors: Vec<String>,
        /// What the embedder's policies say about the URLs of the frame's
        /// navigations.
        csp: Option<Box<crate::csp::Guard>>,
    },
    /// Navigate the window `target` (in another process) to `url`.
    Navigate {
        /// The window id.
        target: u64,
        /// The absolute URL.
        url: String,
        /// Replace its current history entry.
        replace: bool,
        /// What its request says, if a form is submitted there.
        submission: Option<Box<crate::submission::Submission>>,
    },
    /// The remote frame `frame` is gone (removed, or loads in-process now).
    Detach {
        /// The frame's window id.
        frame: u64,
    },
    /// A window message for another process.
    Post(CrossMessage),
}

/// This renderer's out-of-process frame state (in the loop state, so the
/// proxy tokens are traced).
#[derive(Debug, Default)]
pub struct Oopif {
    /// The browser enabled out-of-process iframes for this renderer.
    enabled: bool,
    /// The renderer's site lock (`scheme://registrable-domain`).
    site: Option<String>,
    /// This renderer runs a frame of another process's document.
    pub(crate) context: Option<FrameContext>,
    /// The tab's out-of-process frames.
    tree: Vec<ReplicatedFrame>,
    /// Proxy tokens of windows in other processes, by id.
    pub(crate) proxies: Vec<(u64, ObjRef)>,
    /// Frames the browser would not start a process for: they load here.
    local_only: Vec<NodeId>,
    /// Requests for the browser.
    out: Vec<OopifOut>,
}

thread_local! {
    /// The first window id of this renderer's range (0: none yet). Per
    /// thread: renderers of `--single-process` share the process, and a
    /// renderer's pages all run on its thread.
    static ID_BASE: Cell<u64> = const { Cell::new(0) };
    /// The next id of the range.
    static NEXT_ID: Cell<u64> = const { Cell::new(1) };
}

/// A new window id of this renderer's range.
fn new_id() -> u64 {
    let n = NEXT_ID.get();
    NEXT_ID.set(n + 1);
    ID_BASE.get() + n
}

/// Enables out-of-process iframes for the page of `env`: window ids from
/// `id_base` up (the browser's range for this renderer), cross-site frames
/// are those of another site than `site` (the renderer's lock). Call for
/// every new page, before its scripts run.
pub fn enable(env: &Env, id_base: u64, site: Option<String>) {
    if ID_BASE.get() != id_base {
        ID_BASE.set(id_base);
        NEXT_ID.set(1);
    }
    let mut st = env.state.borrow_mut();
    st.oopif.enabled = true;
    st.oopif.site = site;
    drop(st);
    // (Messages for the top-level window name it, whoever embeds the frame.)
    if let Some(w) = env.windows.borrow().first() {
        id_of(env, w);
    }
}

/// Whether out-of-process iframes are on for this page.
pub fn enabled(env: &Env) -> bool {
    env.state.borrow().oopif.enabled
}

/// Makes the page of `vm` the frame described by `context`: its top-level
/// window takes the frame's window id and answers `parent`, `top` and
/// `name` from it. Call before the page's scripts run.
pub fn set_context(vm: &mut Vm, context: FrameContext) {
    let env = env(vm);
    if let Some(w) = env.windows.borrow().first() {
        w.id.set(context.window);
        let sandbox = crate::state::Sandbox::parse(context.sandbox.as_deref());
        if sandbox.active {
            w.sandbox.set(sandbox);
            if !sandbox.same_origin {
                *w.origin.borrow_mut() = crate::frames::opaque_origin();
            }
        }
    }
    env.state.borrow_mut().oopif.context = Some(context);
}

/// This renderer's frame context, if it runs an out-of-process iframe.
pub fn context(env: &Env) -> Option<FrameContext> {
    env.state.borrow().oopif.context.clone()
}

/// Replaces the replicated frame tree.
pub fn set_tree(env: &Env, tree: Vec<ReplicatedFrame>) {
    env.state.borrow_mut().oopif.tree = tree;
}

/// Takes the requests for the browser queued since the last call.
pub fn take_out(env: &Env) -> Vec<OopifOut> {
    std::mem::take(&mut env.state.borrow_mut().oopif.out)
}

fn push(env: &Env, out: OopifOut) {
    let mut st = env.state.borrow_mut();
    if st.oopif.out.len() >= 4096 {
        return;
    }
    // A frame of this page goes somewhere: the page waits for it.
    let goes = match &out {
        OopifOut::CreateFrame { frame, .. } => Some((*frame, true)),
        OopifOut::Navigate { target, .. } => Some((*target, false)),
        _ => None,
    };
    st.oopif.out.push(out);
    drop(st);
    if let Some((frame, new)) = goes {
        with_remote(env, frame, |w| {
            let asked = w.remote_load.get().asked + 1;
            w.remote_load.set(crate::state::RemoteLoad {
                busy: true,
                asked: if new { 0 } else { asked },
            });
        });
    }
}

/// Calls `f` with the window of the out-of-process frame `id`, if it is one
/// of this page.
fn with_remote(env: &Env, id: u64, f: impl FnOnce(&WindowInfo)) {
    let windows = env.windows.borrow();
    if let Some(w) = windows.iter().find(|w| id != 0 && w.remote.get() == id) {
        f(w);
    }
}

/// The browser says whether the remote frame `id` is on its way to a
/// document (`busy`), having heard of `asked` navigations from here: if
/// another one is on its way to the browser, the frame is not done.
pub fn remote_busy(vm: &mut Vm, id: u64, asked: u64, busy: bool) {
    with_remote(&env(vm), id, |w| {
        let load = w.remote_load.get();
        if busy || load.asked == asked {
            w.remote_load.set(crate::state::RemoteLoad { busy, ..load });
        }
    });
}

/// The window id of the local window `w` (allocated on first use; `w`
/// may be a copy of the entry in [`Env::windows`], which is updated).
fn id_of(env: &Env, w: &WindowInfo) -> u64 {
    let windows = env.windows.borrow();
    let Some((i, stored)) = windows
        .iter()
        .enumerate()
        .find(|(_, x)| x.global == w.global)
    else {
        return w.id.get();
    };
    if stored.id.get() == 0 {
        let id = if i == 0 {
            // The top-level window: the range's first id (the browser knows
            // the main renderer's top window by it).
            ID_BASE.get()
        } else {
            new_id()
        };
        stored.id.set(id);
    }
    w.id.set(stored.id.get());
    stored.id.get()
}

/// The window id of the window whose global object (or proxy token) is
/// `global`.
pub fn window_id(vm: &Vm, global: ObjRef) -> Option<u64> {
    let env = env(vm);
    if let Some(w) = crate::frames::window_for_global(&env, global) {
        return Some(id_of(&env, &w));
    }
    let st = env.state.borrow();
    st.oopif
        .proxies
        .iter()
        .find(|(_, g)| *g == global)
        .map(|(id, _)| *id)
}

/// The window id of `v` if it is a window in another process: a proxy
/// token, or an embedder's out-of-process frame.
pub fn remote_id(vm: &Vm, v: &Value) -> Option<u64> {
    let Value::Object(o) = v else {
        return None;
    };
    remote_object(&env(vm), *o)
}

/// See [`remote_id`].
pub(crate) fn remote_object(env: &Env, o: ObjRef) -> Option<u64> {
    if let Some(w) = crate::frames::window_for_global(env, o) {
        return (w.remote.get() != 0).then(|| w.remote.get());
    }
    let st = env.state.borrow();
    st.oopif
        .proxies
        .iter()
        .find(|(_, g)| *g == o)
        .map(|(id, _)| *id)
}

/// The local window with window id `id`.
fn local_window(env: &Env, id: u64) -> Option<WindowInfo> {
    if id == 0 {
        return None;
    }
    env.windows
        .borrow()
        .iter()
        .find(|w| w.id.get() == id || w.remote.get() == id)
        .cloned()
}

/// The object standing for window `id`: a local window's global (an
/// embedder's remote frame included), else a proxy token.
pub(crate) fn object_for(vm: &mut Vm, id: u64) -> ObjRef {
    let env = env(vm);
    if let Some(w) = local_window(&env, id) {
        return w.global;
    }
    if let Some((_, g)) = env
        .state
        .borrow()
        .oopif
        .proxies
        .iter()
        .find(|(i, _)| *i == id)
    {
        return *g;
    }
    let token = vm.new_object();
    let mut st = env.state.borrow_mut();
    if st.oopif.proxies.len() < 4096 {
        st.oopif.proxies.push((id, token));
    }
    token
}

/// The children (window id, name) of window `id` in the replicated tree.
pub(crate) fn tree_children(env: &Env, id: u64) -> Vec<(u64, String)> {
    env.state
        .borrow()
        .oopif
        .tree
        .iter()
        .filter(|f| f.parent == id)
        .map(|f| (f.window, f.name.clone()))
        .collect()
}

/// The window named `name` among those of other processes.
pub(crate) fn tree_named(env: &Env, name: &str) -> Option<u64> {
    let st = env.state.borrow();
    let mut tree = st.oopif.tree.iter();
    tree.find(|f| f.name == name).map(|f| f.window)
}

/// The id of the tab's top-level window.
pub(crate) fn top_id(env: &Env) -> Option<u64> {
    if let Some(c) = &env.state.borrow().oopif.context {
        return Some(c.top);
    }
    let first = env.windows.borrow().first().cloned()?;
    Some(id_of(env, &first))
}

/// The parent window id of the remote window `id` (from the tree; windows
/// the tree does not know, such as other processes' in-process frames,
/// report the top-level window).
pub(crate) fn tree_parent(env: &Env, id: u64) -> Option<u64> {
    if top_id(env) == Some(id) {
        return None;
    }
    let parent = env
        .state
        .borrow()
        .oopif
        .tree
        .iter()
        .find(|f| f.window == id)
        .map(|f| f.parent);
    parent.or_else(|| top_id(env))
}

/// The origin of the remote window `id` as the tree knows it.
pub(crate) fn tree_origin(env: &Env, id: u64) -> String {
    env.state
        .borrow()
        .oopif
        .tree
        .iter()
        .find(|f| f.window == id)
        .map_or_else(|| "null".to_owned(), |f| f.origin.clone())
}

/// Whether `w` is this renderer's top-level window in a frame process (its
/// parent and top are in other processes).
pub(crate) fn is_frame_root(env: &Env, w: &WindowInfo) -> bool {
    w.parent.is_none()
        && env.state.borrow().oopif.context.is_some()
        && env
            .windows
            .borrow()
            .first()
            .is_some_and(|f| f.global == w.global)
}

/// The frame context's parent id for the window `global`, if it is the
/// frame root of a frame process.
pub(crate) fn root_parent(env: &Env, global: ObjRef) -> Option<u64> {
    let w = crate::frames::window_for_global(env, global)?;
    is_frame_root(env, &w)
        .then(|| env.state.borrow().oopif.context.as_ref().map(|c| c.parent))
        .flatten()
}

/// Whether a frame navigating to `url` goes to another process: OOPIF is
/// on, the URL is HTTP(S) of another site than the renderer's, and the
/// browser did not refuse a process for this frame.
fn goes_remote(env: &Env, frame: NodeId, url: &str) -> bool {
    let st = env.state.borrow();
    if !st.oopif.enabled || st.oopif.local_only.contains(&frame) {
        return false;
    }
    let Ok(u) = rustomium_url::Url::parse(url) else {
        return false;
    };
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    let site = u.origin().site().map(|s| s.to_string());
    site.is_some() && site != st.oopif.site
}

/// Called before a frame of this page navigates to `url` (absolute): if
/// the document belongs in another process, asks the browser for it and
/// returns `true` (the caller loads nothing). A remote frame navigating
/// back to this renderer's site becomes local again (returns `false`).
pub(crate) fn navigate_frame(
    vm: &mut Vm,
    w: &WindowInfo,
    frame: NodeId,
    url: &str,
    form: Option<&crate::submission::Submission>,
) -> bool {
    let env = env(vm);
    let submission = form.map(crate::submission::Submission::exported);
    let remote = goes_remote(&env, frame, url);
    let current = w.remote.get();
    if !remote {
        if current != 0 {
            push(&env, OopifOut::Detach { frame: current });
            w.remote.set(0);
            if let Some(x) = env.windows.borrow().iter().find(|x| x.global == w.global) {
                x.remote.set(0);
            }
        }
        return false;
    }
    if let Some(x) = env.windows.borrow().iter().find(|x| x.global == w.global) {
        url.clone_into(&mut x.remote_url.borrow_mut());
    }
    if current != 0 {
        push(
            &env,
            OopifOut::Navigate {
                target: current,
                url: url.to_owned(),
                replace: false,
                submission,
            },
        );
        return true;
    }
    let parent_id = w
        .parent
        .and_then(|p| crate::frames::window_for_global(&env, p))
        .map_or(0, |p| id_of(&env, &p));
    let id = id_of(&env, w);
    if let Some(x) = env.windows.borrow().iter().find(|x| x.global == w.global) {
        x.remote.set(id);
    }
    let own = form.is_none();
    let (element, name, sandbox, allow) = {
        let dom = env.dom.borrow();
        (
            if own && dom.is_html_element(frame, "object") {
                FrameElement::Object
            } else if own && dom.is_html_element(frame, "embed") {
                FrameElement::Embed
            } else {
                FrameElement::Frame
            },
            dom.get_attribute(frame, "name").unwrap_or("").to_owned(),
            dom.get_attribute(frame, "sandbox").map(str::to_owned),
            dom.get_attribute(frame, "allow")
                .map(|a| a.chars().take(2048).collect()),
        )
    };
    let ancestors = crate::csp::ancestor_origins(&env, frame);
    // (Its reports would have to come back here: only the check crosses.)
    let csp = crate::csp::frame_guard(&env, frame).map(|mut g| {
        g.owner = Default::default();
        g
    });
    push(
        &env,
        OopifOut::CreateFrame {
            ancestors,
            csp,
            frame: id,
            element,
            parent: parent_id,
            url: url.to_owned(),
            submission,
            name,
            sandbox,
            allow,
        },
    );
    true
}

/// The window `w` (a frame) is discarded: a remote frame is detached.
pub(crate) fn discarded(env: &Env, w: &WindowInfo) {
    if w.remote.get() != 0 {
        push(
            env,
            OopifOut::Detach {
                frame: w.remote.get(),
            },
        );
    }
}

/// The embedder's out-of-process frames: (iframe element, window id).
pub fn remote_frames(env: &Env) -> Vec<(NodeId, u64)> {
    let dom = env.dom.borrow();
    env.windows
        .borrow()
        .iter()
        .filter(|w| w.remote.get() != 0)
        .filter_map(|w| {
            let f = w.frame?;
            (dom.contains(f) && dom.is_connected(f)).then_some((f, w.remote.get()))
        })
        .collect()
}

/// The frame element of the remote frame `id`.
fn frame_element(env: &Env, id: u64) -> Option<NodeId> {
    env.windows
        .borrow()
        .iter()
        .find(|w| w.remote.get() == id)
        .and_then(|w| w.frame)
}

/// The remote frame `id` fired `load`: so does its `<iframe>`.
pub fn remote_loaded(vm: &mut Vm, id: u64) {
    let env = env(vm);
    if let (Some(f), Some(h)) = (frame_element(&env, id), env.hooks()) {
        h.frame_loaded(vm, f);
    }
}

/// The remote frame `id` got no document, and never had one there: the one
/// it showed here before stays, and an `<object>` shows its fallback
/// content.
pub fn remote_empty(vm: &mut Vm, id: u64) {
    let env = env(vm);
    let Some(f) = frame_element(&env, id) else {
        return;
    };
    for w in env.windows.borrow().iter() {
        if w.remote.get() == id {
            w.remote.set(0);
        }
    }
    crate::frames::object_load_failed(vm, f);
}

/// The browser started no process for the remote frame `id` (limits): it
/// loads in this renderer after all, with the request it was asked for.
pub fn remote_refused(
    vm: &mut Vm,
    id: u64,
    submission: Option<Box<crate::submission::Submission>>,
) {
    let env = env(vm);
    let Some(f) = frame_element(&env, id) else {
        return;
    };
    for w in env.windows.borrow().iter() {
        if w.remote.get() == id {
            w.remote.set(0);
        }
    }
    {
        let mut st = env.state.borrow_mut();
        if !st.oopif.local_only.contains(&f) && st.oopif.local_only.len() < 4096 {
            st.oopif.local_only.push(f);
        }
    }
    let Some(submission) = submission else {
        crate::frames::process_frame_attributes(vm, f, false);
        return;
    };
    let url = crate::frames::window_for_frame(&env, f).map(|w| w.remote_url.borrow().clone());
    if let Some(url) = url {
        continue_here(vm, f, &url, *submission);
    }
}

/// Another process hands a navigation of the frame `f` over to this one.
fn continue_here(vm: &mut Vm, f: NodeId, url: &str, submission: crate::submission::Submission) {
    let params = crate::navigation::NavParams {
        source: "form",
        continued: true,
        form: Some(std::rc::Rc::new(submission)),
        ..Default::default()
    };
    crate::frames::navigate_frame_with(vm, f, url, &params);
}

/// The remote frame `id` navigated itself to `url`, of this renderer's
/// site: it loads here now. `submission`: what its request says.
pub fn navigate_local(
    vm: &mut Vm,
    id: u64,
    url: &str,
    submission: Option<Box<crate::submission::Submission>>,
) {
    let env = env(vm);
    let Some(f) = frame_element(&env, id) else {
        return;
    };
    for w in env.windows.borrow().iter() {
        if w.remote.get() == id {
            w.remote.set(0);
        }
    }
    match submission {
        Some(s) => continue_here(vm, f, url, *s),
        None => crate::frames::navigate_frame_to(vm, f, url),
    }
}

/// Normalizes a `postMessage` target origin: `*`, or the ASCII
/// serialization of a URL's origin (`/` is the sender's own origin).
pub(crate) fn check_target_origin(vm: &mut Vm, target: &str) -> JsResult<String> {
    match target {
        "*" => Ok("*".into()),
        "/" => Ok(crate::frames::incumbent(vm).map_or_else(
            || "null".to_owned(),
            |w| crate::frames::display_origin(&w.origin.borrow()).to_owned(),
        )),
        o => match rustomium_url::Url::parse(o) {
            Ok(u) => Ok(u.origin().ascii_serialization()),
            Err(_) => Err(crate::rt::dom_exception(
                vm,
                "SyntaxError",
                &format!("Invalid target origin '{o}' in a call to 'postMessage'."),
            )),
        },
    }
}

/// Queues a window message for the window `target` in another process,
/// from the incumbent window.
pub(crate) fn post(
    vm: &mut Vm,
    target: u64,
    payload: Vec<u8>,
    links: Vec<u64>,
    target_origin: String,
) {
    let env = env(vm);
    let Some(source) = crate::frames::incumbent(vm) else {
        return;
    };
    let source_id = id_of(&env, &source);
    let source_origin = crate::frames::display_origin(&source.origin.borrow()).to_owned();
    push(
        &env,
        OopifOut::Post(CrossMessage {
            target,
            source: source_id,
            source_origin,
            target_origin,
            payload,
            links,
        }),
    );
}

/// Queues a navigation of the remote window `target` to `url` (relative to
/// the incumbent document).
pub(crate) fn navigate_remote(
    vm: &mut Vm,
    target: u64,
    url: &str,
    replace: bool,
    submission: Option<Box<crate::submission::Submission>>,
) {
    let base = crate::view::document_base(vm);
    let Some(abs) = rustomium_url::Url::parse(&base)
        .ok()
        .and_then(|b| b.join(url.trim()).ok())
    else {
        return;
    };
    if !matches!(abs.scheme(), "http" | "https" | "about" | "data") {
        return;
    }
    let env = env(vm);
    // A frame navigating the tab's top window needs user activation.
    if let Some(c) = context(&env)
        && target == c.top
    {
        let host = crate::view::host_of(vm);
        let sticky = host.as_ref().is_some_and(|h| h.has_sticky_activation());
        let transient = host.as_ref().is_some_and(|h| h.has_user_activation());
        if !top_navigation_allowed(c.sandbox.as_deref(), sticky, transient) {
            let url = env.url.borrow().clone();
            crate::dom::window::console_message(
                vm,
                "error",
                &top_navigation_blocked_message(&c.top_origin, &url),
            );
            return;
        }
    }
    push(
        &env,
        OopifOut::Navigate {
            target,
            url: abs.href(),
            replace,
            submission,
        },
    );
}

/// Delivers a window message from another process (see
/// [`CrossMessage`]): checks the target origin against the target
/// window's current origin, rebuilds the value in its realm, adopts the
/// transferred ports and queues the `message` event, whose `source` is the
/// sender's WindowProxy. Undeliverable messages are dropped and their
/// ports closed.
pub fn deliver(vm: &mut Vm, message: CrossMessage) {
    let env = env(vm);
    let Some(agent) = crate::workers::agent(vm) else {
        return;
    };
    let cluster = agent.cluster();
    let ports = cluster.import_links(&message.links);
    let target = local_window(&env, message.target).filter(|w| w.remote.get() == 0);
    let value = crate::workers::clone::decode(&message.payload);
    let (Some(w), Some(value)) = (target, value) else {
        cluster.close_imported(&ports);
        return;
    };
    let origin = crate::frames::display_origin(&w.origin.borrow()).to_owned();
    if message.target_origin != "*" && message.target_origin != origin {
        cluster.close_imported(&ports);
        return;
    }
    let source = object_for(vm, message.source);
    let saved = vm.realm;
    vm.realm = w.realm;
    let source = Value::Object(crate::frames::window_value(vm, source));
    vm.realm = saved;
    crate::workers::deliver_remote_message(
        vm,
        w.realm,
        value,
        ports,
        &message.source_origin,
        source,
    );
}

#[cfg(test)]
mod tests {
    use super::top_navigation_allowed as allowed;

    /// Chrome's rules for a cross-site frame navigating the top window.
    #[test]
    fn top_navigation_needs_activation_or_the_sandbox_flag() {
        // Unsandboxed: once the user interacted with the frame.
        assert!(!allowed(None, false, false));
        assert!(allowed(None, true, false));
        assert!(allowed(None, false, true));
        // Sandboxed without the flags: never.
        assert!(!allowed(Some("allow-scripts"), true, true));
        // allow-top-navigation: always; by-user-activation: transient only.
        assert!(allowed(
            Some("allow-scripts allow-top-navigation"),
            false,
            false
        ));
        let by_activation = Some("allow-scripts ALLOW-TOP-NAVIGATION-BY-USER-ACTIVATION");
        assert!(!allowed(by_activation, true, false));
        assert!(allowed(by_activation, false, true));
        assert!(
            super::top_navigation_blocked_message("https://a.test", "https://b.test/f")
                .contains("the user has never interacted with the frame")
        );
    }
}
