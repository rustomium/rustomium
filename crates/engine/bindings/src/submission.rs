//! Where form submissions go: which window, with what request, and when
//! (the end of the form submission algorithm, HTML §4.10.21.3).
//!
//! A submission is a navigation like any other, except for what its request
//! says: a body, the form's origin and URL, and the form's `form-action`
//! policy, which holds for the redirects too. All that is a [`Submission`],
//! and it goes with the navigation wherever that is carried out: to a frame
//! of this page, to one in another process, to the tab or to a new one.

use std::rc::Rc;

use oxide_js::vm::{CallCtx, JsResult, Value, Vm};
use rustomium_dom::NodeId;
use rustomium_forms::submit;
use serde::{Deserialize, Serialize};

use crate::navigation::NavParams;
use crate::state::{Env, Sandbox, WindowInfo, env};

/// Most redirects to other sites that a submission follows.
pub const MAX_HOPS: u8 = 20;

/// Largest body of a submission (all of it is in memory, in one message).
pub const MAX_POST_BODY: usize = 32 * 1024 * 1024;

/// The body of a `POST` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostBody {
    /// The bytes.
    pub body: Vec<u8>,
    /// The `Content-Type`.
    pub content_type: String,
}

/// What the request of a navigation says besides its URL.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submission {
    /// A `POST` with this body (`None`: a `GET`).
    pub post: Option<PostBody>,
    /// The origin of the document that navigates (ASCII serialization,
    /// `null` if opaque).
    pub origin: String,
    /// The URL of that document, if it may be the `Referer`.
    pub referrer: Option<String>,
    /// Nobody is to learn who that is (`rel=noreferrer`).
    pub nameless: bool,
    /// The user had a part in it.
    pub user: bool,
    /// How many redirects to other sites led here.
    pub hops: u8,
    /// What the redirects are checked against (`form-action`).
    pub guard: Option<Box<crate::csp::Guard>>,
}

impl Submission {
    /// The rest of it after a redirect to another site; the body only comes
    /// along with a 307 or 308. `None`: there were too many.
    pub fn redirected(&self, keeps_body: bool) -> Option<Submission> {
        let mut out = Submission {
            post: self.post.as_ref().filter(|_| keeps_body).cloned(),
            ..self.clone()
        };
        out.hops += 1;
        (out.hops <= MAX_HOPS).then_some(out)
    }

    /// The same without what only this process can use (the reports about
    /// violations have nowhere to go from another).
    pub(crate) fn exported(&self) -> Box<Submission> {
        let mut out = self.clone();
        if let Some(g) = &mut out.guard {
            g.owner = Default::default();
        }
        Box::new(out)
    }
}

/// The window a navigation is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Target {
    /// The frame of this element.
    Frame(NodeId),
    /// The page's own window.
    Top,
    /// The window with this id, in another process.
    Remote(u64),
    /// A new window.
    New,
}

/// A submission whose task did not run yet ("planned navigation").
#[derive(Debug, Clone)]
pub struct Planned {
    id: u64,
    form: NodeId,
    source: NodeId,
    target: Target,
    url: String,
    /// Replaces the current history entry.
    replace: bool,
    submission: Rc<Submission>,
}

/// The rules for choosing a navigable, for the name `target` in the document
/// of `element`; `None`: the document is in no window.
///
/// <https://html.spec.whatwg.org/multipage/document-sequences.html#the-rules-for-choosing-a-navigable>
pub(crate) fn choose(vm: &Vm, element: NodeId, target: &str) -> Option<Target> {
    let env = env(vm);
    let document = env.dom.borrow().node_document(element);
    let w = crate::frames::window_for_document(&env, document)?;
    let shown = |w: &WindowInfo| w.frame.map_or(Target::Top, Target::Frame);
    let name = target.trim();
    Some(match name.to_ascii_lowercase().as_str() {
        "_blank" => Target::New,
        "" | "_self" => shown(&w),
        "_parent" => match w.parent {
            Some(p) => shown(&crate::frames::window_for_global(&env, p)?),
            None => match crate::oopif::context(&env) {
                Some(c) => Target::Remote(c.parent),
                None => Target::Top,
            },
        },
        "_top" => match crate::oopif::context(&env) {
            Some(c) => Target::Remote(c.top),
            None => Target::Top,
        },
        _ => {
            let top = env.windows.borrow().first()?.global;
            if let Some(f) = crate::frames::find_named_frame(&env, top, name) {
                Target::Frame(f)
            } else if crate::frames::top_name(&env).as_deref() == Some(name)
                || crate::oopif::context(&env).is_some_and(|c| c.name == name)
            {
                Target::Top
            } else {
                match crate::oopif::tree_named(&env, name) {
                    Some(id) => Target::Remote(id),
                    None => Target::New,
                }
            }
        }
    })
}

/// The frame that `target` names in the document of `element`, if it is one
/// of this page.
pub(crate) fn target_frame(vm: &Vm, element: NodeId, target: &str) -> Option<NodeId> {
    match choose(vm, element, target)? {
        Target::Frame(f) => Some(f),
        _ => None,
    }
}

/// The sandbox flags `w` is under: its own and those of the windows it is
/// in.
fn sandbox_of(env: &Env, w: &WindowInfo) -> Sandbox {
    let mut out = w.sandbox.get();
    let mut parent = w.parent;
    while let Some(p) = parent.and_then(|p| crate::frames::window_for_global(env, p)) {
        out = out.and(p.sandbox.get());
        parent = p.parent;
    }
    out
}

/// Whether the sandbox around what `window` shows lets it start a download.
pub(crate) fn downloads_allowed(vm: &mut Vm, window: &WindowInfo) -> bool {
    let env = env(vm);
    let allowed = sandbox_of(&env, window).allows_downloads();
    if !allowed {
        let message = "Download is disallowed. The frame initiating or instantiating the download is sandboxed, but the flag 'allow-downloads' is not set.";
        crate::dom::window::console_message(vm, "error", message);
    }
    allowed
}

/// Whether the sandbox of the document of `form` lets it submit.
pub(crate) fn forms_allowed(vm: &mut Vm, form: NodeId) -> bool {
    let env = env(vm);
    let document = env.dom.borrow().node_document(form);
    let allowed = crate::frames::window_for_document(&env, document)
        .is_none_or(|w| sandbox_of(&env, &w).allows_forms());
    if !allowed {
        let message = "Blocked form submission because the form's frame is sandboxed and the 'allow-forms' permission is not set.";
        crate::dom::window::console_message(vm, "error", message);
    }
    allowed
}

/// Whether the sandbox of `source` lets it navigate `target`.
///
/// <https://html.spec.whatwg.org/multipage/browsing-the-web.html#allowed-to-navigate>
fn may_navigate(vm: &Vm, source: &WindowInfo, target: Target) -> bool {
    let env = env(vm);
    let sandbox = sandbox_of(&env, source);
    if !sandbox.active {
        return true;
    }
    let to_top = || {
        sandbox.top_navigation
            || (sandbox.top_navigation_by_user
                && crate::view::host_of(vm).is_some_and(|h| h.has_user_activation()))
    };
    match target {
        Target::New => sandbox.popups,
        Target::Top => source.parent.is_none() || to_top(),
        Target::Remote(id) => crate::oopif::context(&env).is_some_and(|c| c.top == id) && to_top(),
        // Itself and what is in it.
        Target::Frame(f) => {
            let mut w = crate::frames::window_for_frame(&env, f);
            while let Some(x) = w {
                if x.global == source.global {
                    return true;
                }
                w = x
                    .parent
                    .and_then(|p| crate::frames::window_for_global(&env, p));
            }
            false
        }
    }
}

/// The request of the submission `plan` of `form`.
fn request_of(vm: &Vm, form: NodeId, w: &WindowInfo, plan: &mut submit::Submission) -> Submission {
    let env = env(vm);
    let origin = crate::frames::display_origin(&w.origin.borrow()).to_owned();
    // (The URL of an `about:` document is that of the one it is in.)
    let referrer = (origin != "null")
        .then(|| {
            let mut at = Some(w.clone());
            while let Some(x) = at {
                let url = match x.parent {
                    None => Some(env.url.borrow().clone()),
                    Some(_) => crate::frames::document_url(&env, &x),
                };
                if let Some(u) = url.filter(|u| u.starts_with("http")) {
                    return Some(u);
                }
                at = x
                    .parent
                    .and_then(|p| crate::frames::window_for_global(&env, p));
            }
            None
        })
        .flatten();
    let nameless = env
        .dom
        .borrow()
        .get_attribute(form, "rel")
        .is_some_and(|r| {
            r.split_ascii_whitespace()
                .any(|t| t.eq_ignore_ascii_case("noreferrer"))
        });
    Submission {
        post: plan.body.take().map(|body| PostBody {
            body,
            content_type: plan.content_type.take().unwrap_or_default(),
        }),
        origin,
        referrer: referrer.filter(|_| !nameless),
        nameless,
        user: crate::view::host_of(vm).is_some_and(|h| h.has_user_activation()),
        hops: 0,
        guard: crate::csp::form_guard(vm, form),
    }
}

/// Plans the navigation of a submission of `form`: a task carries it out,
/// unless a form is submitted to the same window before that, or something
/// else gives it another document. `source`: the submitter, or the form (the
/// `navigate` event's `sourceElement`). `default`: not by `form.submit()`,
/// which a handler calls before a button does the same: only that counts.
pub(crate) fn plan(
    vm: &mut Vm,
    form: NodeId,
    source: NodeId,
    mut plan: submit::Submission,
    default: bool,
) {
    let env = env(vm);
    let document = env.dom.borrow().node_document(form);
    let Some(w) = crate::frames::window_for_document(&env, document) else {
        return;
    };
    let Some(target) = choose(vm, form, &plan.target) else {
        return;
    };
    if !may_navigate(vm, &w, target) {
        let message = format!(
            "Unsafe attempt to initiate navigation to '{}': the frame that attempts it is sandboxed.",
            plan.url
        );
        crate::dom::window::console_message(vm, "error", &message);
        return;
    }
    if crate::csp::form(vm, form, &mut plan.url) {
        return;
    }
    if plan.body.as_ref().is_some_and(|b| b.len() > MAX_POST_BODY) {
        let message = "The form was not submitted: its data is too large.";
        crate::dom::window::console_message(vm, "error", message);
        return;
    }
    if target == Target::New && !crate::view::may_open(vm, &plan.url) {
        return;
    }
    // A document that leaves before it was loaded leaves no entry behind.
    let own = w.frame.map_or(Target::Top, Target::Frame);
    let state = env.hooks().map_or("complete", |h| h.ready_state(document));
    let replace = target == own && state != "complete";
    let submission = Rc::new(request_of(vm, form, &w, &mut plan));
    let id = {
        let mut st = env.state.borrow_mut();
        st.planned.retain(|p| {
            let elsewhere = p.target != target || (target == Target::New && p.form != form);
            elsewhere && !(default && p.form == form)
        });
        st.next_planned += 1;
        let id = st.next_planned;
        st.planned.push(Planned {
            id,
            form,
            source,
            target,
            url: plan.url,
            replace,
            submission,
        });
        id
    };
    let run = vm.new_native_with_slots(
        "form submission",
        0,
        run,
        false,
        vec![Value::Number(id as f64)],
    );
    let saved = std::mem::replace(&mut vm.realm, w.realm);
    crate::workers::queue_task(vm, Value::Object(run), Vec::new());
    vm.realm = saved;
}

/// Something else gives `target` another document: submissions planned for
/// it are off. (Not so with a fragment or a script: links to `#` and
/// `javascript:` often have a handler that submits a form.)
pub(crate) fn superseded(env: &Env, target: Target) {
    let mut st = env.state.borrow_mut();
    if !st.planned.is_empty() {
        st.planned.retain(|p| p.target != target);
    }
}

/// Whether a form is about to give the window of `frame` (`None`: the
/// page's) another document.
pub(crate) fn is_planned(env: &Env, frame: Option<NodeId>) -> bool {
    let target = frame.map_or(Target::Top, Target::Frame);
    let st = env.state.borrow();
    st.planned
        .iter()
        .any(|p| p.target == target && !crate::javascript_url::is_one(&p.url))
}

/// The task of [`plan`].
fn run(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = match vm.native_slots(c.callee).first() {
        Some(Value::Number(n)) => *n as u64,
        _ => return Ok(Value::Undefined),
    };
    let planned = {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        let i = st.planned.iter().position(|p| p.id == id);
        i.map(|i| st.planned.remove(i))
    };
    let Some(p) = planned else {
        return Ok(Value::Undefined);
    };
    let params = NavParams {
        handling: if p.replace { "replace" } else { "auto" },
        source: "form",
        source_element: Some(p.source),
        form: Some(p.submission.clone()),
        ..NavParams::default()
    };
    match p.target {
        Target::Frame(frame) => {
            crate::frames::navigate_frame_with(vm, frame, &p.url, &params);
        }
        Target::Top => crate::view::navigate_with(vm, &p.url, &params),
        Target::Remote(id) => {
            crate::oopif::navigate_remote(vm, id, &p.url, false, Some(p.submission.exported()));
        }
        Target::New => {
            if let Some(h) = crate::view::host_of(vm) {
                h.navigate(crate::view::NavigationRequest::Open {
                    url: p.url,
                    submission: Some(p.submission.exported()),
                });
            }
        }
    }
    Ok(Value::Undefined)
}
