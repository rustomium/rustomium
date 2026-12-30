//! Content Security Policies: which documents and workers have which, and
//! the checks everything else asks for. What the policies mean is in
//! [`rustomium_csp`]; `docs/design-csp.md` lists who calls what.
//!
//! - **Policies.** Each document, and the scope of a worker (an [`Owner`]),
//!   has a [`PolicyList`]: from the headers of its response
//!   ([`set_policies`]), copied from the document that created it
//!   ([`inherit`]), and from `<meta>` elements ([`settle`]).
//! - **Elements.** The DOM logs the elements a policy decides about when
//!   they are created. [`settle`] goes through that log before anything
//!   that depends on a policy: it reads the policies of `<meta>` elements,
//!   refuses inline styles and event handlers, and hides nonces.
//! - **Checks.** [`request`], [`inline_script`], [`code_generation`] and so
//!   on say whether something is blocked, and queue the violations for
//!   [`crate::reporting`].
//!
//! Without a policy, a check is a look at two empty vectors.
//!
//! <https://w3c.github.io/webappsec-csp/>

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use oxide_js::vm::{CallCtx, CodeGeneration, ErrorType, JsResult, RealmId, Value, Vm};
use rustomium_csp::{Disposition, Verdict};
pub use rustomium_csp::{Effective, Guard, Inline, PolicyList, Request, pending};
use rustomium_dom::{Dom, DomChange, Namespace, NodeData, NodeId};
use rustomium_url::Url;

use crate::dom::events::handler_attribute;
use crate::integrity::{Owner, console_error, owner_of_realm, url_of};
use crate::reporting::{self, Queued, Report, Violation};
use crate::state::{Env, LoopState, env};

/// The policies of a document or worker.
#[derive(Debug, Clone)]
struct Entry {
    owner: Owner,
    list: Rc<PolicyList>,
    /// Whether one came with a response (its elements' nonces are hidden
    /// then).
    from_header: bool,
}

/// A `<style>` element of a document with a policy.
#[derive(Debug)]
struct StyleElement {
    node: NodeId,
    /// The hash of the text that was checked last.
    checked: Option<u64>,
    /// Whether a script inserted it, so no parser is still reading it.
    complete: bool,
}

/// The Content Security Policies of a runtime and what they decided.
#[derive(Debug, Default)]
pub(crate) struct CspState {
    /// Only owners with a policy.
    entries: Vec<Entry>,
    /// The reporting endpoints of the owners without a policy: a `<meta>`
    /// may add one.
    endpoints: Vec<(Owner, Vec<(String, String)>)>,
    /// The `<meta>` elements that may still declare a policy.
    metas: Vec<NodeId>,
    /// Elements that were there before a `<meta>` policy: only the first so
    /// many policies of their document apply to them.
    exempt: HashMap<NodeId, u32>,
    /// The script of a frame's document that runs while its parser would
    /// not have read further: what follows it is not there yet.
    parsing: Option<NodeId>,
    /// The inline script the parser read last, and the line and column at
    /// which its text starts.
    script_start: Option<(NodeId, (u32, u32))>,
    /// The scripts that last said what an element loads: the source of the
    /// violations of what it loads later.
    sources: HashMap<NodeId, Location>,
    /// Elements whose inline style and handlers were checked.
    checked: HashSet<NodeId>,
    styles: Vec<StyleElement>,
    /// `<style>` elements that were refused and hear about it in a task.
    refused_styles: Vec<NodeId>,
    /// The DOM version `styles` was looked at.
    styles_version: u64,
    /// The `[[CryptographicNonce]]` of elements, where it is not the value
    /// of the attribute.
    nonces: HashMap<NodeId, String>,
    /// Event handler content attributes that were refused.
    handlers: HashSet<(NodeId, String)>,
    /// The `base` elements, with the URL each asked for, whose violations
    /// were reported.
    bases: HashSet<(NodeId, String)>,
    /// URLs about to be fetched as fonts or text tracks (see
    /// [`n_allowed`]).
    granted: Vec<(String, Effective)>,
    /// The number of this environment in [`rustomium_csp::GuardOwner`] (0:
    /// not needed so far).
    environment: Cell<u64>,
}

impl CspState {
    /// Whether nothing here has a policy.
    fn is_idle(&self) -> bool {
        self.entries.is_empty() && self.metas.is_empty()
    }

    /// Whether elements wait for an `error` event ([`fire_refused`]).
    pub(crate) fn has_refused(&self) -> bool {
        !self.refused_styles.is_empty()
    }

    /// Whether the network found violations of ours in redirects.
    pub(crate) fn has_redirected(&self) -> bool {
        self.environment.get() != 0 && rustomium_csp::pending::any(self.environment.get())
    }
}

// ---------------------------------------------------------------- policies

/// Sets the policies of `owner`, which its response came with.
pub fn set_policies(env: &Env, owner: Owner, list: PolicyList) {
    if list.is_empty() {
        if !list.endpoints.is_empty() {
            let csp = &mut env.state.borrow_mut().csp;
            csp.endpoints.push((owner, list.endpoints));
        }
        return;
    }
    for p in &list.policies {
        for warning in p.warnings() {
            console_error(env, warning);
        }
    }
    set_entry(env, owner, Rc::new(list), true);
    if let Some(document) = owner {
        check_document(env, document);
    }
}

/// Nothing that is in `document` now is under the policies it gets next:
/// the browser wrote it, not the server. (`sandbox` holds all the same.)
pub fn exempt_content(env: &Env, document: NodeId) {
    let dom = env.dom.borrow();
    let exempt = &mut env.state.borrow_mut().csp.exempt;
    exempt.extend(dom.descendants(document).map(|n| (n, 0)));
}

fn set_entry(env: &Env, owner: Owner, list: Rc<PolicyList>, from_header: bool) {
    env.dom.borrow_mut().watch_for_policies();
    let dom = env.dom.borrow();
    let entries = &mut env.state.borrow_mut().csp.entries;
    // (The documents that are gone go with the next one.)
    entries.retain(|e| e.owner != owner && e.owner.is_none_or(|d| dom.contains(d)));
    entries.push(Entry {
        owner,
        list,
        from_header,
    });
}

/// Gives the document `to`, which has no response of its own
/// (`about:blank`, `about:srcdoc`, `blob:`, `data:`), the policies the
/// document `from` has now.
pub fn inherit(env: &Env, from: Owner, to: Owner) {
    if from == to {
        return;
    }
    settle(env);
    let entry = env
        .state
        .borrow()
        .csp
        .entries
        .iter()
        .find(|e| e.owner == from)
        .cloned();
    if let Some(e) = entry {
        set_entry(env, to, e.list, e.from_header);
        if let Some(document) = to {
            check_document(env, document);
        }
    }
}

/// The policies of `owner`, if it has any.
pub fn policies_of(env: &Env, owner: Owner) -> Option<Rc<PolicyList>> {
    if !settle(env) {
        return None;
    }
    let st = env.state.borrow();
    let entry = st.csp.entries.iter().find(|e| e.owner == owner)?;
    Some(entry.list.clone())
}

/// The policies that apply to `element` of `owner`.
fn policies_for(env: &Env, owner: Owner, element: Option<NodeId>) -> Option<Rc<PolicyList>> {
    if settle(env) {
        settled_policies(env, owner, element)
    } else {
        None
    }
}

/// [`policies_for`] for [`settle`] itself.
fn settled_policies(env: &Env, owner: Owner, element: Option<NodeId>) -> Option<Rc<PolicyList>> {
    let st = env.state.borrow();
    let list = &st.csp.entries.iter().find(|e| e.owner == owner)?.list;
    match element.and_then(|e| st.csp.exempt.get(&e)) {
        Some(0) => None,
        Some(&n) if (n as usize) < list.policies.len() => {
            let mut list = (**list).clone();
            list.policies.truncate(n as usize);
            Some(Rc::new(list))
        }
        _ => Some(list.clone()),
    }
}

/// Says that `script` runs as a script its parser inserted in a document
/// that was parsed whole (`None`: no longer): what was said before.
pub fn set_parsing(env: &Env, script: Option<NodeId>) -> Option<NodeId> {
    std::mem::replace(&mut env.state.borrow_mut().csp.parsing, script)
}

/// Notes at which line and column of its document the text of the inline
/// script `script` starts.
pub fn set_script_start(env: &Env, script: NodeId, start: (u32, u32)) {
    env.state.borrow_mut().csp.script_start = Some((script, start));
}

/// What [`set_script_start`] was told about `script`.
pub fn script_start(env: &Env, script: NodeId) -> Option<(u32, u32)> {
    let start = env.state.borrow().csp.script_start;
    start.filter(|s| s.0 == script).map(|s| s.1)
}

/// The document whose policies apply to `element`.
fn owner_of_element(env: &Env, element: NodeId) -> Owner {
    Some(env.dom.borrow().node_document(element))
}

/// Whether `document` is shown in a window (only then a `<meta>` counts).
fn is_active(env: &Env, document: NodeId) -> bool {
    env.document.get() == Some(document)
        || crate::frames::window_ids_for_document(env, document).is_some()
}

// ---------------------------------------------------------------- elements

/// Whether element `n` is a `meta` that declares a policy: its content.
fn declared(dom: &Dom, n: NodeId) -> Option<String> {
    let e = dom.element(n)?;
    if !e
        .attribute("http-equiv")?
        .eq_ignore_ascii_case("content-security-policy")
    {
        return None;
    }
    e.attribute("content")
        .filter(|c| !c.trim().is_empty())
        .map(str::to_owned)
}

/// Reads what the DOM logged since the last time: policies of `<meta>`
/// elements, and the inline styles, handlers and nonces the policies decide
/// about. Returns whether there is any policy.
pub fn settle(env: &Env) -> bool {
    settle_with(env, false)
}

/// `script`: a script inserted nodes, so everything else was there before.
fn settle_with(env: &Env, script: bool) -> bool {
    // (A layout asks while the document is in use: later then.)
    let fresh = env.dom.borrow().has_policy_candidates() && env.dom.try_borrow_mut().is_ok();
    if !fresh && env.state.borrow().csp.is_idle() {
        return false;
    }
    let mut candidates = env.state.borrow().csp.metas.clone();
    if fresh {
        candidates.extend(env.dom.borrow_mut().take_policy_candidates());
    }
    for n in candidates {
        if !env.dom.borrow().contains(n) {
            env.state.borrow_mut().csp.metas.retain(|&m| m != n);
        } else if env.dom.borrow().is_html_element(n, "meta") {
            settle_meta(env, n, script);
        } else {
            check_element(env, n);
        }
    }
    check_styles(env);
    !env.state.borrow().csp.entries.is_empty()
}

/// The URL whose origin is `'self'` in a policy `document` declares: its
/// own, or that of the document it is from if it has none of its own.
fn origin_url(env: &Env, document: NodeId) -> String {
    let mut document = document;
    loop {
        let url = url_of(env, Some(document));
        if !url.starts_with("about:") && !url.starts_with("blob:") {
            return url;
        }
        let origin = crate::frames::document_origin(env, document);
        if origin.contains("://") {
            return origin;
        }
        // (Sandboxed: as for the policy of a response.)
        let container = crate::frames::window_for_document(env, document).and_then(|w| w.frame);
        let Some(container) = container else {
            return url;
        };
        document = env.dom.borrow().node_document(container);
    }
}

/// Adds the policy of the `meta` element `n` to its document, if it is time.
fn settle_meta(env: &Env, n: NodeId, script: bool) {
    enum Now {
        Never,
        Later,
        Add(NodeId, String),
    }
    let now = {
        let dom = env.dom.borrow();
        let root = dom.shadow_including_root(n);
        if !matches!(dom.data(root), NodeData::Document(_)) {
            Now::Later
        } else {
            match declared(&dom, n) {
                // (A script that makes it one later is noticed then.)
                None => Now::Never,
                Some(_)
                    if !dom
                        .parent(n)
                        .is_some_and(|p| dom.is_html_element(p, "head")) =>
                {
                    Now::Later
                }
                Some(content) => Now::Add(root, content),
            }
        }
    };
    let metas = |keep: bool| {
        let metas = &mut env.state.borrow_mut().csp.metas;
        metas.retain(|&m| m != n);
        if keep {
            metas.push(n);
        }
    };
    let (document, content) = match now {
        Now::Never => return metas(false),
        Now::Later => return metas(true),
        // (A frame's document is parsed before it is shown.)
        Now::Add(d, _) if !is_active(env, d) => return metas(true),
        Now::Add(d, c) => (d, c),
    };
    metas(false);
    let (old, from_header) = {
        let st = env.state.borrow();
        st.csp
            .entries
            .iter()
            .find(|e| e.owner == Some(document))
            .map_or((None, false), |e| (Some(e.list.clone()), e.from_header))
    };
    let before = old.as_ref().map_or(0, |l| l.policies.len());
    let mut list = old.map_or_else(
        || {
            let csp = &env.state.borrow().csp;
            let own = csp.endpoints.iter().rfind(|e| e.0 == Some(document));
            PolicyList {
                endpoints: own.map(|e| e.1.clone()).unwrap_or_default(),
                ..PolicyList::default()
            }
        },
        |l| (*l).clone(),
    );
    list.add_meta(&content, &origin_url(env, document));
    if list.policies.len() == before {
        return;
    }
    for p in &list.policies[before..] {
        for warning in p.warnings() {
            console_error(env, warning);
        }
    }
    // The policy does not apply to what was there first.
    let earlier: Vec<NodeId> = {
        let dom = env.dom.borrow();
        let parsing = env.state.borrow().csp.parsing;
        let parsing = parsing.filter(|&s| dom.is_connected(s) && dom.node_document(s) == document);
        let mut read = true;
        dom.descendants(document)
            .take_while(|&x| match parsing {
                Some(s) if script => std::mem::replace(&mut read, x != s),
                _ => script || x != n,
            })
            .filter(|&x| dom.element(x).is_some())
            .collect()
    };
    {
        let dom = env.dom.borrow();
        let csp = &mut env.state.borrow_mut().csp;
        csp.checked.insert(n);
        for e in earlier {
            csp.exempt.entry(e).or_insert(before as u32);
            csp.checked.insert(e);
            // (It does to a text a style element gets later.)
            if is_style_element(&dom, e) && !csp.styles.iter().any(|s| s.node == e) {
                csp.styles.push(StyleElement {
                    node: e,
                    checked: Some(text_hash(&dom, e)),
                    complete: false,
                });
            }
        }
    }
    set_entry(env, Some(document), Rc::new(list), from_header);
    // Those after it, which nobody asked about without a policy.
    check_document(env, document);
}

/// Checks the inline styles and handlers of all elements `document` has
/// already (each once).
fn check_document(env: &Env, document: NodeId) {
    let elements: Vec<NodeId> = {
        let dom = env.dom.borrow();
        if !dom.contains(document) {
            return;
        }
        dom.descendants(document)
            .filter(|&n| is_candidate(&dom, n))
            .collect()
    };
    for n in elements {
        check_element(env, n);
    }
}

/// Whether a policy may say something about element `n` itself.
fn is_candidate(dom: &Dom, n: NodeId) -> bool {
    dom.element(n).is_some_and(|e| {
        matches!(&*e.local_name, "style" | "object" | "embed")
            || e.attributes.iter().any(|a| {
                matches!(&*a.local_name, "style" | "nonce")
                    || handler_attribute(e, &a.local_name).is_some()
            })
    })
}

fn is_style_element(dom: &Dom, n: NodeId) -> bool {
    dom.element(n).is_some_and(|e| {
        &*e.local_name == "style" && matches!(e.namespace, Some(Namespace::Html | Namespace::Svg))
    })
}

/// Checks the inline style and the event handlers of an element that was
/// created or inserted, and hides its nonce.
fn check_element(env: &Env, n: NodeId) {
    let (owner, connected) = {
        let dom = env.dom.borrow();
        if dom.element(n).is_none() {
            return;
        }
        (dom.node_document(n), dom.is_connected(n))
    };
    let from_header = {
        let st = env.state.borrow();
        match st.csp.entries.iter().find(|e| e.owner == Some(owner)) {
            Some(e) => e.from_header,
            // (Elements of other documents are looked at when they come to
            // one with a policy.)
            None => return,
        }
    };
    if connected && from_header {
        hide_nonce(env, n);
    }
    let style_element = is_style_element(&env.dom.borrow(), n);
    {
        let csp = &mut env.state.borrow_mut().csp;
        if style_element && !csp.styles.iter().any(|s| s.node == n) {
            csp.styles.push(StyleElement {
                node: n,
                checked: None,
                complete: false,
            });
            // Look at it, whatever changed.
            csp.styles_version = u64::MAX;
        }
        if !csp.checked.insert(n) {
            return;
        }
    }
    let (style, handlers) = {
        let dom = env.dom.borrow();
        let mut handlers = Vec::new();
        let mut style = None;
        let attributes = dom.element(n).into_iter();
        for (e, a) in attributes.flat_map(|e| e.attributes.iter().map(move |a| (e, a))) {
            if a.namespace.is_some() {
                continue;
            }
            if &*a.local_name == "style" {
                style = Some(a.value.clone());
            } else if let Some(event) = handler_attribute(e, &a.local_name) {
                handlers.push((event.to_owned(), a.value.clone()));
            }
        }
        (style, handlers)
    };
    if let Some(text) = style {
        check_style_attribute(env, n, text);
    }
    if connected {
        check_object(env, owner, n);
    }
    for (event, source) in handlers {
        check_handler(env, n, &event, &source);
    }
}

/// An `<object>` or `<embed>` with a type but no URL makes no request the
/// policy could refuse. (There are no plugins it would show either.)
fn check_object(env: &Env, owner: NodeId, n: NodeId) {
    {
        let dom = env.dom.borrow();
        let Some(e) = dom.element(n) else { return };
        let url = match &*e.local_name {
            "object" => "data",
            "embed" => "src",
            _ => return,
        };
        let has = |a| e.attribute_ns(None, a).is_some_and(|v| !v.is_empty());
        if e.namespace != Some(Namespace::Html) || !has("type") || has(url) {
            return;
        }
    }
    let Some(list) = policies_for(env, Some(owner), Some(n)) else {
        return;
    };
    report(
        env,
        Some(owner),
        None,
        &list,
        &list.object_without_url(),
        Effective::ObjectSrc,
        "",
        None,
        "Showing an object without a URL",
    );
}

fn check_style_attribute(env: &Env, n: NodeId, text: String) {
    let blocked = inline(env, n, Inline::StyleAttribute, None, false, &text);
    let mut dom = env.dom.borrow_mut();
    if blocked {
        dom.refuse_style(n, Some(text));
    } else {
        dom.allow_style(n);
    }
}

fn check_handler(env: &Env, n: NodeId, event: &str, source: &str) {
    let blocked = inline(env, n, Inline::ScriptAttribute, None, false, source);
    let handlers = &mut env.state.borrow_mut().csp.handlers;
    if blocked {
        handlers.insert((n, event.to_owned()));
    } else if !handlers.is_empty() {
        handlers.remove(&(n, event.to_owned()));
    }
}

/// "If element's node document has a header-delivered policy": the nonce
/// stays with the element, its attribute becomes empty (a selector could
/// read it otherwise).
fn hide_nonce(env: &Env, n: NodeId) {
    let Some(nonce) = attribute(env, n, "nonce").filter(|v| !v.is_empty()) else {
        return;
    };
    env.dom.borrow_mut().set_attribute(n, "nonce", "");
    let nonces = &mut env.state.borrow_mut().csp.nonces;
    nonces.entry(n).or_insert(nonce);
}

/// The nonce of an element: its `nonce` IDL attribute.
pub fn nonce(env: &Env, n: NodeId) -> String {
    if let Some(v) = env.state.borrow().csp.nonces.get(&n) {
        return v.clone();
    }
    attribute(env, n, "nonce").unwrap_or_default()
}

/// The nonce of an element for the checks, `None` if it is not "nonceable":
/// a script whose attributes look like markup may have taken the nonce of
/// one that followed it.
fn usable_nonce(env: &Env, n: NodeId) -> Option<String> {
    let suspicious = {
        let dom = env.dom.borrow();
        let e = dom.element(n)?;
        dom.had_duplicate_attributes(n)
            || &*e.local_name == "script"
                && e.attributes.iter().any(|a| {
                    [&*a.local_name, a.value.as_str()].iter().any(|t| {
                        t.contains('<') && {
                            let t = t.to_ascii_lowercase();
                            ["<script", "<style", "<link"].iter().any(|m| t.contains(m))
                        }
                    })
                })
    };
    (!suspicious)
        .then(|| nonce(env, n))
        .filter(|v| !v.is_empty())
}

fn text_hash(dom: &Dom, n: NodeId) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for c in dom.children(n) {
        if let NodeData::Text(t) = dom.data(c) {
            h.write(t.as_bytes());
        }
    }
    0u8.hash(&mut h);
    h.finish()
}

fn text_of(dom: &Dom, n: NodeId) -> String {
    dom.children(n)
        .filter_map(|c| match dom.data(c) {
            NodeData::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect()
}

/// Whether the parser may still be in element `n`: nothing follows it.
fn is_last(dom: &Dom, n: NodeId) -> bool {
    std::iter::once(n)
        .chain(dom.ancestors(n))
        .all(|x| dom.next_sibling(x).is_none())
}

/// Checks the `<style>` elements whose text changed ("update a style
/// block").
fn check_styles(env: &Env) {
    let version = env.dom.borrow().version();
    let due: Vec<(NodeId, Option<u64>, bool)> = {
        let mut st = env.state.borrow_mut();
        let csp = &mut st.csp;
        // (One left open at the end of the text is decided when the parser
        // is done, without another change.)
        let waiting = csp.styles.iter().any(|s| s.checked.is_none());
        if csp.styles.is_empty() || (csp.styles_version == version && !waiting) {
            return;
        }
        let dom = env.dom.borrow();
        csp.styles.retain(|s| dom.contains(s.node));
        // Those a change may have touched, and those not decided yet.
        let touched: Option<HashSet<NodeId>> = dom
            .changes_since(csp.styles_version)
            .filter(|_| csp.styles_version != u64::MAX)
            .map(|changes| {
                changes
                    .iter()
                    .flat_map(|(_, c)| match *c {
                        DomChange::Children(id) => [Some(id), None],
                        DomChange::Data(id) => {
                            [Some(id), dom.contains(id).then(|| dom.parent(id)).flatten()]
                        }
                        _ => [None, None],
                    })
                    .flatten()
                    .collect()
            });
        csp.styles
            .iter()
            .filter(|s| s.checked.is_none() || touched.as_ref().is_none_or(|t| t.contains(&s.node)))
            .filter(|s| dom.is_connected(s.node))
            .map(|s| (s.node, s.checked, s.complete))
            .collect()
    };
    let parsing = env.state.borrow().parsing > 0;
    for (n, checked, complete) in due {
        let (hash, open) = {
            let dom = env.dom.borrow();
            (text_hash(&dom, n), parsing && !complete && is_last(&dom, n))
        };
        if checked == Some(hash) {
            continue;
        }
        if open {
            // Its text may not be complete: not shown until it is, unless
            // the policy allows it whatever it says.
            let owner = owner_of_element(env, n);
            let allowed = settled_policies(env, owner, Some(n)).is_none_or(|list| {
                let nonce = usable_nonce(env, n);
                !list
                    .inline(Inline::Style, nonce.as_deref(), true, "")
                    .blocked
            });
            let refused = env.dom.borrow().style_element_refused(n);
            if !allowed && !refused {
                env.dom.borrow_mut().refuse_style(n, None);
            } else if allowed && refused {
                env.dom.borrow_mut().allow_style(n);
            }
            continue;
        }
        let nonce = usable_nonce(env, n);
        let text = text_of(&env.dom.borrow(), n);
        let blocked = !text.is_empty() && inline(env, n, Inline::Style, nonce, false, &text);
        {
            let mut dom = env.dom.borrow_mut();
            if blocked {
                if !dom.style_element_refused(n) {
                    dom.refuse_style(n, None);
                }
                env.state.borrow_mut().csp.refused_styles.push(n);
            } else {
                dom.allow_style(n);
            }
        }
        let csp = &mut env.state.borrow_mut().csp;
        // (A new text is new code: the policy applies.)
        csp.exempt.remove(&n);
        if let Some(s) = csp.styles.iter_mut().find(|s| s.node == n) {
            s.checked = Some(hash);
        }
    }
    let version = env.dom.borrow().version();
    env.state.borrow_mut().csp.styles_version = version;
}

/// After a script inserted `nodes`.
pub(crate) fn nodes_inserted(vm: &Vm, nodes: &[NodeId]) {
    let env = env(vm);
    let before = queued(&env);
    if !settle_with(&env, true) {
        return;
    }
    let elements: Vec<NodeId> = {
        let dom = env.dom.borrow();
        nodes
            .iter()
            .filter(|&&n| dom.contains(n) && dom.is_connected(n))
            .flat_map(|&n| dom.descendants(n))
            .filter(|&n| is_candidate(&dom, n))
            .collect()
    };
    if !elements.is_empty() {
        for n in elements {
            check_element(&env, n);
            let csp = &mut env.state.borrow_mut().csp;
            if let Some(s) = csp.styles.iter_mut().find(|s| s.node == n) {
                s.complete = true;
            }
        }
        check_styles(&env);
    }
    locate(vm, &env, before);
}

/// After attribute `local` (in no namespace) of `el` changed; `cssom`: a
/// write through `element.style`, which no policy forbids.
pub(crate) fn attribute_changed(vm: &Vm, el: NodeId, local: &str, cssom: bool) {
    let env = env(vm);
    if local == "http-equiv" || local == "content" {
        if env.dom.borrow().is_html_element(el, "meta") {
            let connected = {
                let dom = env.dom.borrow();
                dom.is_connected(el) && declared(&dom, el).is_some()
            };
            // (One that declared its policy already does not again.)
            if connected && !env.state.borrow().csp.checked.contains(&el) {
                env.state.borrow_mut().csp.metas.push(el);
                settle_with(&env, true);
            }
        }
        return;
    }
    if local == "nonce" {
        // The attribute change steps of the slot.
        if let Some(slot) = env.state.borrow_mut().csp.nonces.get_mut(&el) {
            *slot = attribute(&env, el, local).unwrap_or_default();
        }
        return;
    }
    if !settle(&env) {
        return;
    }
    // (What it loads now, the policy did not see before.)
    if !cssom && matches!(local, "src" | "srcset" | "href" | "poster" | "data" | "rel") {
        let source = location(vm);
        let csp = &mut env.state.borrow_mut().csp;
        csp.exempt.remove(&el);
        match source {
            Some(source) => csp.sources.insert(el, source),
            None => csp.sources.remove(&el),
        };
        return;
    }
    let before = queued(&env);
    let handler = {
        let dom = env.dom.borrow();
        dom.element(el).and_then(|e| handler_attribute(e, local))
    };
    if local == "style" {
        {
            let csp = &mut env.state.borrow_mut().csp;
            csp.checked.insert(el);
            csp.exempt.remove(&el);
        }
        match attribute(&env, el, local) {
            Some(text) if !cssom && has_policy(&env, el) => check_style_attribute(&env, el, text),
            _ => env.dom.borrow_mut().allow_style(el),
        }
    } else if let Some(event) = handler {
        {
            let csp = &mut env.state.borrow_mut().csp;
            csp.checked.insert(el);
            csp.exempt.remove(&el);
        }
        if let Some(source) = attribute(&env, el, local) {
            check_handler(&env, el, event, &source);
        }
    }
    locate(vm, &env, before);
}

/// The value of attribute `local` (in no namespace) of `el`.
fn attribute(env: &Env, el: NodeId, local: &str) -> Option<String> {
    let dom = env.dom.borrow();
    dom.element(el)?
        .attribute_ns(None, local)
        .map(str::to_owned)
}

fn has_policy(env: &Env, el: NodeId) -> bool {
    let owner = owner_of_element(env, el);
    let st = env.state.borrow();
    st.csp.entries.iter().any(|e| e.owner == owner)
}

/// After `copy` was cloned from `source`, with its descendants: what was
/// decided about their style, and their nonces, go with them.
pub(crate) fn cloned(vm: &Vm, source: NodeId, copy: NodeId) {
    let env = env(vm);
    if !env.dom.borrow().has_policy_candidates() && env.state.borrow().csp.is_idle() {
        return;
    }
    let pairs: Vec<(NodeId, NodeId)> = {
        let dom = env.dom.borrow();
        dom.descendants(source).zip(dom.descendants(copy)).collect()
    };
    // (The copies are not looked at themselves: a style a script gave to
    // the original stays.)
    let added: Vec<NodeId> = {
        let checked = &mut env.state.borrow_mut().csp.checked;
        let copies = pairs.iter().map(|&(_, to)| to);
        copies.filter(|&to| checked.insert(to)).collect()
    };
    let policy = settle(&env);
    {
        let checked = &mut env.state.borrow_mut().csp.checked;
        for (from, to) in &pairs {
            if !checked.contains(from) && added.contains(to) {
                checked.remove(to);
            }
        }
    }
    if !policy {
        return;
    }
    for (from, to) in pairs {
        let refused = {
            let dom = env.dom.borrow();
            dom.element(from)
                .and_then(|e| e.attribute_ns(None, "style"))
                .filter(|t| dom.style_attribute_refused(from, t))
                .map(str::to_owned)
        };
        if let Some(text) = refused {
            env.dom.borrow_mut().refuse_style(to, Some(text));
        }
        let csp = &mut env.state.borrow_mut().csp;
        if let Some(v) = csp.nonces.get(&from).cloned() {
            csp.nonces.insert(to, v);
        }
        let events: Vec<String> = csp
            .handlers
            .iter()
            .filter(|(n, _)| *n == from)
            .map(|(_, e)| e.clone())
            .collect();
        for e in events {
            csp.handlers.insert((to, e));
        }
    }
}

/// Whether the event handler content attribute `on<event>` of `el` was
/// refused.
pub(crate) fn handler_refused(vm: &Vm, el: NodeId, event: &str) -> bool {
    let env = env(vm);
    settle(&env)
        && env
            .state
            .borrow()
            .csp
            .handlers
            .contains(&(el, event.to_owned()))
}

/// Forgets the elements that are gone, after a collection.
pub(crate) fn sweep(state: &RefCell<LoopState>, dom: &Dom) {
    let csp = &mut state.borrow_mut().csp;
    if csp.is_idle() && csp.nonces.is_empty() {
        return;
    }
    csp.exempt.retain(|&n, _| dom.contains(n));
    csp.checked.retain(|&n| dom.contains(n));
    csp.nonces.retain(|&n, _| dom.contains(n));
    csp.handlers.retain(|(n, _)| dom.contains(*n));
    csp.bases.retain(|(n, _)| dom.contains(*n));
}

// ------------------------------------------------------------------ checks

/// Queues the violations of `verdict`; returns whether it blocks.
/// `blocked` is the URL or keyword of the violation, `sample` the code at
/// fault, `what` what the console says was refused.
#[allow(clippy::too_many_arguments)]
fn report(
    env: &Env,
    owner: Owner,
    element: Option<NodeId>,
    list: &PolicyList,
    verdict: &Verdict,
    effective: Effective,
    blocked: &str,
    sample: Option<&str>,
    what: &str,
) -> bool {
    if verdict.hits.is_empty() {
        return false;
    }
    let url = url_of(env, owner);
    let document_url = rustomium_csp::reported_url(&url);
    let mut blocked = rustomium_csp::reported_url(blocked);
    // (What a cross-origin frame was sent to is not for the page to know
    // beyond its origin, as in Chrome.)
    if matches!(effective, Effective::FrameSrc | Effective::ObjectSrc)
        && blocked.starts_with("http")
    {
        let target = crate::frames::origin_of_url(&blocked, None);
        let own = owner
            .and_then(|d| crate::frames::window_for_document(env, d))
            .map_or_else(
                || crate::frames::origin_of_url(&url, None),
                |w| w.origin.borrow().clone(),
            );
        if own != target {
            blocked = target;
        }
    }
    for hit in &verdict.hits {
        let Some(policy) = list.policies.get(hit.policy as usize) else {
            continue;
        };
        // (`about:srcdoc` is no base for a relative URL.)
        let base = owner.map_or_else(|| url.clone(), |d| origin_url(env, d));
        let (reporting_api, urls) = list.report_urls(policy, &base);
        let always = effective == Effective::TrustedTypes;
        let sample = match sample {
            // (That of a sink is made of two parts.)
            Some(s) if effective == Effective::RequireTrustedTypesFor => s.to_owned(),
            Some(s) if hit.sample || always => rustomium_csp::sample(s),
            _ => String::new(),
        };
        let body = serde_json::json!({
            "documentURL": document_url,
            "referrer": "",
            "blockedURL": blocked,
            "effectiveDirective": effective.name(),
            "originalPolicy": policy.text,
            "sourceFile": null,
            "sample": sample,
            "disposition": policy.disposition.as_str(),
            "statusCode": if url.starts_with("http") { 200 } else { 0 },
            "lineNumber": null,
            "columnNumber": null,
        });
        let (endpoints, report_uri) = if reporting_api {
            (urls, Vec::new())
        } else {
            (Vec::new(), urls)
        };
        reporting::queue(
            env,
            Queued {
                owner,
                report: Report {
                    kind: "csp-violation",
                    url: document_url.clone(),
                    body,
                },
                endpoints,
                violation: Some(Violation {
                    element,
                    report_uri,
                    elsewhere: false,
                }),
            },
        );
        let (prefix, end) = match policy.disposition {
            Disposition::Enforce => ("", " The action has been blocked."),
            Disposition::Report => ("[Report Only] ", ""),
        };
        let directive = policy.deciding(effective).map_or_else(String::new, |d| {
            let mut t = d.name.clone();
            for x in &d.tokens {
                t.push(' ');
                t.push_str(x);
            }
            t
        });
        console_error(
            env,
            format!(
                "{prefix}{what} violates the following Content Security Policy directive: \
                 \"{directive}\".{end}"
            ),
        );
    }
    verdict.blocked
}

/// How many reports wait (see [`locate`]).
fn queued(env: &Env) -> usize {
    env.state.borrow().reporting.queued()
}

/// A place in a script of the page.
#[derive(Debug, Clone)]
struct Location {
    /// The URL as reports give it.
    file: String,
    line: u32,
    column: u32,
}

/// Where the innermost script of the page is.
fn location(vm: &Vm) -> Option<Location> {
    // `path:line:column`.
    let location = vm.script_location()?;
    let mut parts = location.rsplitn(3, ':');
    let column = parts.next()?.parse().ok()?;
    let line = parts.next()?.parse().ok()?;
    let path = parts.next()?;
    let path = path.split("#inline-module-").next().unwrap_or(path);
    (path != "<anonymous>").then(|| Location {
        file: rustomium_csp::reported_url(path),
        line,
        column,
    })
}

/// Notes the script that is running as the source of the violations queued
/// since there were `before`.
fn locate(vm: &Vm, env: &Env, before: usize) {
    if queued(env) == before {
        return;
    }
    if let Some(source) = location(vm) {
        attribute_to(env, before, &source);
    }
}

/// Notes `source` as that of the violations queued since there were
/// `before`.
fn attribute_to(env: &Env, before: usize, source: &Location) {
    let mut st = env.state.borrow_mut();
    for q in st.reporting.queued_since(before) {
        if q.violation.is_some() {
            q.report.body["sourceFile"] = source.file.clone().into();
            q.report.body["lineNumber"] = source.line.into();
            q.report.body["columnNumber"] = source.column.into();
        }
    }
}

/// Runs `check` with the running script as the source of its violations.
pub fn from_script<R>(vm: &Vm, check: impl FnOnce(&Env) -> R) -> R {
    let env = env(vm);
    let before = queued(&env);
    let r = check(&env);
    locate(vm, &env, before);
    r
}

/// What a request is about: for the checks and the message.
fn noun(effective: Effective) -> &'static str {
    match effective {
        Effective::ScriptSrc | Effective::ScriptSrcElem | Effective::ScriptSrcAttr => {
            "Loading the script"
        }
        Effective::StyleSrcElem | Effective::StyleSrcAttr => "Loading the stylesheet",
        Effective::ImgSrc => "Loading the image",
        Effective::FontSrc => "Loading the font",
        Effective::ConnectSrc => "Connecting to",
        Effective::MediaSrc => "Loading media from",
        Effective::ObjectSrc => "Loading plugin data from",
        Effective::FrameSrc => "Framing",
        Effective::WorkerSrc => "Creating a worker from",
        Effective::ManifestSrc => "Loading the manifest",
        Effective::BaseUri => "Setting the document's base URI to",
        Effective::FormAction => "Sending form data to",
        Effective::FrameAncestors => "Framing",
        Effective::DefaultSrc | Effective::TrustedTypes | Effective::RequireTrustedTypesFor => {
            "Loading"
        }
    }
}

/// The nonce and integrity metadata of a request.
#[derive(Debug, Clone, Default)]
pub struct Metadata {
    /// The nonce, empty without a usable one.
    pub nonce: String,
    /// The integrity metadata.
    pub integrity: String,
    /// Whether the parser inserted the element.
    pub parser_inserted: bool,
}

impl Metadata {
    /// That of a request with this integrity metadata for `element`.
    pub fn of(env: &Env, element: NodeId, integrity: &str, parser_inserted: bool) -> Metadata {
        // (Nobody asks without a policy.)
        if !settle(env) {
            return Metadata::default();
        }
        Metadata {
            nonce: usable_nonce(env, element).unwrap_or_default(),
            integrity: integrity.to_owned(),
            parser_inserted,
        }
    }

    fn request(&self, effective: Effective) -> Request<'_> {
        Request {
            effective,
            nonce: &self.nonce,
            integrity: &self.integrity,
            parser_inserted: self.parser_inserted,
        }
    }
}

/// `upgrade-insecure-requests`, for a request `owner` makes: the URL to
/// request, if it is another one.
pub fn upgraded(env: &Env, owner: Owner, url: &str) -> Option<String> {
    if !(url.starts_with("http:") || url.starts_with("ws:")) {
        return None;
    }
    let list = policies_of(env, owner)?;
    if !list.upgrades_insecure_requests() {
        return None;
    }
    let mut u = Url::parse(url).ok()?;
    rustomium_csp::upgrade(&mut u);
    let href = u.href();
    (href != url).then_some(href)
}

/// `url` as the policies see it: an object URL, which is a `data:` URL in
/// this engine, is a `blob:` URL to them.
fn matched_url(url: &str) -> Option<Url> {
    if !url.starts_with("data:") {
        return Url::parse(url).ok();
    }
    let short = if crate::workers::was_object_url(url) {
        "blob:null/"
    } else {
        "data:,"
    };
    Url::parse(short).ok()
}

/// `url` as violations show it.
fn shown_url(url: &str) -> &str {
    if crate::workers::was_object_url(url) {
        "blob"
    } else {
        url
    }
}

/// "Should request be blocked by Content Security Policy": whether the
/// request `owner` makes for `url` (for `element`, if any) is blocked.
/// Violations are reported.
pub fn request(
    env: &Env,
    owner: Owner,
    element: Option<NodeId>,
    effective: Effective,
    metadata: &Metadata,
    url: &str,
) -> bool {
    let Some(list) = policies_for(env, owner, element) else {
        return false;
    };
    let Some(u) = matched_url(url) else {
        return false;
    };
    let verdict = list.request(&metadata.request(effective), &u, false);
    let what = format!(
        "{} '{}'",
        noun(effective),
        if matches!(u.scheme(), "data" | "blob") {
            u.protocol()
        } else {
            url.to_owned()
        }
    );
    let before = queued(env);
    let blocked = report(
        env,
        owner,
        None,
        &list,
        &verdict,
        effective,
        shown_url(url),
        None,
        &what,
    );
    let source = element.and_then(|e| env.state.borrow().csp.sources.get(&e).cloned());
    if let Some(source) = source {
        attribute_to(env, before, &source);
    }
    blocked
}

/// [`request`] for the preload scanner: nothing is reported, the parser
/// gets there.
pub fn would_block(
    env: &Env,
    owner: Owner,
    effective: Effective,
    metadata: &Metadata,
    url: &str,
) -> bool {
    policies_of(env, owner).is_some_and(|list| {
        matched_url(url).is_some_and(|u| {
            list.request(&metadata.request(effective), &u, false)
                .blocked
        })
    })
}

/// [`would_block`] for a list that is not the document's own: the preload
/// scanner reads policies before the parser does.
pub fn list_blocks(
    list: &PolicyList,
    effective: Effective,
    metadata: &Metadata,
    url: &str,
) -> bool {
    matched_url(url).is_some_and(|u| {
        list.request(&metadata.request(effective), &u, false)
            .blocked
    })
}

/// The error of a request [`connect`] refused, for the console.
pub(crate) const CONNECTION_REFUSED: &str = "blocked by the Content Security Policy";

/// The checks of a request the current realm makes (`connect-src`): whether
/// it is refused. `url` becomes the one to request; `guard` is for its
/// redirects.
pub(crate) fn connect(vm: &Vm, url: &mut String, guard: &mut Option<Box<Guard>>) -> bool {
    from_script(vm, |env| {
        if !settle(env) {
            return false;
        }
        let owner = owner_of_realm(env, vm.realm);
        if let Some(u) = upgraded(env, owner, url) {
            *url = u;
        }
        let granted = {
            let granted = &mut env.state.borrow_mut().csp.granted;
            let i = granted.iter().position(|(u, _)| u == url);
            i.map(|i| granted.swap_remove(i).1)
        };
        let effective = granted.unwrap_or(Effective::ConnectSrc);
        let none = Metadata::default();
        *guard = self::guard(env, owner, None, effective, &none);
        // (That was checked before.)
        granted.is_none() && request(env, owner, None, effective, &none, url)
    })
}

/// The checks of a worker the current realm starts (`worker-src`), like
/// [`connect`].
pub(crate) fn worker(vm: &Vm, url: &mut String, guard: &mut Option<Box<Guard>>) -> bool {
    load(vm, Effective::WorkerSrc, url, guard)
}

/// [`worker`]'s guard, for a worker that was allowed.
pub(crate) fn worker_guard(vm: &Vm) -> Option<Box<Guard>> {
    let env = env(vm);
    let owner = owner_of_realm(&env, vm.realm);
    guard(
        &env,
        owner,
        None,
        Effective::WorkerSrc,
        &Metadata::default(),
    )
}

/// The checks of a script `importScripts()` asks for, like [`connect`].
pub(crate) fn imported_script(vm: &Vm, url: &mut String, guard: &mut Option<Box<Guard>>) -> bool {
    load(vm, Effective::ScriptSrcElem, url, guard)
}

/// The checks of a request the current realm makes without an element.
fn load(vm: &Vm, effective: Effective, url: &mut String, guard: &mut Option<Box<Guard>>) -> bool {
    from_script(vm, |env| {
        if !settle(env) {
            return false;
        }
        let owner = owner_of_realm(env, vm.realm);
        if let Some(u) = upgraded(env, owner, url) {
            *url = u;
        }
        let none = Metadata::default();
        *guard = self::guard(env, owner, None, effective, &none);
        request(env, owner, None, effective, &none, url)
    })
}

/// `N.workerAllowed(url)`: whether a `SharedWorker` may be started from
/// `url`.
pub(crate) fn n_worker_allowed(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let mut url = vm.to_string(&c.arg(0))?.to_rust_string();
    Ok(Value::Bool(!worker(vm, &mut url, &mut None)))
}

/// `N.allowed(url, directive)`: whether a `FontFace` (`font-src`) or a text
/// track (`media-src`) may load `url`. The `fetch()` that follows does the
/// loading.
pub(crate) fn n_allowed(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let url = vm.to_string(&c.arg(0))?.to_rust_string();
    let effective = if vm.to_string(&c.arg(1))?.to_rust_string() == "media-src" {
        Effective::MediaSrc
    } else {
        Effective::FontSrc
    };
    let base = crate::view::document_base(vm);
    let allowed = from_script(vm, |env| {
        if !settle(env) {
            return true;
        }
        let owner = owner_of_realm(env, vm.realm);
        let Ok(u) = Url::parse_with_base(&url, Url::parse(&base).ok().as_ref()) else {
            return true;
        };
        let href = u.href();
        let href = upgraded(env, owner, &href).unwrap_or(href);
        let none = Metadata::default();
        if request(env, owner, None, effective, &none, &href) {
            return false;
        }
        env.state.borrow_mut().csp.granted.push((href, effective));
        true
    });
    Ok(Value::Bool(allowed))
}

/// What the redirects of a request are checked against, by whoever follows
/// them.
pub fn guard(
    env: &Env,
    owner: Owner,
    element: Option<NodeId>,
    effective: Effective,
    metadata: &Metadata,
) -> Option<Box<Guard>> {
    let list = policies_for(env, owner, element)?;
    list_guard(env, &list, owner, effective, metadata)
}

/// [`guard`] with a list that is not (yet) the document's own.
pub fn list_guard(
    env: &Env,
    list: &PolicyList,
    owner: Owner,
    effective: Effective,
    metadata: &Metadata,
) -> Option<Box<Guard>> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let environment = {
        let st = env.state.borrow();
        if st.csp.environment.get() == 0 {
            st.csp.environment.set(NEXT.fetch_add(1, Ordering::Relaxed));
        }
        st.csp.environment.get()
    };
    let from = rustomium_csp::GuardOwner {
        environment,
        document: owner.map_or(u64::MAX, NodeId::to_bits),
    };
    list.guard(&metadata.request(effective), from).map(Box::new)
}

/// "Should response to request be blocked by Content Security Policy", for
/// what a service worker answered to the request for `url` that `guard`
/// belongs to: where its response comes from counts like the target of a
/// redirect. (A response the worker made up comes from nowhere.)
pub fn answer_refused(guard: Option<&Guard>, url: &str, answer: &crate::NetResponse) -> bool {
    let from = if answer.url.is_empty() {
        &answer.source
    } else {
        &answer.url
    };
    !from.is_empty() && rustomium_csp::pending::check(guard, url, from)
}

/// Fires `error` at the `<style>` elements that were refused. Returns whether
/// there were any.
pub(crate) fn fire_refused(vm: &mut Vm, env: &Env) -> JsResult<bool> {
    let refused = std::mem::take(&mut env.state.borrow_mut().csp.refused_styles);
    let any = !refused.is_empty();
    for n in refused {
        if env.dom.borrow().is_connected(n) {
            let element = crate::rt::wrap_node(vm, n);
            crate::dom::events::fire_event(vm, element, "error", false, false)?;
        }
    }
    Ok(any)
}

/// Queues the violations by redirects that the network found.
pub(crate) fn take_redirected(env: &Env) {
    let environment = env.state.borrow().csp.environment.get();
    if environment == 0 {
        return;
    }
    for r in rustomium_csp::pending::take(environment) {
        let owner = (r.owner.document != u64::MAX).then(|| NodeId::from_bits(r.owner.document));
        if owner.is_some_and(|d| !env.dom.borrow().contains(d)) {
            continue;
        }
        let Some(list) = policies_of(env, owner) else {
            continue;
        };
        let verdict = Verdict {
            blocked: false,
            hits: r
                .policies
                .iter()
                .map(|&policy| rustomium_csp::Hit {
                    policy,
                    sample: false,
                })
                .collect(),
        };
        let what = if r.direct {
            format!("Importing '{}' into a worker", r.url)
        } else {
            format!(
                "{} '{}' was redirected; the redirect",
                noun(r.effective),
                r.url
            )
        };
        report(
            env,
            owner,
            None,
            &list,
            &verdict,
            r.effective,
            &r.url,
            None,
            &what,
        );
    }
}

fn inline(
    env: &Env,
    element: NodeId,
    kind: Inline,
    nonce: Option<String>,
    parser_inserted: bool,
    text: &str,
) -> bool {
    let owner = owner_of_element(env, element);
    let Some(list) = settled_policies(env, owner, Some(element)) else {
        return false;
    };
    let verdict = list.inline(kind, nonce.as_deref(), parser_inserted, text);
    let what = match kind {
        Inline::Script => "Executing an inline script",
        Inline::ScriptAttribute => "Executing an inline event handler",
        Inline::Navigation => "Running a JavaScript URL", // (not of an element)
        Inline::Style | Inline::StyleAttribute => "Applying an inline style",
    };
    report(
        env,
        owner,
        Some(element),
        &list,
        &verdict,
        kind.effective(),
        "inline",
        Some(text),
        what,
    )
}

/// Whether the script of the `javascript:` URL `url` must not run, for the
/// document of `realm`.
///
/// `frame`: the frame element whose attribute it is, which hears of it.
pub(crate) fn javascript_url(vm: &Vm, realm: RealmId, frame: Option<NodeId>, url: &str) -> bool {
    let env = env(vm);
    if !settle(&env) {
        return false;
    }
    let owner = owner_of_realm(&env, realm);
    let Some(list) = policies_of(&env, owner) else {
        return false;
    };
    let verdict = list.inline(Inline::Navigation, None, false, url);
    report(
        &env,
        owner,
        frame,
        &list,
        &verdict,
        Inline::Navigation.effective(),
        "inline",
        Some(url),
        "Running a JavaScript URL",
    )
}

/// Whether the inline script `element` with this `text` must not run.
pub fn inline_script(env: &Env, element: NodeId, parser_inserted: bool, text: &str) -> bool {
    if !settle(env) {
        return false;
    }
    let nonce = usable_nonce(env, element);
    let before = queued(env);
    let blocked = inline(env, element, Inline::Script, nonce, parser_inserted, text);
    if let Some((line, column)) = script_start(env, element) {
        let mut st = env.state.borrow_mut();
        for q in st.reporting.queued_since(before) {
            q.report.body["sourceFile"] = q.report.body["documentURL"].clone();
            q.report.body["lineNumber"] = line.into();
            q.report.body["columnNumber"] = column.into();
        }
    }
    blocked
}

/// [`oxide_js::vm::Vm::code_generation_hook`]: `'unsafe-eval'` and
/// `'wasm-unsafe-eval'`.
pub(crate) fn code_generation(
    vm: &mut Vm,
    realm: RealmId,
    code: CodeGeneration<'_>,
) -> JsResult<()> {
    let untrusted = match code {
        CodeGeneration::Eval(s, false) => {
            crate::trusted_types::compilation_refused(vm, realm, &s.to_rust_string(), "eval")?
        }
        // (Without the parentheses.)
        CodeGeneration::Function(s, false) => crate::trusted_types::compilation_refused(
            vm,
            realm,
            s.strip_prefix('(')
                .and_then(|s| s.strip_suffix(')'))
                .unwrap_or(s),
            "Function",
        )?,
        _ => false,
    };
    if untrusted {
        return Err(vm.throw_error(
            ErrorType::Eval,
            "Evaluating a string as JavaScript violates the following Content Security Policy \
             directive because this document requires 'Trusted Type' assignment.",
        ));
    }
    let Some(source) = refused_code(vm, realm, code) else {
        return Ok(());
    };
    Err(match code {
        CodeGeneration::Wasm => oxide_js::raw::wasm::jsapi::compile_refused(
            vm,
            &format!(
                "Compiling or instantiating WebAssembly module violates the following Content \
                 Security policy directive because neither 'wasm-unsafe-eval' nor 'unsafe-eval' \
                 is an allowed source of script: \"{source}\""
            ),
        ),
        _ => vm.throw_error(
            ErrorType::Eval,
            &format!(
                "Evaluating a string as JavaScript violates the following Content Security \
                 Policy directive because 'unsafe-eval' is not an allowed source of script: \
                 \"{source}\"."
            ),
        ),
    })
}

/// The directive that forbids `code` in `realm`; violations are reported.
fn refused_code(vm: &Vm, realm: RealmId, code: CodeGeneration<'_>) -> Option<String> {
    let env = env(vm);
    if !settle(&env) {
        return None;
    }
    let owner = owner_of_realm(&env, realm);
    let list = policies_of(&env, owner)?;
    let (verdict, keyword, sample) = match code {
        CodeGeneration::Eval(s, _) => (list.eval(), "eval", s.to_rust_string()),
        CodeGeneration::Function(s, _) => (list.eval(), "eval", s.to_owned()),
        CodeGeneration::Wasm => (list.wasm(), "wasm-eval", String::new()),
    };
    let before = queued(&env);
    let blocked = report(
        &env,
        owner,
        None,
        &list,
        &verdict,
        Effective::ScriptSrc,
        keyword,
        Some(&sample),
        if keyword == "eval" {
            "Evaluating a string as JavaScript"
        } else {
            "Compiling a WebAssembly module"
        },
    );
    locate(vm, &env, before);
    blocked.then(|| {
        verdict
            .hits
            .iter()
            .filter_map(|h| list.policies.get(h.policy as usize))
            .find(|p| p.disposition == Disposition::Enforce)
            .and_then(|p| p.deciding(Effective::ScriptSrc))
            .map(|d| format!("{} {}", d.name, d.tokens.join(" ")))
            .unwrap_or_default()
    })
}

/// Whether the string `source` must not become the code of a timer.
pub(crate) fn timer_refused(vm: &Vm, source: &str) -> bool {
    refused_code(vm, vm.realm, CodeGeneration::Eval(&source.into(), true)).is_some()
}

/// `base-uri`: whether the `href` of the `base` element `element` must not
/// become the base URL of its document.
pub fn base_refused(env: &Env, element: NodeId, url: &Url) -> bool {
    let owner = owner_of_element(env, element);
    let Some(list) = policies_for(env, owner, Some(element)) else {
        return false;
    };
    let verdict = list.base(url);
    // (The base URL is asked for again and again.)
    let key = (element, url.href());
    let known = !env.state.borrow_mut().csp.bases.insert(key);
    if known {
        return verdict.blocked;
    }
    report(
        env,
        owner,
        None,
        &list,
        &verdict,
        Effective::BaseUri,
        &url.href(),
        None,
        &format!("Setting the document's base URI to '{}'", url.href()),
    )
}

/// Whether the navigation of the frame element `frame` to `url` is blocked
/// by its document (`frame-src`, `object-src`), like [`connect`].
pub(crate) fn frame(env: &Env, frame: NodeId, url: &mut String) -> bool {
    if url.starts_with("about:") || !settle(env) {
        return false;
    }
    let owner = owner_of_element(env, frame);
    if let Some(u) = upgraded(env, owner, url) {
        *url = u;
    }
    let none = Metadata::default();
    request(
        env,
        owner,
        Some(frame),
        frame_directive(env, frame),
        &none,
        url,
    )
}

fn frame_directive(env: &Env, frame: NodeId) -> Effective {
    let dom = env.dom.borrow();
    if dom.is_html_element(frame, "object") || dom.is_html_element(frame, "embed") {
        Effective::ObjectSrc
    } else {
        Effective::FrameSrc
    }
}

/// What the redirects of navigations of the frame element `frame` are
/// checked against.
pub fn frame_guard(env: &Env, frame: NodeId) -> Option<Box<Guard>> {
    let owner = owner_of_element(env, frame);
    guard(
        env,
        owner,
        Some(frame),
        frame_directive(env, frame),
        &Metadata::default(),
    )
}

/// The origins of the documents the frame element `frame` is in, from its
/// own document to the top-level one.
pub fn ancestor_origins(env: &Env, frame: NodeId) -> Vec<String> {
    let mut origins = Vec::new();
    let document = env.dom.borrow().node_document(frame);
    let mut window = crate::frames::window_for_document(env, document);
    while let Some(w) = window {
        origins.push(crate::frames::display_origin(&w.origin.borrow()).to_owned());
        window = w
            .parent
            .and_then(|p| crate::frames::window_for_global(env, p));
    }
    if let Some(c) = crate::oopif::context(env) {
        origins.extend(c.ancestors);
    }
    origins
}

/// `frame-ancestors`: whether the document at `url`, whose response has the
/// policies `list`, must not be shown in a frame below `ancestors`. The
/// violations are the framed document's: they go to its endpoints, and the
/// page hears nothing.
pub fn framing_refused(env: &Env, list: &PolicyList, url: &str, ancestors: &[String]) -> bool {
    if list.is_empty() {
        return false;
    }
    let verdict = list.frame_ancestors(ancestors);
    let blocked = ancestors.first().map_or("", String::as_str);
    let before = queued(env);
    let refused = report(
        env,
        None,
        None,
        list,
        &verdict,
        Effective::FrameAncestors,
        blocked,
        None,
        &format!("Framing '{url}'"),
    );
    let document_url = rustomium_csp::reported_url(url);
    let mut st = env.state.borrow_mut();
    let violated: Vec<_> = verdict
        .hits
        .iter()
        .filter_map(|h| list.policies.get(h.policy as usize))
        .collect();
    for (q, policy) in st.reporting.queued_since(before).zip(violated) {
        q.report.url.clone_from(&document_url);
        q.report.body["documentURL"] = document_url.clone().into();
        q.report.body["statusCode"] = 200.into();
        let (reporting_api, urls) = list.report_urls(policy, url);
        let (endpoints, report_uri) = if reporting_api {
            (urls, Vec::new())
        } else {
            (Vec::new(), urls)
        };
        q.endpoints = endpoints;
        if let Some(v) = &mut q.violation {
            v.report_uri = report_uri;
            v.elsewhere = true;
        }
    }
    refused
}

/// `form-action`: whether `form` must not be submitted to `url`, like
/// [`connect`].
pub(crate) fn form(vm: &Vm, form: NodeId, url: &mut String) -> bool {
    from_script(vm, |env| {
        if !settle(env) {
            return false;
        }
        let owner = owner_of_element(env, form);
        if let Some(u) = upgraded(env, owner, url) {
            *url = u;
        }
        let none = Metadata::default();
        request(env, owner, Some(form), Effective::FormAction, &none, url)
    })
}

/// What the redirects of a submission of `form` are checked against.
pub(crate) fn form_guard(vm: &Vm, form: NodeId) -> Option<Box<Guard>> {
    let env = env(vm);
    let owner = owner_of_element(&env, form);
    guard(
        &env,
        owner,
        Some(form),
        Effective::FormAction,
        &Metadata::default(),
    )
}

/// `media-src`, for the source of a media element.
pub(crate) fn media(vm: &Vm, element: NodeId, url: &mut String) -> bool {
    from_script(vm, |env| {
        if !settle(env) {
            return false;
        }
        let owner = owner_of_element(env, element);
        if let Some(u) = upgraded(env, owner, url) {
            *url = u;
        }
        let none = Metadata::default();
        request(env, owner, Some(element), Effective::MediaSrc, &none, url)
    })
}

/// [`media`]'s guard.
pub(crate) fn media_guard(vm: &Vm, element: NodeId) -> Option<Box<Guard>> {
    let env = env(vm);
    let owner = owner_of_element(&env, element);
    let none = Metadata::default();
    guard(&env, owner, Some(element), Effective::MediaSrc, &none)
}

/// The sandbox flags of `document`: those of its frame, `attribute`, with
/// those of its policies.
pub(crate) fn sandboxed(
    env: &Env,
    document: NodeId,
    attribute: crate::state::Sandbox,
) -> crate::state::Sandbox {
    let mut out = attribute;
    let Some(list) = policies_of(env, Some(document)) else {
        return out;
    };
    for value in list.sandbox() {
        out = out.and(crate::state::Sandbox::parse(Some(&value)));
    }
    out
}

/// Sandboxes the page's top-level document as its policies say (after
/// [`set_policies`]).
pub fn sandbox_page(vm: &mut Vm) {
    let env = env(vm);
    let Some(document) = env.document.get() else {
        return;
    };
    let windows = env.windows.borrow();
    let Some(w) = windows.first() else {
        return;
    };
    let old = w.sandbox.get();
    let sandbox = sandboxed(&env, document, old);
    if sandbox == old {
        return;
    }
    w.sandbox.set(sandbox);
    if !sandbox.same_origin && (!old.active || old.same_origin) {
        *w.origin.borrow_mut() = crate::frames::opaque_origin();
    }
}

/// Whether the `href` of the `base` element `element` may be the base URL
/// of its document, as far as is known: for whoever cannot let
/// [`base_refused`] change anything.
pub fn base_allowed(env: &Env, element: NodeId, url: &Url) -> bool {
    let owner = owner_of_element(env, element);
    settled_policies(env, owner, Some(element)).is_none_or(|list| !list.base(url).blocked)
}

/// The `sandbox` attribute value `document` has with that of its response:
/// the flags of both apply, so only what every one allows is allowed.
/// `None`: no sandbox.
pub fn merged_sandbox(attribute: Option<&str>, list: &PolicyList) -> Option<String> {
    let mut all: Vec<Vec<String>> = Vec::new();
    let tokens = |v: &str| {
        v.split_ascii_whitespace()
            .map(str::to_ascii_lowercase)
            .collect::<Vec<_>>()
    };
    all.extend(attribute.map(tokens));
    all.extend(list.sandbox().iter().map(|v| tokens(v)));
    let mut all = all.into_iter();
    let first = all.next()?;
    let merged = all.fold(first, |acc, next| {
        acc.into_iter().filter(|t| next.contains(t)).collect()
    });
    Some(merged.join(" "))
}

/// `N.nonce(element)`.
pub(crate) fn n_nonce(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = crate::rt::wrap::node_of_value(vm, &c.arg(0)) else {
        return Ok(Value::str(""));
    };
    let env = env(vm);
    settle(&env);
    Ok(Value::str(&nonce(&env, el)))
}

/// `N.setNonce(element, value)`.
pub(crate) fn n_set_nonce(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let value = vm.to_string(&c.arg(1))?.to_rust_string();
    if let Some(el) = crate::rt::wrap::node_of_value(vm, &c.arg(0)) {
        env(vm).state.borrow_mut().csp.nonces.insert(el, value);
    }
    Ok(Value::Undefined)
}

/// `N.styleRefused(element)`: whether a `style` element has no sheet.
pub(crate) fn n_style_refused(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = crate::rt::wrap::node_of_value(vm, &c.arg(0)) else {
        return Ok(Value::Bool(false));
    };
    let env = env(vm);
    Ok(Value::Bool(
        settle(&env) && env.dom.borrow().style_element_refused(el),
    ))
}

/// Whether the sink `sink` of `realm` must not get `source`, which is not a
/// trusted value; violations are reported.
pub(crate) fn sink_refused(vm: &Vm, realm: RealmId, sink: &str, source: &str) -> bool {
    let env = env(vm);
    let owner = owner_of_realm(&env, realm);
    let Some(list) = policies_of(&env, owner) else {
        return false;
    };
    let before = queued(&env);
    // What all functions start with says nothing.
    let source = match source.find(" anonymous(") {
        Some(i) if sink == "Function" => &source[i + " anonymous".len()..],
        _ => source,
    };
    let blocked = report(
        &env,
        owner,
        None,
        &list,
        &list.sink_mismatch(),
        Effective::RequireTrustedTypesFor,
        "trusted-types-sink",
        Some(&format!("{sink}|{}", rustomium_csp::sample(source))),
        &format!("The assignment of a string to '{sink}'"),
    );
    locate(vm, &env, before);
    blocked
}

/// `N.refused(name, exists)`: "should Trusted Type policy
/// creation be blocked".
pub(crate) fn n_trusted_type_refused(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let name = vm.to_string(&c.arg(0))?.to_rust_string();
    let exists = c.arg(1).to_boolean();
    let realm = vm.realm;
    let blocked = from_script(vm, |env| {
        let owner = owner_of_realm(env, realm);
        let Some(list) = policies_of(env, owner) else {
            return false;
        };
        let verdict = list.trusted_type_policy(&name, exists);
        report(
            env,
            owner,
            None,
            &list,
            &verdict,
            Effective::TrustedTypes,
            "trusted-types-policy",
            Some(&name),
            &format!("Creating a TrustedTypePolicy named '{name}'"),
        )
    });
    Ok(Value::Bool(blocked))
}
