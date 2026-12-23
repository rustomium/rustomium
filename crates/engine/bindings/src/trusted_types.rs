//! Trusted Types: what `require-trusted-types-for 'script'` asks of the
//! places that turn strings into code or markup ("sinks"). The policies and
//! the trusted values are in JavaScript ([`TRUSTED_TYPES_PRELUDE`]), loaded
//! on first use.
//!
//! A page without such a policy pays one check per sink. The browser's own
//! scripts may use the sinks; those that offer one to pages ask
//! ([`n_trusted_string`]) before they do.
//!
//! Spec: <https://w3c.github.io/trusted-types/dist/spec/>

use oxide_js::vm::{CallCtx, ErrorType, JsResult, RealmId, Throw, Value, Vm};
use rustomium_dom::{Dom, Namespace, NodeId};

use crate::state::{Env, env};

/// The factory, the policies and the trusted values, in JavaScript.
pub const TRUSTED_TYPES_PRELUDE: &str = include_str!("trusted_types.js");

/// The function of the prelude that knows the values and default policies.
const HOOK: &str = "trustedTypes";

/// What the prelude defines.
pub(crate) const GLOBALS: &[&str] = &[
    "trustedTypes",
    "TrustedHTML",
    "TrustedScript",
    "TrustedScriptURL",
    "TrustedTypePolicy",
    "TrustedTypePolicyFactory",
];

pub(crate) const HTML: &str = "TrustedHTML";
pub(crate) const SCRIPT: &str = "TrustedScript";
pub(crate) const SCRIPT_URL: &str = "TrustedScriptURL";

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("registerHook", 2, crate::frames::n_register_realm_hook),
    ("refused", 2, crate::csp::n_trusted_type_refused),
    ("attributeType", 4, n_attribute_type),
];

/// Runs [`TRUSTED_TYPES_PRELUDE`] in the current realm.
pub(crate) fn install_trusted_types_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(
        vm,
        "rustomium:trusted-types",
        TRUSTED_TYPES_PRELUDE,
        NATIVES,
    );
}

/// The type (`TrustedHTML`, …) and the text of a trusted value, whatever
/// window it is from.
pub(crate) fn trusted_value(vm: &mut Vm, v: &Value) -> Option<(&'static str, String)> {
    if !matches!(v, Value::Object(_)) {
        return None;
    }
    let hooks: Vec<(RealmId, Value)> = env(vm)
        .state
        .borrow()
        .realm_hooks
        .iter()
        .filter(|(_, n, _)| n == HOOK)
        .map(|(r, _, f)| (*r, f.clone()))
        .collect();
    vm.root(v);
    for (realm, hook) in hooks {
        for kind in [HTML, SCRIPT, SCRIPT_URL] {
            let args = [Value::str("value"), v.clone(), Value::str(kind)];
            if let Ok(Value::String(s)) = call(vm, realm, &hook, &args) {
                return Some((kind, s.to_rust_string()));
            }
        }
    }
    None
}

fn call(vm: &mut Vm, realm: RealmId, hook: &Value, args: &[Value]) -> JsResult<Value> {
    for a in args {
        vm.root(a);
    }
    let saved = std::mem::replace(&mut vm.realm, realm);
    let r = vm.call(hook, Value::Undefined, args);
    vm.realm = saved;
    r
}

/// Whether the sinks of `realm` take trusted values only, or report that
/// they were given something else.
pub(crate) fn required(vm: &Vm, realm: RealmId) -> bool {
    let env = env(vm);
    if !crate::csp::settle(&env) {
        return false;
    }
    let owner = crate::integrity::owner_of_realm(&env, realm);
    crate::csp::policies_of(&env, owner).is_some_and(|l| l.requires_trusted_types(true))
}

/// "Get trusted type compliant string" in `realm`, where [`required`] is
/// true, for the string or trusted value `v`.
pub(crate) fn compliant(
    vm: &mut Vm,
    realm: RealmId,
    v: &Value,
    kind: &'static str,
    sink: &str,
) -> JsResult<String> {
    if let Some((k, text)) = trusted_value(vm, v)
        && k == kind
    {
        return Ok(text);
    }
    let text = vm.to_string(v)?;
    if let Some(text) = by_default_policy(vm, realm, &text, kind, sink)? {
        return Ok(text);
    }
    let text = text.to_rust_string();
    if !crate::csp::sink_refused(vm, realm, sink, &text) {
        return Ok(text);
    }
    Err(vm.throw_error(
        ErrorType::Type,
        &format!(
            "Failed to set or run '{sink}': This document requires '{kind}' assignment. The \
             action has been blocked."
        ),
    ))
}

/// "Process value with a default policy", if there is one that has a say.
fn by_default_policy(
    vm: &mut Vm,
    realm: RealmId,
    text: &oxide_js::vm::JsStr,
    kind: &str,
    sink: &str,
) -> JsResult<Option<String>> {
    let Some(hook) = crate::frames::realm_hook(vm, realm, HOOK) else {
        return Ok(None);
    };
    let args = [
        Value::str("default"),
        Value::String(text.clone()),
        Value::str(kind),
        Value::str(sink),
    ];
    Ok(match call(vm, realm, &hook, &args)? {
        Value::String(s) => Some(s.to_rust_string()),
        _ => None,
    })
}

/// The text a sink of the current realm gets for the argument `v`, or `None`
/// where it takes any: the usual conversion applies then.
pub(crate) fn sink_text(
    vm: &mut Vm,
    v: &Value,
    kind: &'static str,
    sink: &str,
) -> JsResult<Option<String>> {
    let realm = vm.realm;
    if !required(vm, realm) || vm.called_by_builtin() {
        return Ok(None);
    }
    compliant(vm, realm, v, kind, sink).map(Some)
}

/// The names of the types, for the generated bindings.
pub(crate) fn kind_of(name: &str) -> &'static str {
    match name {
        HTML => HTML,
        SCRIPT => SCRIPT,
        _ => SCRIPT_URL,
    }
}

/// `N.trustedString(value, type, sink)`: the string a sink implemented in a
/// prelude gets for `value`.
pub(crate) fn n_trusted_string(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let kind = vm.to_string(&c.arg(1))?.to_rust_string();
    let sink = vm.to_string(&c.arg(2))?.to_rust_string();
    let realm = vm.realm;
    if !required(vm, realm) {
        return Ok(Value::String(vm.to_string(&c.arg(0))?));
    }
    let text = compliant(vm, realm, &c.arg(0), kind_of(&kind), &sink)?;
    Ok(Value::str(&text))
}

// ------------------------------------------------------------ attributes

/// Event handlers that are not in the interfaces of the bindings: those of
/// SVG animations, encrypted media and what preludes define.
const HANDLERS: [&str; 19] = [
    "onbegin",
    "onend",
    "onrepeat",
    "onencrypted",
    "onwaitingforkey",
    "onanimationstart",
    "onanimationend",
    "onanimationiteration",
    "onanimationcancel",
    "ontransitionrun",
    "ontransitionstart",
    "ontransitionend",
    "ontransitioncancel",
    "ontouchstart",
    "ontouchend",
    "ontouchmove",
    "ontouchcancel",
    "onfullscreenchange",
    "onfullscreenerror",
];

/// Whether `name` is an event handler content attribute.
fn is_handler(name: &str) -> bool {
    use crate::generated as g;
    if !name.starts_with("on") {
        return false;
    }
    [
        &g::HTML_ELEMENT_SPEC,
        &g::HTML_BODY_ELEMENT_SPEC,
        &g::HTML_MEDIA_ELEMENT_SPEC,
        &g::ELEMENT_SPEC,
        &g::WINDOW_SPEC,
    ]
    .iter()
    .any(|s| s.attributes.iter().any(|a| a.name == name))
        || HANDLERS.contains(&name)
}

/// "Get Trusted Type data for attribute": the type and the sink.
fn attribute_data(
    element: (&Option<Namespace>, &str),
    attribute: (&Option<Namespace>, &str),
) -> Option<(&'static str, String)> {
    let (ns, tag) = element;
    let (attribute_ns, name) = attribute;
    let known = matches!(
        ns,
        Some(Namespace::Html | Namespace::Svg | Namespace::MathMl)
    );
    match (ns, tag, attribute_ns, name) {
        (_, _, None, _) if known && is_handler(name) => Some((SCRIPT, format!("Element {name}"))),
        (Some(Namespace::Html), "iframe", None, "srcdoc") => {
            Some((HTML, "HTMLIFrameElement srcdoc".into()))
        }
        (Some(Namespace::Html), "script", None, "src") => {
            Some((SCRIPT_URL, "HTMLScriptElement src".into()))
        }
        (Some(Namespace::Svg), "script", None | Some(Namespace::XLink), "href") => {
            Some((SCRIPT_URL, "SVGScriptElement href".into()))
        }
        _ => None,
    }
}

fn data_for(
    dom: &Dom,
    element: NodeId,
    ns: &Option<Namespace>,
    name: &str,
) -> Option<(&'static str, String)> {
    let e = dom.element(element)?;
    attribute_data((&e.namespace, &e.local_name), (ns, name))
}

/// `N.attributeType(tag, attribute, element namespace, attribute namespace)`.
fn n_attribute_type(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let mut args = Vec::with_capacity(4);
    for i in 0..4 {
        args.push(vm.to_string(&c.arg(i))?.to_rust_string());
    }
    let ns = |s: &str| (!s.is_empty()).then(|| Namespace::from_url(s));
    let data = attribute_data((&ns(&args[2]), &args[0]), (&ns(&args[3]), &args[1]));
    Ok(data.map_or(Value::Null, |(kind, _)| Value::str(kind)))
}

/// Notes that an argument with this text came as a trusted value of type
/// `kind`: the setter of the attribute asks right after
/// ([`attribute_text`]).
pub(crate) fn note_trusted(env: &Env, kind: &'static str, text: &str) {
    env.state.borrow_mut().trusted_argument = Some((kind, text.to_owned()));
}

/// Few attributes are sinks: whether `name`, in any case, looks like one.
pub(crate) fn may_be_sink(name: &str) -> bool {
    let prefix = name.as_bytes().get(..2).unwrap_or_default();
    prefix.eq_ignore_ascii_case(b"on")
        || ["src", "srcdoc", "href"]
            .iter()
            .any(|s| name.eq_ignore_ascii_case(s))
}

/// "Get Trusted Types-compliant attribute value": what the attribute `name`
/// (in namespace `ns`) of `element` gets for `value`, if not that.
pub(crate) fn attribute_text(
    vm: &mut Vm,
    element: NodeId,
    ns: &Option<Namespace>,
    name: &str,
    value: &str,
) -> JsResult<Option<String>> {
    if !may_be_sink(name) {
        return Ok(None);
    }
    let env = env(vm);
    if !crate::csp::settle(&env) {
        return Ok(None);
    }
    let noted = env.state.borrow_mut().trusted_argument.take();
    let (data, document) = {
        let dom = env.dom.borrow();
        (
            data_for(&dom, element, ns, name),
            dom.node_document(element),
        )
    };
    let Some((kind, sink)) = data else {
        return Ok(None);
    };
    let realm = crate::frames::window_realm_for_document(&env, document).unwrap_or(vm.realm);
    if !required(vm, realm)
        || vm.called_by_builtin()
        || noted.is_some_and(|(k, text)| k == kind && text == value)
    {
        return Ok(None);
    }
    compliant(vm, realm, &Value::str(value), kind, &sink).map(Some)
}

// ------------------------------------------------------------ code

/// The part of "EnsureCSPDoesNotBlockStringCompilation" that is about
/// trusted types: whether `source`, which did not come as a trusted value,
/// may be compiled.
pub(crate) fn compilation_refused(
    vm: &mut Vm,
    realm: RealmId,
    source: &str,
    sink: &str,
) -> JsResult<bool> {
    if !required(vm, realm) {
        return Ok(false);
    }
    match compliant(vm, realm, &Value::str(source), SCRIPT, sink) {
        Ok(text) => Ok(text != source),
        Err(Throw::Halt(h)) => Err(Throw::Halt(h)),
        Err(_) => Ok(true),
    }
}

/// The pre-navigation check of `require-trusted-types-for` for a
/// `javascript:` URL that a script or element of `realm` navigates to, which
/// a default policy may change: whether to go on.
pub(crate) fn allow_javascript_url(
    vm: &mut Vm,
    realm: RealmId,
    url: &mut String,
) -> JsResult<bool> {
    if !required(vm, realm) {
        return Ok(true);
    }
    let source = &url["javascript:".len()..];
    let changed = match by_default_policy(vm, realm, &source.into(), SCRIPT, "Location href") {
        Ok(Some(text)) => rustomium_url::Url::parse(&format!("javascript:{text}")).ok(),
        Err(Throw::Halt(h)) => return Err(Throw::Halt(h)),
        Ok(None) | Err(_) => None,
    };
    match changed {
        Some(u) => *url = u.href(),
        None => {
            return Ok(!crate::csp::sink_refused(
                vm,
                realm,
                "Location href",
                source,
            ));
        }
    }
    Ok(true)
}

/// [`oxide_js::vm::Vm::code_like_hook`]: the text of a `TrustedScript`.
pub(crate) fn code_like(vm: &mut Vm, v: &Value) -> Option<oxide_js::vm::JsStr> {
    let (kind, text) = trusted_value(vm, v)?;
    (kind == SCRIPT).then(|| text.as_str().into())
}

// ------------------------------------------------------------ scripts

/// Notes the text the script element `el` got from a trusted source (its
/// "script text" slot).
pub(crate) fn note_script(vm: &Vm, el: NodeId, text: &str) {
    let realm = vm.realm;
    if required(vm, realm) {
        let env = env(vm);
        let texts = &mut env.state.borrow_mut().trusted_scripts;
        texts.insert(el, text.to_owned());
    }
}

/// "Prepare the script text": the text of the script element `el`, which now
/// has the text `text`, or `None` if it must not run.
pub fn script_text(
    vm: &mut Vm,
    el: NodeId,
    text: String,
    parser_inserted: bool,
) -> JsResult<Option<String>> {
    let env = env(vm);
    if !crate::csp::settle(&env) {
        return Ok(Some(text));
    }
    let (document, svg) = {
        let dom = env.dom.borrow();
        let svg = dom
            .element(el)
            .is_some_and(|e| e.namespace == Some(Namespace::Svg));
        (dom.node_document(el), svg)
    };
    let realm = crate::frames::window_realm_for_document(&env, document).unwrap_or(vm.realm);
    let known = {
        let st = env.state.borrow();
        st.trusted_scripts.get(&el).map_or("", String::as_str) == text
    };
    if known || !required(vm, realm) {
        return Ok(Some(text));
    }
    if parser_inserted && !env.state.borrow().changed_scripts.contains(&el) {
        // (It may have a type that does not run yet.)
        let texts = &mut env.state.borrow_mut().trusted_scripts;
        texts.insert(el, text.clone());
        return Ok(Some(text));
    }
    let sink = if svg {
        "SVGScriptElement text"
    } else {
        "HTMLScriptElement text"
    };
    match compliant(vm, realm, &Value::str(&text), SCRIPT, sink) {
        Ok(text) => {
            let texts = &mut env.state.borrow_mut().trusted_scripts;
            texts.insert(el, text.clone());
            Ok(Some(text))
        }
        Err(Throw::Halt(h)) => Err(Throw::Halt(h)),
        Err(_) => Ok(None),
    }
}

/// After a script inserted `nodes`: the script elements they are in no longer
/// have the text the parser gave them.
pub(crate) fn scripts_changed(vm: &Vm, nodes: &[NodeId]) {
    if !required(vm, vm.realm) {
        return;
    }
    let env = env(vm);
    let dom = env.dom.borrow();
    let changed = nodes
        .iter()
        .filter_map(|&n| dom.parent(n))
        .filter(|&p| crate::dom::mutation::is_script(&dom, p));
    env.state.borrow_mut().changed_scripts.extend(changed);
}

/// The scripts below `root`, which was parsed from trusted markup, have the
/// text they came with.
pub(crate) fn note_parsed_scripts(vm: &Vm, root: NodeId) {
    if !required(vm, vm.realm) {
        return;
    }
    let env = env(vm);
    let scripts: Vec<(NodeId, String)> = {
        let dom = env.dom.borrow();
        dom.descendants(root)
            .filter(|&n| crate::dom::mutation::is_script(&dom, n))
            .map(|n| (n, dom.text_content(n).unwrap_or_default()))
            .collect()
    };
    env.state.borrow_mut().trusted_scripts.extend(scripts);
}

/// The cloning steps of the script elements in the tree `copy`, cloned from
/// `source`: whether they ran. (That their text is from a trusted source is
/// not copied.)
pub(crate) fn scripts_cloned(vm: &Vm, source: NodeId, copy: NodeId) {
    let env = env(vm);
    let scripts: Vec<(NodeId, NodeId)> = {
        let dom = env.dom.borrow();
        dom.descendants(source)
            .zip(dom.descendants(copy))
            .filter(|&(n, _)| crate::dom::mutation::is_script(&dom, n))
            .collect()
    };
    if scripts.is_empty() {
        return;
    }
    let mut st = env.state.borrow_mut();
    for (from, to) in scripts {
        if st.started_scripts.contains(&from) {
            st.started_scripts.insert(to);
        }
    }
}
