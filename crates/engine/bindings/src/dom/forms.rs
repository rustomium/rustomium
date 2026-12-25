//! Form controls (HTML §4.10): `HTMLInputElement`, `HTMLTextAreaElement`,
//! `HTMLSelectElement`, `HTMLOptionElement`, `HTMLOptionsCollection`,
//! `HTMLButtonElement`, `HTMLFormElement`, `HTMLFormControlsCollection`,
//! `HTMLLabelElement`, `HTMLFieldSetElement`, constraint validation,
//! activation behaviour and form submission. The semantics live in
//! `rustomium-forms`; the state is the DOM's (`rustomium_dom::forms`), so
//! scripts, rendering and user input see the same values.
//!
//! `ValidityState` and `FormData` are defined by the forms prelude
//! (`forms.js`) on top of the natives installed here.

use rustomium_dom::forms::{SelectionDirection, TextSelection};
use rustomium_dom::{Dom, NodeId};
use rustomium_forms::number::StepInfo;
use rustomium_forms::types::{self as ftypes, ControlKind, InputType, ValueMode};
use rustomium_forms::{owner, submit, validity, value};

use crate::Imp;
use crate::dom::collections::{self, CollectionKind, ListKind};
use crate::dom::node::{with_dom, with_dom_mut};
use crate::generated as g;
use crate::generated::{HTMLElementMethods, NodeMethods};
use crate::rt::{self, JsResult, ObjRef, Value, Vm};

/// The live form collections (see [`CollectionKind::Forms`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormCollection {
    /// `form.elements`.
    Elements(NodeId),
    /// `fieldset.elements`.
    FieldsetElements(NodeId),
    /// `select.options`.
    Options(NodeId),
    /// `select.selectedOptions`.
    SelectedOptions(NodeId),
}

impl FormCollection {
    /// The node the collection is rooted at.
    pub fn root(&self) -> NodeId {
        match *self {
            FormCollection::Elements(n)
            | FormCollection::FieldsetElements(n)
            | FormCollection::Options(n)
            | FormCollection::SelectedOptions(n) => n,
        }
    }

    /// The current items.
    pub fn items(&self, dom: &Dom) -> Vec<NodeId> {
        if !dom.contains(self.root()) {
            return Vec::new();
        }
        match *self {
            FormCollection::Elements(f) => owner::form_elements(dom, f),
            FormCollection::FieldsetElements(fs) => dom
                .descendants(fs)
                .skip(1)
                .filter(|&n| {
                    ftypes::is_listed(dom, n)
                        && !matches!(
                            ftypes::control_kind(dom, n),
                            Some(ControlKind::Input(InputType::Image))
                        )
                })
                .collect(),
            FormCollection::Options(s) => value::options(dom, s),
            FormCollection::SelectedOptions(s) => value::selected_options(dom, s),
        }
    }
}

fn dom_r<R>(vm: &Vm, f: impl FnOnce(&Dom) -> R) -> R {
    with_dom(vm, f)
}

fn dom_w<R>(vm: &Vm, f: impl FnOnce(&mut Dom) -> R) -> R {
    with_dom_mut(vm, f)
}

fn kind(vm: &Vm, el: NodeId) -> Option<ControlKind> {
    dom_r(vm, |d| ftypes::control_kind(d, el))
}

fn input_type(vm: &Vm, el: NodeId) -> InputType {
    dom_r(vm, |d| ftypes::input_type(d, el))
}

fn form_of(vm: &Vm, el: NodeId) -> Option<NodeId> {
    dom_r(vm, |d| owner::form_owner(d, el))
}

pub(crate) fn labels_of(vm: &mut Vm, el: NodeId) -> ObjRef {
    let l = dom_r(vm, |d| owner::labels(d, el));
    collections::new_node_list(vm, ListKind::Static(l))
}

fn document_urls(vm: &Vm, el: NodeId) -> Option<(rustomium_url::Url, rustomium_url::Url)> {
    let doc = dom_r(vm, |d| d.node_document(el));
    let base = crate::dom::document::document_base_url(vm, doc);
    let url = crate::state::env(vm).url.borrow().clone();
    Some((
        rustomium_url::Url::parse(&base).ok()?,
        rustomium_url::Url::parse(&url).ok()?,
    ))
}

/// The submitter-overridable URL attributes (`formAction`, `action`).
fn action_attr(vm: &mut Vm, el: NodeId, attr: &str) -> String {
    match rt::reflect::get_attr(vm, el, attr).filter(|v| !v.trim().is_empty()) {
        Some(v) => crate::dom::html::resolve_url(vm, el, &v),
        None => crate::state::env(vm).url.borrow().clone(),
    }
}

fn enumerated(v: Option<String>, allowed: &[&str], default: &str) -> String {
    match v.map(|s| s.to_ascii_lowercase()) {
        Some(s) if allowed.contains(&s.as_str()) => s,
        _ => default.to_owned(),
    }
}

/// Autofill field names (HTML §4.10.18.7.1), without and with a contact
/// part (`home`, `work`, `mobile`, `fax`, `pager`).
const AUTOFILL_FIELDS: &[&str] = &[
    "name",
    "honorific-prefix",
    "given-name",
    "additional-name",
    "family-name",
    "honorific-suffix",
    "nickname",
    "username",
    "new-password",
    "current-password",
    "one-time-code",
    "organization-title",
    "organization",
    "street-address",
    "address-line1",
    "address-line2",
    "address-line3",
    "address-level4",
    "address-level3",
    "address-level2",
    "address-level1",
    "country",
    "country-name",
    "postal-code",
    "cc-name",
    "cc-given-name",
    "cc-additional-name",
    "cc-family-name",
    "cc-number",
    "cc-exp",
    "cc-exp-month",
    "cc-exp-year",
    "cc-csc",
    "cc-type",
    "transaction-currency",
    "transaction-amount",
    "language",
    "bday",
    "bday-day",
    "bday-month",
    "bday-year",
    "sex",
    "url",
    "photo",
];
const AUTOFILL_CONTACT_FIELDS: &[&str] = &[
    "tel",
    "tel-country-code",
    "tel-national",
    "tel-area-code",
    "tel-local",
    "tel-local-prefix",
    "tel-local-suffix",
    "tel-extension",
    "email",
    "impp",
];

/// The IDL-exposed autofill value of an `input`, `select` or `textarea`
/// (`autocomplete` getter): the normalized tokens of a valid `autocomplete`
/// attribute, else "". `anchor_mantle` is true for an `input` in the Hidden
/// state (it wears the autofill anchor mantle), where "on" and "off" are not
/// valid values.
///
/// <https://html.spec.whatwg.org/multipage/form-control-infrastructure.html#autofill-processing-model>
fn autofill_idl_value(v: Option<String>, anchor_mantle: bool) -> String {
    let Some(v) = v else {
        return String::new();
    };
    let mut tokens: Vec<String> = v
        .split_ascii_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();
    if tokens.is_empty() || tokens.len() > 6 {
        return String::new();
    }
    if tokens.len() == 1 && (tokens[0] == "on" || tokens[0] == "off") {
        return if anchor_mantle {
            String::new()
        } else {
            tokens.remove(0)
        };
    }
    if tokens.len() == 1 && tokens[0] == "webauthn" {
        return tokens.remove(0);
    }
    let mut rest = tokens.as_slice();
    let mut webauthn = false;
    if rest.last().is_some_and(|t| t == "webauthn") {
        webauthn = true;
        rest = &rest[..rest.len() - 1];
    }
    let Some((field, mut rest)) = rest.split_last() else {
        return String::new();
    };
    let contact_field = AUTOFILL_CONTACT_FIELDS.contains(&field.as_str());
    if !contact_field && !AUTOFILL_FIELDS.contains(&field.as_str()) {
        return String::new();
    }
    let mut out = Vec::new();
    if contact_field
        && let Some((c, r)) = rest.split_last()
        && ["home", "work", "mobile", "fax", "pager"].contains(&c.as_str())
    {
        out.push(c.clone());
        rest = r;
    }
    if let Some((m, r)) = rest.split_last()
        && (m == "shipping" || m == "billing")
    {
        out.push(m.clone());
        rest = r;
    }
    if let Some((sec, r)) = rest.split_last()
        && sec.starts_with("section-")
    {
        out.push(sec.clone());
        rest = r;
    }
    if !rest.is_empty() {
        return String::new();
    }
    out.reverse();
    out.push(field.clone());
    if webauthn {
        out.push("webauthn".into());
    }
    out.join(" ")
}

// ------------------------------------------------------------ selection APIs

fn selection_applies(vm: &Vm, el: NodeId) -> bool {
    match kind(vm, el) {
        Some(ControlKind::Input(t)) => t.has_selection_api(),
        Some(ControlKind::TextArea) => true,
        _ => false,
    }
}

fn get_selection(vm: &Vm, el: NodeId) -> (u32, u32, &'static str) {
    dom_r(vm, |d| {
        let v = value::raw_value(d, el);
        let s = value::selection(d, el);
        let dir = match s.direction {
            SelectionDirection::Backward => "backward",
            SelectionDirection::Forward => "forward",
            SelectionDirection::None => "none",
        };
        (
            value::utf16_offset(&v, s.start) as u32,
            value::utf16_offset(&v, s.end) as u32,
            dir,
        )
    })
}

fn set_selection_range(vm: &mut Vm, el: NodeId, start: u32, end: u32, dir: Option<&str>) {
    dom_w(vm, |d| {
        let v = value::raw_value(d, el);
        let mut a = value::byte_offset(&v, start as usize);
        let b = value::byte_offset(&v, end as usize);
        if a > b {
            a = b;
        }
        let direction = match dir {
            Some("forward") => SelectionDirection::Forward,
            Some("backward") => SelectionDirection::Backward,
            _ => SelectionDirection::None,
        };
        value::set_selection(
            d,
            el,
            TextSelection {
                start: a,
                end: b,
                direction,
            },
        );
    });
}

fn invalid_state(vm: &mut Vm, what: &str) -> rt::Throw {
    rt::dom_exception(vm, "InvalidStateError", what)
}

fn select_all(vm: &mut Vm, el: NodeId) {
    dom_w(vm, |d| {
        let len = value::raw_value(d, el).len();
        value::set_selection(
            d,
            el,
            TextSelection {
                start: 0,
                end: len,
                direction: SelectionDirection::None,
            },
        );
    });
}

fn set_range_text(vm: &mut Vm, el: NodeId, replacement: &str) -> JsResult<()> {
    if !selection_applies(vm, el) {
        return Err(invalid_state(
            vm,
            "setRangeText does not apply to this element",
        ));
    }
    dom_w(vm, |d| {
        let v = value::raw_value(d, el);
        let s = value::selection(d, el);
        let mut nv = v.clone();
        nv.replace_range(s.start..s.end, replacement);
        let sel = TextSelection {
            start: s.start,
            end: s.start + replacement.len(),
            direction: SelectionDirection::None,
        };
        let st = d.control_state_mut(el);
        st.value = Some(nv);
        st.selection = Some(sel);
    });
    Ok(())
}

// ------------------------------------------------------------ validation

fn will_validate(vm: &Vm, el: NodeId) -> bool {
    dom_r(vm, |d| owner::will_validate(d, el))
}

fn validation_message(vm: &Vm, el: NodeId) -> String {
    dom_r(vm, |d| validity::validation_message(d, el))
}

/// `checkValidity()`: fires `invalid` at an invalid candidate.
pub fn check_validity(vm: &mut Vm, el: NodeId) -> JsResult<bool> {
    let valid = dom_r(vm, |d| validity::is_valid(d, el));
    if !valid {
        let w = rt::wrap_node(vm, el);
        crate::dom::events::fire_event(vm, w, "invalid", false, true)?;
    }
    Ok(valid)
}

/// `reportValidity()`: like `checkValidity()`, and an uncanceled `invalid`
/// event shows the message to the user.
pub fn report_validity(vm: &mut Vm, el: NodeId) -> JsResult<bool> {
    let valid = dom_r(vm, |d| validity::is_valid(d, el));
    if !valid {
        let w = rt::wrap_node(vm, el);
        let shown = crate::dom::events::fire_event(vm, w, "invalid", false, true)?;
        if shown {
            report_to_user(vm, el)?;
        }
    }
    Ok(valid)
}

fn report_to_user(vm: &mut Vm, el: NodeId) -> JsResult<()> {
    let w = crate::wrap(vm, el);
    crate::view::call_hook(vm, "focusAt", &[w])?;
    let msg = validation_message(vm, el);
    if let Some(h) = crate::view::host_of(vm) {
        // (A form-associated custom element can name another one.)
        let at = dom_r(vm, |d| {
            let anchor = d.form_associated(el)?.anchor?;
            (d.contains(anchor) && d.is_connected(anchor)).then_some(anchor)
        });
        h.report_validity(at.unwrap_or(el), &msg);
    }
    Ok(())
}

fn set_custom_validity(vm: &mut Vm, el: NodeId, msg: &str) {
    dom_w(vm, |d| validity::set_custom_validity(d, el, msg));
}

// ------------------------------------------------------------ submission

/// Interactive validation (`invalid` events) and the `submit` event of a
/// submission; `true` if the submission goes on.
fn fire_submission_events(vm: &mut Vm, form: NodeId, submitter: Option<NodeId>) -> JsResult<bool> {
    let novalidate = dom_r(vm, |d| submit::no_validate(d, form, submitter));
    if !novalidate {
        let invalid = dom_r(vm, |d| validity::invalid_controls(d, form));
        if !invalid.is_empty() {
            let mut report = None;
            for &el in &invalid {
                let w = rt::wrap_node(vm, el);
                let shown = crate::dom::events::fire_event(vm, w, "invalid", false, true)?;
                if shown && report.is_none() {
                    report = Some(el);
                }
            }
            if let Some(el) = report {
                report_to_user(vm, el)?;
            }
            return Ok(false);
        }
    }
    let w = rt::wrap_node(vm, form);
    let submitter_value = match submitter {
        Some(s) => crate::wrap(vm, s),
        None => Value::Null,
    };
    // A `SubmitEvent` (forms.js); a plain event if the hook is missing.
    let go = match crate::view::call_hook(
        vm,
        "fireSubmit",
        &[Value::Object(w), submitter_value.clone()],
    )? {
        Some(v) => v.to_boolean(),
        None => {
            let e = crate::dom::events::new_trusted_event(vm, "submit", true, true);
            rt::define_data(vm, e, "submitter", submitter_value);
            crate::dom::events::dispatch(vm, w, e)?
        }
    };
    Ok(go && dom_r(vm, |d| d.is_connected(form)))
}

/// The form submission algorithm (HTML §4.10.21.3). `from_submit` is set
/// for `form.submit()` (no validation, no `submit` event).
pub fn submit_form(
    vm: &mut Vm,
    form: NodeId,
    submitter: Option<NodeId>,
    from_submit: bool,
) -> JsResult<()> {
    if !dom_r(vm, |d| d.is_connected(form)) {
        return Ok(());
    }
    if !from_submit {
        // The form's "firing submission events" flag: a submission started
        // from one of these events' listeners does nothing (otherwise, e.g.,
        // an `invalid` listener that clicks a submit button recurses until
        // the stack overflows).
        let env = crate::state::env(vm);
        if !env.state.borrow_mut().firing_submission_events.insert(form) {
            return Ok(());
        }
        let go = fire_submission_events(vm, form, submitter);
        env.state
            .borrow_mut()
            .firing_submission_events
            .remove(&form);
        if !go? {
            return Ok(());
        }
    }
    // method=dialog closes the form's dialog with the submitter's value.
    if dom_r(vm, |d| submit::form_method(d, form, submitter)) == submit::Method::Dialog {
        let dialog = dom_r(vm, |d| {
            d.ancestors(form).find(|&a| d.is_html_element(a, "dialog"))
        });
        if let Some(dlg) = dialog {
            let result = submitter
                .and_then(|s| dom_r(vm, |d| d.get_attribute(s, "value").map(str::to_owned)));
            let w = crate::wrap(vm, dlg);
            let r = match result {
                Some(v) => Value::String(oxide_js::vm::JsStr::from(v.as_str())),
                None => Value::Null,
            };
            crate::view::call_hook(vm, "closeDialogFromForm", &[w, r])?;
        }
        return Ok(());
    }
    let Some((base, url)) = document_urls(vm, form) else {
        return Ok(());
    };
    // The entry list in the form's encoding, after the `formdata` event
    // (forms.js); `None` when the form is already constructing one.
    let charset = dom_r(vm, |d| submit::form_encoding(d, form).name());
    let entries = match submission_entries(vm, form, submitter, charset)? {
        Some(entries) => entries,
        None => return Ok(()),
    };
    if !dom_r(vm, |d| d.is_connected(form)) {
        return Ok(());
    }
    let plan = dom_r(vm, |d| {
        submit::plan_with(d, form, submitter, &base, &url, &entries)
    });
    let Some(plan) = plan else {
        return Ok(());
    };
    navigate_to(vm, form, submitter.unwrap_or(form), plan);
    Ok(())
}

/// The entry list of a submission of `form` (see [`submit_form`]).
fn submission_entries(
    vm: &mut Vm,
    form: NodeId,
    submitter: Option<NodeId>,
    charset: &str,
) -> JsResult<Option<Vec<submit::Entry>>> {
    let w = crate::wrap(vm, form);
    let s = match submitter {
        Some(s) => crate::wrap(vm, s),
        None => Value::Null,
    };
    let list = match crate::view::call_hook(vm, "submissionEntries", &[w, s, Value::str(charset)])?
    {
        Some(Value::Object(list)) => list,
        Some(_) => return Ok(None),
        None => {
            return Ok(Some(dom_r(vm, |d| {
                submit::entry_list_with_charset(d, form, submitter, charset)
            })));
        }
    };
    Ok(Some(read_entries(vm, list)?))
}

/// The entries of the flat array `list` (`[name, value, …]`, files as
/// `[filename, type, ArrayBuffer]`).
fn read_entries(vm: &mut Vm, list: ObjRef) -> JsResult<Vec<submit::Entry>> {
    use oxide_js::vm::PropertyKey;
    let this = Value::Object(list);
    let len = vm.get(list, &PropertyKey::from_static("length"), &this)?;
    let len = vm.to_number(&len)? as usize;
    let mut entries = Vec::with_capacity(len / 2);
    for i in (0..len.saturating_sub(1)).step_by(2) {
        let n = vm.get(list, &PropertyKey::from(i as u32), &this)?;
        let name = vm.to_string(&n)?.to_rust_string();
        let v = vm.get(list, &PropertyKey::from((i + 1) as u32), &this)?;
        let entry = match v {
            // A file: `[filename, type, ArrayBuffer]`.
            Value::Object(rec) => {
                let rv = Value::Object(rec);
                let f = vm.get(rec, &PropertyKey::from(0u32), &rv)?;
                let t = vm.get(rec, &PropertyKey::from(1u32), &rv)?;
                let b = vm.get(rec, &PropertyKey::from(2u32), &rv)?;
                let filename = vm.to_string(&f)?.to_rust_string();
                let mime = vm.to_string(&t)?.to_rust_string();
                let data: Vec<u8> = match &b {
                    Value::Object(o) => match &vm.obj_for_kind(*o).kind {
                        oxide_js::vm::object::ObjectKind::ArrayBuffer(buf) => {
                            buf.bytes.get().map(<[u8]>::to_vec).unwrap_or_default()
                        }
                        _ => Vec::new(),
                    },
                    _ => Vec::new(),
                };
                submit::Entry::file(&name, &filename, &mime, data.into())
            }
            v => {
                let value = vm.to_string(&v)?.to_rust_string();
                submit::Entry::new(&name, &value)
            }
        };
        entries.push(entry);
    }
    Ok(entries)
}

/// The frame a form submission navigates (its `target` names a frame, or
/// the form is in a frame's document and targets `_self`), if any.
pub(crate) fn target_frame(vm: &Vm, form: NodeId, target: &str) -> Option<NodeId> {
    let env = crate::state::env(vm);
    let t = target.trim();
    match t.to_ascii_lowercase().as_str() {
        "_blank" | "_top" => None,
        "" | "_self" => {
            let doc = env.dom.borrow().node_document(form);
            crate::frames::window_for_document(&env, doc)?.frame
        }
        "_parent" => {
            let doc = env.dom.borrow().node_document(form);
            let w = crate::frames::window_for_document(&env, doc)?;
            crate::frames::window_for_global(&env, w.parent?)?.frame
        }
        _ => {
            let top = env.windows.borrow().first()?.global;
            crate::frames::find_named_frame(&env, top, t)
        }
    }
}

/// `source`: the submitter, or the form (the `navigate` event's
/// `sourceElement`).
fn navigate_to(vm: &mut Vm, form: NodeId, source: NodeId, mut plan: submit::Submission) {
    if plan.method != submit::Method::Dialog && crate::csp::form(vm, form, &mut plan.url) {
        return;
    }
    if plan.method != submit::Method::Dialog
        && let Some(frame) = target_frame(vm, form, &plan.target)
    {
        if plan.method == submit::Method::Post {
            // Frame loads carry no request body yet: the frame shows an
            // empty document at the action URL instead of sending a GET.
            crate::dom::window::console_message(
                vm,
                "warn",
                "POST form submissions into frames are not supported yet",
            );
            crate::frames::show_error_document(vm, frame, &plan.url);
        } else {
            let p = crate::navigation::NavParams {
                source: "form",
                source_element: Some(source),
                ..Default::default()
            };
            crate::frames::navigate_frame_with(vm, frame, &plan.url, &p);
        }
        return;
    }
    let blank = plan.target.eq_ignore_ascii_case("_blank");
    match (plan.method, plan.body) {
        (submit::Method::Post, Some(body)) => {
            let p = crate::navigation::NavParams {
                source: "form",
                source_element: Some(source),
                post: true,
                ..Default::default()
            };
            let realm = crate::state::env(vm)
                .windows
                .borrow()
                .first()
                .map(|w| w.realm);
            if let Some(realm) = realm
                && !crate::navigation::nav_hook(vm, realm, &plan.url, &p)
            {
                return;
            }
            if let Some(h) = crate::view::host_of(vm) {
                if let Some(csp) = crate::csp::form_guard(vm, form) {
                    let url = plan.url.clone();
                    h.navigate(crate::view::NavigationRequest::Guard { url, csp });
                }
                h.navigate(crate::view::NavigationRequest::Post {
                    url: plan.url,
                    body,
                    content_type: plan.content_type.unwrap_or_default(),
                });
            }
        }
        _ if blank => {
            crate::view::open_window(vm, &plan.url);
        }
        _ => {
            let p = crate::navigation::NavParams {
                source: "form",
                source_element: Some(source),
                csp: crate::csp::form_guard(vm, form),
                ..Default::default()
            };
            crate::view::navigate_with(vm, &plan.url, &p);
        }
    }
}

/// The reset algorithm of a form: fires `reset` and, unless canceled,
/// resets every control.
pub fn reset_form(vm: &mut Vm, form: NodeId) -> JsResult<()> {
    let w = rt::wrap_node(vm, form);
    if crate::dom::events::fire_event(vm, w, "reset", true, true)? {
        dom_w(vm, |d| value::reset_form(d, form));
        for el in dom_r(vm, |d| owner::listed_elements(d, form)) {
            crate::dom::custom_elements::form_reset(vm, el);
        }
    }
    Ok(())
}

/// Implicit submission (Enter in a field of `form`): clicks the default
/// button if there is one, else submits the form if it has at most one
/// field blocking implicit submission.
pub fn implicit_submission(vm: &mut Vm, form: NodeId) -> JsResult<()> {
    let (default, blocking) = dom_r(vm, |d| {
        let default = owner::default_button(d, form);
        let blocking = owner::listed_elements(d, form)
            .into_iter()
            .filter(|&e| {
                matches!(ftypes::control_kind(d, e), Some(ControlKind::Input(t)) if t.blocks_implicit_submission())
            })
            .count();
        (default, blocking)
    });
    match default {
        Some(b) => {
            if !dom_r(vm, |d| owner::is_disabled(d, b)) {
                <Imp as HTMLElementMethods>::click(vm, b)?;
            }
        }
        None if blocking <= 1 => submit_form(vm, form, None, false)?,
        None => {}
    }
    Ok(())
}

// ------------------------------------------------------------ input

fn input_value(vm: &Vm, el: NodeId) -> String {
    dom_r(vm, |d| value::value(d, el))
}

fn value_as_number(vm: &Vm, el: NodeId) -> f64 {
    dom_r(vm, |d| value::value_as_number(d, el)).unwrap_or(f64::NAN)
}

fn has_number(t: InputType) -> bool {
    t.is_numeric() || rustomium_forms::datetime::is_datetime(t)
}

fn step(vm: &mut Vm, el: NodeId, n: f64) -> JsResult<()> {
    let t = input_type(vm, el);
    if !has_number(t) {
        return Err(invalid_state(
            vm,
            "stepUp/stepDown do not apply to this type",
        ));
    }
    let info: StepInfo = dom_r(vm, |d| value::step_info(d, el));
    if info.step.is_none() {
        return Err(invalid_state(vm, "the step is \"any\""));
    }
    let cur = dom_r(vm, |d| value::value_as_number(d, el));
    if let Some(v) = info.step_by(cur, n)
        && let Some(s) = value::number_to_value(t, v)
    {
        dom_w(vm, |d| {
            value::set_value(d, el, &s);
        });
    }
    Ok(())
}

impl g::HTMLInputElementMethods for Imp {
    fn autocomplete(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        let anchor_mantle = input_type(vm, this) == InputType::Hidden;
        Ok(autofill_idl_value(
            rt::reflect::get_attr(vm, this, "autocomplete"),
            anchor_mantle,
        ))
    }
    fn color_space(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(rt::reflect::get_enumerated(
            vm,
            this,
            "colorspace",
            &["limited-srgb", "display-p3"],
            "limited-srgb",
            "limited-srgb",
        ))
    }
    fn set_color_space(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "colorspace", &v)
    }
    fn type_(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(input_type(vm, this).as_str().to_owned())
    }
    fn set_type(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        crate::dom::attrs::set_attribute_value(vm, this, "type", &value);
        Ok(())
    }
    fn value_(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(input_value(vm, this))
    }
    fn set_value(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        let t = input_type(vm, this);
        if t.value_mode() == ValueMode::Default || t.value_mode() == ValueMode::DefaultOn {
            crate::dom::attrs::set_attribute_value(vm, this, "value", &v);
            return Ok(());
        }
        if !dom_w(vm, |d| value::set_value(d, this, &v)) {
            return Err(invalid_state(
                vm,
                "a file input's value can only be cleared",
            ));
        }
        Ok(())
    }
    fn checked(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(dom_r(vm, |d| value::checked(d, this)))
    }
    fn set_checked(vm: &mut Vm, this: NodeId, v: bool) -> JsResult<()> {
        dom_w(vm, |d| value::set_checked(d, this, v));
        Ok(())
    }
    fn indeterminate(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(dom_r(vm, |d| value::indeterminate(d, this)))
    }
    fn set_indeterminate(vm: &mut Vm, this: NodeId, v: bool) -> JsResult<()> {
        dom_w(vm, |d| d.control_state_mut(this).indeterminate = v);
        Ok(())
    }
    fn form(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(form_of(vm, this))
    }
    fn form_action(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(action_attr(vm, this, "formaction"))
    }
    fn form_enctype(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        let v = rt::reflect::get_attr(vm, this, "formenctype");
        Ok(if v.is_none() {
            String::new()
        } else {
            enumerated(
                v,
                &[
                    "application/x-www-form-urlencoded",
                    "multipart/form-data",
                    "text/plain",
                ],
                "application/x-www-form-urlencoded",
            )
        })
    }
    fn set_form_enctype(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "formenctype", &v)
    }
    fn form_method(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        let v = rt::reflect::get_attr(vm, this, "formmethod");
        Ok(if v.is_none() {
            String::new()
        } else {
            enumerated(v, &["get", "post", "dialog"], "get")
        })
    }
    fn set_form_method(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "formmethod", &v)
    }
    fn size(vm: &mut Vm, this: NodeId) -> JsResult<u32> {
        let v = rt::reflect::get_unsigned_long(vm, this, "size", 20);
        Ok(if v == 0 { 20 } else { v })
    }
    fn set_size(vm: &mut Vm, this: NodeId, v: u32) -> JsResult<()> {
        if v == 0 {
            return Err(rt::dom_exception(
                vm,
                "IndexSizeError",
                "size must be positive",
            ));
        }
        rt::reflect::set_unsigned_long(vm, this, "size", v)
    }
    fn value_as_number(vm: &mut Vm, this: NodeId) -> JsResult<f64> {
        Ok(value_as_number(vm, this))
    }
    fn set_value_as_number(vm: &mut Vm, this: NodeId, v: f64) -> JsResult<()> {
        if v.is_infinite() {
            return Err(rt::type_error(vm, "the value must be finite"));
        }
        let t = input_type(vm, this);
        if !has_number(t) {
            return Err(invalid_state(
                vm,
                "valueAsNumber does not apply to this type",
            ));
        }
        let s = if v.is_nan() {
            String::new()
        } else {
            value::number_to_value(t, v).unwrap_or_default()
        };
        dom_w(vm, |d| value::set_value(d, this, &s));
        Ok(())
    }
    fn value_as_date(_vm: &mut Vm, _this: NodeId) -> JsResult<Option<ObjRef>> {
        Ok(None)
    }
    fn will_validate(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(will_validate(vm, this))
    }
    fn validation_message(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(validation_message(vm, this))
    }
    fn labels(vm: &mut Vm, this: NodeId) -> JsResult<Option<ObjRef>> {
        if input_type(vm, this) == InputType::Hidden {
            return Ok(None);
        }
        Ok(Some(labels_of(vm, this)))
    }
    fn list(_vm: &mut Vm, _this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(None)
    }
    fn selection_start(vm: &mut Vm, this: NodeId) -> JsResult<Option<u32>> {
        Ok(selection_applies(vm, this).then(|| get_selection(vm, this).0))
    }
    fn set_selection_start(vm: &mut Vm, this: NodeId, v: Option<u32>) -> JsResult<()> {
        if !selection_applies(vm, this) {
            return Err(invalid_state(vm, "selection does not apply to this type"));
        }
        let (_, end, dir) = get_selection(vm, this);
        let start = v.unwrap_or(0);
        set_selection_range(vm, this, start, end.max(start), Some(dir));
        Ok(())
    }
    fn selection_end(vm: &mut Vm, this: NodeId) -> JsResult<Option<u32>> {
        Ok(selection_applies(vm, this).then(|| get_selection(vm, this).1))
    }
    fn set_selection_end(vm: &mut Vm, this: NodeId, v: Option<u32>) -> JsResult<()> {
        if !selection_applies(vm, this) {
            return Err(invalid_state(vm, "selection does not apply to this type"));
        }
        let (start, _, dir) = get_selection(vm, this);
        set_selection_range(vm, this, start, v.unwrap_or(0), Some(dir));
        Ok(())
    }
    fn selection_direction(vm: &mut Vm, this: NodeId) -> JsResult<Option<String>> {
        Ok(selection_applies(vm, this).then(|| get_selection(vm, this).2.to_owned()))
    }
    fn set_selection_direction(vm: &mut Vm, this: NodeId, v: Option<String>) -> JsResult<()> {
        if !selection_applies(vm, this) {
            return Err(invalid_state(vm, "selection does not apply to this type"));
        }
        let (start, end, _) = get_selection(vm, this);
        set_selection_range(vm, this, start, end, v.as_deref());
        Ok(())
    }
    fn step_up(vm: &mut Vm, this: NodeId, n: i32) -> JsResult<()> {
        step(vm, this, f64::from(n))
    }
    fn step_down(vm: &mut Vm, this: NodeId, n: i32) -> JsResult<()> {
        step(vm, this, -f64::from(n))
    }
    fn check_validity(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        check_validity(vm, this)
    }
    fn report_validity(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        report_validity(vm, this)
    }
    fn set_custom_validity(vm: &mut Vm, this: NodeId, error: String) -> JsResult<()> {
        set_custom_validity(vm, this, &error);
        Ok(())
    }
    fn select(vm: &mut Vm, this: NodeId) -> JsResult<()> {
        if selection_applies(vm, this) || input_type(vm, this).is_text_field() {
            select_all(vm, this);
        }
        Ok(())
    }
    fn set_range_text(vm: &mut Vm, this: NodeId, replacement: String) -> JsResult<()> {
        set_range_text(vm, this, &replacement)
    }
    fn set_selection_range(
        vm: &mut Vm,
        this: NodeId,
        start: u32,
        end: u32,
        direction: Option<String>,
    ) -> JsResult<()> {
        if !selection_applies(vm, this) {
            return Err(invalid_state(vm, "selection does not apply to this type"));
        }
        set_selection_range(vm, this, start, end, direction.as_deref());
        Ok(())
    }
}

// ------------------------------------------------------------ textarea

impl g::HTMLTextAreaElementMethods for Imp {
    fn autocomplete(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(autofill_idl_value(
            rt::reflect::get_attr(vm, this, "autocomplete"),
            false,
        ))
    }
    fn type_(_vm: &mut Vm, _this: NodeId) -> JsResult<String> {
        Ok("textarea".into())
    }
    fn value_(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(input_value(vm, this))
    }
    fn set_value(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        dom_w(vm, |d| value::set_value(d, this, &v));
        Ok(())
    }
    fn default_value(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(dom_r(vm, |d| value::child_text_content(d, this)))
    }
    fn set_default_value(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        <Imp as NodeMethods>::set_text_content(vm, this, Some(v))
    }
    fn text_length(vm: &mut Vm, this: NodeId) -> JsResult<u32> {
        Ok(input_value(vm, this).encode_utf16().count() as u32)
    }
    fn form(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(form_of(vm, this))
    }
    fn will_validate(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(will_validate(vm, this))
    }
    fn validation_message(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(validation_message(vm, this))
    }
    fn labels(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        Ok(labels_of(vm, this))
    }
    fn selection_start(vm: &mut Vm, this: NodeId) -> JsResult<u32> {
        Ok(get_selection(vm, this).0)
    }
    fn set_selection_start(vm: &mut Vm, this: NodeId, v: u32) -> JsResult<()> {
        let (_, end, dir) = get_selection(vm, this);
        set_selection_range(vm, this, v, end.max(v), Some(dir));
        Ok(())
    }
    fn selection_end(vm: &mut Vm, this: NodeId) -> JsResult<u32> {
        Ok(get_selection(vm, this).1)
    }
    fn set_selection_end(vm: &mut Vm, this: NodeId, v: u32) -> JsResult<()> {
        let (start, _, dir) = get_selection(vm, this);
        set_selection_range(vm, this, start, v, Some(dir));
        Ok(())
    }
    fn selection_direction(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(get_selection(vm, this).2.to_owned())
    }
    fn set_selection_direction(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        let (start, end, _) = get_selection(vm, this);
        set_selection_range(vm, this, start, end, Some(&v));
        Ok(())
    }
    fn check_validity(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        check_validity(vm, this)
    }
    fn report_validity(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        report_validity(vm, this)
    }
    fn set_custom_validity(vm: &mut Vm, this: NodeId, error: String) -> JsResult<()> {
        set_custom_validity(vm, this, &error);
        Ok(())
    }
    fn select(vm: &mut Vm, this: NodeId) -> JsResult<()> {
        select_all(vm, this);
        Ok(())
    }
    fn set_range_text(vm: &mut Vm, this: NodeId, replacement: String) -> JsResult<()> {
        set_range_text(vm, this, &replacement)
    }
    fn set_selection_range(
        vm: &mut Vm,
        this: NodeId,
        start: u32,
        end: u32,
        direction: Option<String>,
    ) -> JsResult<()> {
        set_selection_range(vm, this, start, end, direction.as_deref());
        Ok(())
    }
}

// ------------------------------------------------------------ button

impl g::HTMLButtonElementMethods for Imp {
    fn type_(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(dom_r(vm, |d| ftypes::button_type(d, this))
            .as_str()
            .to_owned())
    }
    fn set_type(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        crate::dom::attrs::set_attribute_value(vm, this, "type", &v);
        Ok(())
    }
    fn form(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(form_of(vm, this))
    }
    fn form_action(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(action_attr(vm, this, "formaction"))
    }
    fn form_enctype(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        let v = rt::reflect::get_attr(vm, this, "formenctype");
        Ok(if v.is_none() {
            String::new()
        } else {
            enumerated(
                v,
                &[
                    "application/x-www-form-urlencoded",
                    "multipart/form-data",
                    "text/plain",
                ],
                "application/x-www-form-urlencoded",
            )
        })
    }
    fn set_form_enctype(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "formenctype", &v)
    }
    fn form_method(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        let v = rt::reflect::get_attr(vm, this, "formmethod");
        Ok(if v.is_none() {
            String::new()
        } else {
            enumerated(v, &["get", "post", "dialog"], "get")
        })
    }
    fn set_form_method(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "formmethod", &v)
    }
    fn will_validate(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(will_validate(vm, this))
    }
    fn validation_message(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(validation_message(vm, this))
    }
    fn labels(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        Ok(labels_of(vm, this))
    }
    fn check_validity(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        check_validity(vm, this)
    }
    fn report_validity(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        report_validity(vm, this)
    }
    fn set_custom_validity(vm: &mut Vm, this: NodeId, error: String) -> JsResult<()> {
        set_custom_validity(vm, this, &error);
        Ok(())
    }
}

// ------------------------------------------------------------ select / option

/// A collection object cached on the element's wrapper (`[SameObject]`).
fn same_object(
    vm: &mut Vm,
    el: NodeId,
    key: &str,
    kind: FormCollection,
    spec: &'static rt::InterfaceSpec,
    class: &'static rt::HostClass,
) -> JsResult<ObjRef> {
    let v = rt::wrap::cached(vm, el, key, |vm| {
        Ok(Value::Object(collections::new_collection_of(
            vm,
            CollectionKind::Forms(kind),
            spec,
            class,
        )))
    })?;
    match v {
        Value::Object(o) => Ok(o),
        _ => Ok(collections::new_collection_of(
            vm,
            CollectionKind::Forms(kind),
            spec,
            class,
        )),
    }
}

fn options_collection(vm: &mut Vm, select: NodeId) -> JsResult<ObjRef> {
    same_object(
        vm,
        select,
        "__options",
        FormCollection::Options(select),
        &g::HTML_OPTIONS_COLLECTION_SPEC,
        &g::HTML_OPTIONS_COLLECTION_CLASS,
    )
}

fn select_of_collection(vm: &Vm, o: ObjRef) -> Option<NodeId> {
    match collections::kind_of(vm, o)? {
        CollectionKind::Forms(FormCollection::Options(s)) => Some(s),
        _ => None,
    }
}

fn option_at(vm: &Vm, select: NodeId, i: u32) -> Option<NodeId> {
    dom_r(vm, |d| value::options(d, select).get(i as usize).copied())
}

fn select_add(
    vm: &mut Vm,
    select: NodeId,
    element: g::unions::HTMLOptionElementOrHTMLOptGroupElement,
    before: Option<g::unions::HTMLElementOrLong>,
) -> JsResult<()> {
    let el = match element {
        g::unions::HTMLOptionElementOrHTMLOptGroupElement::HTMLOptionElement(n)
        | g::unions::HTMLOptionElementOrHTMLOptGroupElement::HTMLOptGroupElement(n) => n,
    };
    if dom_r(vm, |d| d.is_inclusive_ancestor(el, select)) {
        return Err(rt::dom_exception(
            vm,
            "HierarchyRequestError",
            "an ancestor of the select cannot be added to it",
        ));
    }
    let reference = match before {
        None => None,
        Some(g::unions::HTMLElementOrLong::HTMLElement(n)) => {
            if !dom_r(vm, |d| d.is_inclusive_ancestor(select, n)) {
                return Err(rt::dom_exception(
                    vm,
                    "NotFoundError",
                    "the reference element is not in the select",
                ));
            }
            Some(n)
        }
        Some(g::unions::HTMLElementOrLong::Long(i)) => {
            if i < 0 {
                None
            } else {
                option_at(vm, select, i as u32)
            }
        }
    };
    let parent = match reference {
        Some(r) => dom_r(vm, |d| d.parent(r)).unwrap_or(select),
        None => select,
    };
    crate::dom::mutation::pre_insert(vm, el, parent, reference)?;
    Ok(())
}

fn select_remove_index(vm: &mut Vm, select: NodeId, index: i32) {
    if index < 0 {
        return;
    }
    if let Some(o) = option_at(vm, select, index as u32) {
        crate::dom::mutation::remove(vm, o);
    }
}

fn set_options_length(vm: &mut Vm, select: NodeId, len: u32) -> JsResult<()> {
    let cur = dom_r(vm, |d| value::options(d, select).len()) as u32;
    if len < cur {
        for _ in len..cur {
            let last = dom_r(vm, |d| value::options(d, select).last().copied());
            if let Some(o) = last {
                crate::dom::mutation::remove(vm, o);
            }
        }
    } else if len <= 100_000 {
        // Growing past 100,000 options does nothing (HTML: the
        // `HTMLOptionsCollection` length setter).
        let doc = dom_r(vm, |d| d.node_document(select));
        for _ in cur..len {
            let o = dom_w(vm, |d| d.create_html_element(doc, "option"));
            crate::dom::mutation::append(vm, o, select)?;
        }
    }
    Ok(())
}

impl g::HTMLSelectElementMethods for Imp {
    fn autocomplete(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(autofill_idl_value(
            rt::reflect::get_attr(vm, this, "autocomplete"),
            false,
        ))
    }
    fn type_(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(if dom_r(vm, |d| value::is_multiple(d, this)) {
            "select-multiple"
        } else {
            "select-one"
        }
        .into())
    }
    fn form(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(form_of(vm, this))
    }
    fn size(vm: &mut Vm, this: NodeId) -> JsResult<u32> {
        Ok(rt::reflect::get_unsigned_long(vm, this, "size", 0))
    }
    fn options(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        options_collection(vm, this)
    }
    fn length(vm: &mut Vm, this: NodeId) -> JsResult<u32> {
        Ok(dom_r(vm, |d| value::options(d, this).len()) as u32)
    }
    fn set_length(vm: &mut Vm, this: NodeId, v: u32) -> JsResult<()> {
        set_options_length(vm, this, v)
    }
    fn selected_options(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        same_object(
            vm,
            this,
            "__selectedOptions",
            FormCollection::SelectedOptions(this),
            &g::HTML_COLLECTION_SPEC,
            &g::HTML_COLLECTION_CLASS,
        )
    }
    fn selected_index(vm: &mut Vm, this: NodeId) -> JsResult<i32> {
        Ok(dom_r(vm, |d| value::selected_index(d, this)))
    }
    fn set_selected_index(vm: &mut Vm, this: NodeId, v: i32) -> JsResult<()> {
        dom_w(vm, |d| value::set_selected_index(d, this, v));
        Ok(())
    }
    fn value_(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(dom_r(vm, |d| value::select_value(d, this)))
    }
    fn set_value(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        dom_w(vm, |d| value::set_select_value(d, this, &v));
        Ok(())
    }
    fn will_validate(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(will_validate(vm, this))
    }
    fn validation_message(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(validation_message(vm, this))
    }
    fn labels(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        Ok(labels_of(vm, this))
    }
    fn item(vm: &mut Vm, this: NodeId, index: u32) -> JsResult<Option<NodeId>> {
        Ok(option_at(vm, this, index))
    }
    fn named_item(vm: &mut Vm, this: NodeId, name: String) -> JsResult<Option<NodeId>> {
        Ok(dom_r(vm, |d| {
            value::options(d, this).into_iter().find(|&o| {
                d.get_attribute(o, "id") == Some(name.as_str())
                    || d.get_attribute(o, "name") == Some(name.as_str())
            })
        }))
    }
    fn add(
        vm: &mut Vm,
        this: NodeId,
        element: g::unions::HTMLOptionElementOrHTMLOptGroupElement,
        before: Option<g::unions::HTMLElementOrLong>,
    ) -> JsResult<()> {
        select_add(vm, this, element, before)
    }
    fn remove(vm: &mut Vm, this: NodeId) -> JsResult<()> {
        crate::dom::node::remove(vm, this)
    }
    fn check_validity(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        check_validity(vm, this)
    }
    fn report_validity(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        report_validity(vm, this)
    }
    fn set_custom_validity(vm: &mut Vm, this: NodeId, error: String) -> JsResult<()> {
        set_custom_validity(vm, this, &error);
        Ok(())
    }
    fn show_picker(_vm: &mut Vm, _this: NodeId) -> JsResult<()> {
        Ok(())
    }
    fn indexed_len(vm: &mut Vm, this: NodeId) -> JsResult<u32> {
        Ok(dom_r(vm, |d| value::options(d, this).len()) as u32)
    }
    fn indexed_get(vm: &mut Vm, this: NodeId, index: u32) -> JsResult<Option<Value>> {
        Ok(option_at(vm, this, index).map(|n| crate::wrap(vm, n)))
    }
}

impl g::HTMLOptionsCollectionMethods for Imp {
    fn length(vm: &mut Vm, this: ObjRef) -> JsResult<u32> {
        let Some(s) = select_of_collection(vm, this) else {
            return Ok(0);
        };
        Ok(dom_r(vm, |d| value::options(d, s).len()) as u32)
    }
    fn set_length(vm: &mut Vm, this: ObjRef, v: u32) -> JsResult<()> {
        match select_of_collection(vm, this) {
            Some(s) => set_options_length(vm, s, v),
            None => Ok(()),
        }
    }
    fn selected_index(vm: &mut Vm, this: ObjRef) -> JsResult<i32> {
        Ok(select_of_collection(vm, this)
            .map_or(-1, |s| dom_r(vm, |d| value::selected_index(d, s))))
    }
    fn set_selected_index(vm: &mut Vm, this: ObjRef, v: i32) -> JsResult<()> {
        if let Some(s) = select_of_collection(vm, this) {
            dom_w(vm, |d| value::set_selected_index(d, s, v));
        }
        Ok(())
    }
    fn add(
        vm: &mut Vm,
        this: ObjRef,
        element: g::unions::HTMLOptionElementOrHTMLOptGroupElement,
        before: Option<g::unions::HTMLElementOrLong>,
    ) -> JsResult<()> {
        match select_of_collection(vm, this) {
            Some(s) => select_add(vm, s, element, before),
            None => Ok(()),
        }
    }
    fn remove(vm: &mut Vm, this: ObjRef, index: i32) -> JsResult<()> {
        if let Some(s) = select_of_collection(vm, this) {
            select_remove_index(vm, s, index);
        }
        Ok(())
    }
}

impl g::HTMLOptionElementMethods for Imp {
    fn value_(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(dom_r(vm, |d| value::option_value(d, this)))
    }
    fn set_value(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        crate::dom::attrs::set_attribute_value(vm, this, "value", &v);
        Ok(())
    }
    fn text(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(dom_r(vm, |d| value::option_text(d, this)))
    }
    fn set_text(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        crate::dom::node::string_replace_all(vm, this, &v);
        Ok(())
    }
    fn label(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(dom_r(vm, |d| value::option_label(d, this)))
    }
    fn selected(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(dom_r(vm, |d| value::option_selected(d, this)))
    }
    fn set_selected(vm: &mut Vm, this: NodeId, v: bool) -> JsResult<()> {
        dom_w(vm, |d| value::set_option_selected(d, this, v));
        Ok(())
    }
    fn index(vm: &mut Vm, this: NodeId) -> JsResult<i32> {
        Ok(dom_r(vm, |d| {
            value::option_select(d, this)
                .and_then(|s| value::options(d, s).iter().position(|&o| o == this))
                .map_or(0, |i| i as i32)
        }))
    }
    fn form(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(dom_r(vm, |d| {
            value::option_select(d, this).and_then(|s| owner::form_owner(d, s))
        }))
    }
}

// ------------------------------------------------------------ form

fn named_elements(dom: &Dom, form: NodeId, name: &str) -> Vec<NodeId> {
    owner::form_elements(dom, form)
        .into_iter()
        .filter(|&n| {
            dom.get_attribute(n, "id") == Some(name) || dom.get_attribute(n, "name") == Some(name)
        })
        .collect()
}

fn element_names(dom: &Dom, form: NodeId) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for n in owner::form_elements(dom, form) {
        for a in ["id", "name"] {
            if let Some(v) = dom.get_attribute(n, a).filter(|v| !v.is_empty())
                && !out.iter().any(|x| x == v)
            {
                out.push(v.to_owned());
            }
        }
    }
    out
}

fn named_value(vm: &mut Vm, nodes: Vec<NodeId>) -> Option<Value> {
    match nodes.len() {
        0 => None,
        1 => Some(crate::wrap(vm, nodes[0])),
        _ => {
            let l = collections::new_radio_node_list(vm, nodes);
            Some(Value::Object(l))
        }
    }
}

impl g::HTMLFormElementMethods for Imp {
    fn action(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(action_attr(vm, this, "action"))
    }
    fn enctype(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(dom_r(vm, |d| submit::form_enctype(d, this, None))
            .as_str()
            .to_owned())
    }
    fn set_enctype(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "enctype", &v)
    }
    fn encoding(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        <Imp as g::HTMLFormElementMethods>::enctype(vm, this)
    }
    fn set_encoding(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "enctype", &v)
    }
    fn method(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(match dom_r(vm, |d| submit::form_method(d, this, None)) {
            submit::Method::Get => "get",
            submit::Method::Post => "post",
            submit::Method::Dialog => "dialog",
        }
        .into())
    }
    fn set_method(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "method", &v)
    }
    fn elements(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        same_object(
            vm,
            this,
            "__elements",
            FormCollection::Elements(this),
            &g::HTML_FORM_CONTROLS_COLLECTION_SPEC,
            &g::HTML_FORM_CONTROLS_COLLECTION_CLASS,
        )
    }
    fn autocomplete(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(enumerated(
            rt::reflect::get_attr(vm, this, "autocomplete"),
            &["on", "off"],
            "on",
        ))
    }
    fn set_autocomplete(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "autocomplete", &v)
    }
    fn length(vm: &mut Vm, this: NodeId) -> JsResult<u32> {
        Ok(dom_r(vm, |d| owner::form_elements(d, this).len()) as u32)
    }
    fn submit(vm: &mut Vm, this: NodeId) -> JsResult<()> {
        submit_form(vm, this, None, true)
    }
    fn request_submit(vm: &mut Vm, this: NodeId, submitter: Option<NodeId>) -> JsResult<()> {
        if let Some(s) = submitter {
            let ok = dom_r(vm, |d| {
                ftypes::is_submit_button(d, s) && owner::form_owner(d, s) == Some(this)
            });
            if !ok {
                let is_button = dom_r(vm, |d| ftypes::is_submit_button(d, s));
                return Err(if is_button {
                    rt::dom_exception(vm, "NotFoundError", "the submitter is not in this form")
                } else {
                    rt::type_error(vm, "the submitter is not a submit button")
                });
            }
        }
        submit_form(vm, this, submitter, false)
    }
    fn reset(vm: &mut Vm, this: NodeId) -> JsResult<()> {
        reset_form(vm, this)
    }
    fn check_validity(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        let invalid = dom_r(vm, |d| validity::invalid_controls(d, this));
        for &el in &invalid {
            let w = rt::wrap_node(vm, el);
            crate::dom::events::fire_event(vm, w, "invalid", false, true)?;
        }
        Ok(invalid.is_empty())
    }
    fn report_validity(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        let invalid = dom_r(vm, |d| validity::invalid_controls(d, this));
        let mut report = None;
        for &el in &invalid {
            let w = rt::wrap_node(vm, el);
            if crate::dom::events::fire_event(vm, w, "invalid", false, true)? && report.is_none() {
                report = Some(el);
            }
        }
        if let Some(el) = report {
            report_to_user(vm, el)?;
        }
        Ok(invalid.is_empty())
    }
    fn indexed_len(vm: &mut Vm, this: NodeId) -> JsResult<u32> {
        Ok(dom_r(vm, |d| owner::form_elements(d, this).len()) as u32)
    }
    fn indexed_get(vm: &mut Vm, this: NodeId, index: u32) -> JsResult<Option<Value>> {
        let n = dom_r(vm, |d| {
            owner::form_elements(d, this).get(index as usize).copied()
        });
        Ok(n.map(|n| crate::wrap(vm, n)))
    }
    fn supported_names(vm: &mut Vm, this: NodeId) -> JsResult<Vec<String>> {
        Ok(dom_r(vm, |d| element_names(d, this)))
    }
    fn named_get(vm: &mut Vm, this: NodeId, name: &str) -> JsResult<Option<Value>> {
        let nodes = dom_r(vm, |d| named_elements(d, this, name));
        Ok(named_value(vm, nodes))
    }
}

impl g::HTMLFormControlsCollectionMethods for Imp {
    fn named_item(
        vm: &mut Vm,
        this: ObjRef,
        name: String,
    ) -> JsResult<Option<g::unions::RadioNodeListOrElement>> {
        let Some(CollectionKind::Forms(fc)) = collections::kind_of(vm, this) else {
            return Ok(None);
        };
        let nodes: Vec<NodeId> = dom_r(vm, |d| {
            fc.items(d)
                .into_iter()
                .filter(|&n| {
                    d.get_attribute(n, "id") == Some(name.as_str())
                        || d.get_attribute(n, "name") == Some(name.as_str())
                })
                .collect()
        });
        Ok(match nodes.len() {
            0 => None,
            1 => Some(g::unions::RadioNodeListOrElement::Element(nodes[0])),
            _ => Some(g::unions::RadioNodeListOrElement::RadioNodeList(
                collections::new_radio_node_list(vm, nodes),
            )),
        })
    }
    fn indexed_len(vm: &mut Vm, this: ObjRef) -> JsResult<u32> {
        let Some(CollectionKind::Forms(fc)) = collections::kind_of(vm, this) else {
            return Ok(0);
        };
        Ok(dom_r(vm, |d| fc.items(d).len()) as u32)
    }
    fn indexed_get(vm: &mut Vm, this: ObjRef, index: u32) -> JsResult<Option<Value>> {
        let Some(CollectionKind::Forms(fc)) = collections::kind_of(vm, this) else {
            return Ok(None);
        };
        let n = dom_r(vm, |d| fc.items(d).get(index as usize).copied());
        Ok(n.map(|n| crate::wrap(vm, n)))
    }
    fn supported_names(vm: &mut Vm, this: ObjRef) -> JsResult<Vec<String>> {
        let Some(CollectionKind::Forms(fc)) = collections::kind_of(vm, this) else {
            return Ok(Vec::new());
        };
        Ok(dom_r(vm, |d| {
            let mut out: Vec<String> = Vec::new();
            for n in fc.items(d) {
                for a in ["id", "name"] {
                    if let Some(v) = d.get_attribute(n, a).filter(|v| !v.is_empty())
                        && !out.iter().any(|x| x == v)
                    {
                        out.push(v.to_owned());
                    }
                }
            }
            out
        }))
    }
    fn named_get(vm: &mut Vm, this: ObjRef, name: &str) -> JsResult<Option<Value>> {
        let r =
            <Imp as g::HTMLFormControlsCollectionMethods>::named_item(vm, this, name.to_owned())?;
        Ok(r.map(|u| match u {
            g::unions::RadioNodeListOrElement::Element(n) => crate::wrap(vm, n),
            g::unions::RadioNodeListOrElement::RadioNodeList(o) => Value::Object(o),
        }))
    }
}

impl g::RadioNodeListMethods for Imp {
    fn value_(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        let nodes = collections::static_nodes(vm, this);
        Ok(dom_r(vm, |d| {
            nodes
                .into_iter()
                .find(|&n| {
                    ftypes::input_type(d, n) == InputType::Radio
                        && ftypes::is_html(d, n, "input")
                        && value::checked(d, n)
                })
                .map(|n| d.get_attribute(n, "value").unwrap_or("on").to_owned())
                .unwrap_or_default()
        }))
    }
    fn set_value(vm: &mut Vm, this: ObjRef, v: String) -> JsResult<()> {
        let nodes = collections::static_nodes(vm, this);
        dom_w(vm, |d| {
            if let Some(n) = nodes.into_iter().find(|&n| {
                ftypes::is_html(d, n, "input")
                    && ftypes::input_type(d, n) == InputType::Radio
                    && d.get_attribute(n, "value").unwrap_or("on") == v
            }) {
                value::set_checked(d, n, true);
            }
        });
        Ok(())
    }
}

// ------------------------------------------------------------ label / fieldset

impl g::HTMLLabelElementMethods for Imp {
    fn control(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(dom_r(vm, |d| owner::labeled_control(d, this)))
    }
    fn form(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(dom_r(vm, |d| {
            owner::labeled_control(d, this).and_then(|c| owner::form_owner(d, c))
        }))
    }
}

impl g::HTMLLegendElementMethods for Imp {
    // https://html.spec.whatwg.org/multipage/form-elements.html#dom-legend-form
    fn form(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        let parent = dom_r(vm, |d| {
            d.parent(this).filter(|&p| d.is_html_element(p, "fieldset"))
        });
        Ok(parent.and_then(|p| form_of(vm, p)))
    }
}

impl g::HTMLFieldSetElementMethods for Imp {
    fn type_(_vm: &mut Vm, _this: NodeId) -> JsResult<String> {
        Ok("fieldset".into())
    }
    fn form(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(form_of(vm, this))
    }
    fn elements(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        same_object(
            vm,
            this,
            "__elements",
            FormCollection::FieldsetElements(this),
            &g::HTML_FORM_CONTROLS_COLLECTION_SPEC,
            &g::HTML_FORM_CONTROLS_COLLECTION_CLASS,
        )
    }
    fn will_validate(_vm: &mut Vm, _this: NodeId) -> JsResult<bool> {
        Ok(false)
    }
    fn validation_message(_vm: &mut Vm, _this: NodeId) -> JsResult<String> {
        Ok(String::new())
    }
    fn check_validity(_vm: &mut Vm, _this: NodeId) -> JsResult<bool> {
        Ok(true)
    }
    fn report_validity(_vm: &mut Vm, _this: NodeId) -> JsResult<bool> {
        Ok(true)
    }
    fn set_custom_validity(vm: &mut Vm, this: NodeId, error: String) -> JsResult<()> {
        set_custom_validity(vm, this, &error);
        Ok(())
    }
}

// ------------------------------------------------------------ output / meter / progress / object

impl g::HTMLOutputElementMethods for Imp {
    fn form(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(form_of(vm, this))
    }
    fn type_(_vm: &mut Vm, _this: NodeId) -> JsResult<String> {
        Ok("output".into())
    }
    fn value_(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(dom_r(vm, |d| d.text_content(this).unwrap_or_default()))
    }
    fn set_value(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        if dom_r(vm, |d| d.control_state(this).and_then(|s| s.value.clone())).is_none() {
            // Remember the default value before the value mode changes.
            let current = dom_r(vm, |d| d.text_content(this).unwrap_or_default());
            dom_w(vm, |d| d.control_state_mut(this).value = Some(current));
        }
        crate::dom::node::string_replace_all(vm, this, &v);
        Ok(())
    }
    fn default_value(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(dom_r(vm, |d| {
            d.control_state(this)
                .and_then(|s| s.value.clone())
                .unwrap_or_else(|| d.text_content(this).unwrap_or_default())
        }))
    }
    fn set_default_value(vm: &mut Vm, this: NodeId, v: String) -> JsResult<()> {
        let in_default_mode =
            dom_r(vm, |d| d.control_state(this).and_then(|s| s.value.clone())).is_none();
        if in_default_mode {
            crate::dom::node::string_replace_all(vm, this, &v);
        } else {
            dom_w(vm, |d| d.control_state_mut(this).value = Some(v));
        }
        Ok(())
    }
    fn will_validate(_vm: &mut Vm, _this: NodeId) -> JsResult<bool> {
        Ok(false)
    }
    fn validation_message(_vm: &mut Vm, _this: NodeId) -> JsResult<String> {
        Ok(String::new())
    }
    fn labels(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        Ok(labels_of(vm, this))
    }
    fn check_validity(_vm: &mut Vm, _this: NodeId) -> JsResult<bool> {
        Ok(true)
    }
    fn report_validity(_vm: &mut Vm, _this: NodeId) -> JsResult<bool> {
        Ok(true)
    }
    fn set_custom_validity(vm: &mut Vm, this: NodeId, error: String) -> JsResult<()> {
        set_custom_validity(vm, this, &error);
        Ok(())
    }
}

impl g::HTMLMeterElementMethods for Imp {
    fn value_(vm: &mut Vm, this: NodeId) -> JsResult<f64> {
        Ok(dom_r(vm, |d| {
            rustomium_forms::widget::meter_values(d, this).value
        }))
    }
    fn min(vm: &mut Vm, this: NodeId) -> JsResult<f64> {
        Ok(dom_r(vm, |d| {
            rustomium_forms::widget::meter_values(d, this).min
        }))
    }
    fn max(vm: &mut Vm, this: NodeId) -> JsResult<f64> {
        Ok(dom_r(vm, |d| {
            rustomium_forms::widget::meter_values(d, this).max
        }))
    }
    fn low(vm: &mut Vm, this: NodeId) -> JsResult<f64> {
        Ok(dom_r(vm, |d| {
            rustomium_forms::widget::meter_values(d, this).low
        }))
    }
    fn high(vm: &mut Vm, this: NodeId) -> JsResult<f64> {
        Ok(dom_r(vm, |d| {
            rustomium_forms::widget::meter_values(d, this).high
        }))
    }
    fn optimum(vm: &mut Vm, this: NodeId) -> JsResult<f64> {
        Ok(dom_r(vm, |d| {
            rustomium_forms::widget::meter_values(d, this).optimum
        }))
    }
    fn labels(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        Ok(labels_of(vm, this))
    }
}

fn progress_max(d: &Dom, el: NodeId) -> f64 {
    d.get_attribute(el, "max")
        .and_then(rustomium_forms::number::parse_float_lenient)
        .filter(|&m| m > 0.0)
        .unwrap_or(1.0)
}

impl g::HTMLProgressElementMethods for Imp {
    fn value_(vm: &mut Vm, this: NodeId) -> JsResult<f64> {
        Ok(dom_r(vm, |d| {
            let v = d
                .get_attribute(this, "value")
                .and_then(rustomium_forms::number::parse_float_lenient)
                .filter(|&v| v >= 0.0)
                .unwrap_or(0.0);
            v.min(progress_max(d, this))
        }))
    }
    fn set_value(vm: &mut Vm, this: NodeId, v: f64) -> JsResult<()> {
        rt::reflect::set_double(vm, this, "value", v)
    }
    fn max(vm: &mut Vm, this: NodeId) -> JsResult<f64> {
        Ok(dom_r(vm, |d| progress_max(d, this)))
    }
    fn set_max(vm: &mut Vm, this: NodeId, v: f64) -> JsResult<()> {
        if v > 0.0 {
            rt::reflect::set_double(vm, this, "max", v)
        } else {
            Ok(())
        }
    }
    fn position(vm: &mut Vm, this: NodeId) -> JsResult<f64> {
        Ok(dom_r(vm, |d| {
            rustomium_forms::widget::progress_position(d, this).map_or(-1.0, f64::from)
        }))
    }
    fn labels(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        Ok(labels_of(vm, this))
    }
}

impl g::HTMLObjectElementMethods for Imp {
    fn form(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(form_of(vm, this))
    }
    fn will_validate(_vm: &mut Vm, _this: NodeId) -> JsResult<bool> {
        Ok(false)
    }
    fn validation_message(_vm: &mut Vm, _this: NodeId) -> JsResult<String> {
        Ok(String::new())
    }
    fn content_document(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(crate::frames::frame_content_document(vm, this))
    }
    fn content_window(vm: &mut Vm, this: NodeId) -> JsResult<Option<ObjRef>> {
        Ok(crate::frames::frame_content_window(vm, this))
    }
    fn get_svg_document(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(crate::frames::frame_svg_document(vm, this))
    }
    // `<object>` is barred from constraint validation: always valid.
    fn check_validity(_vm: &mut Vm, _this: NodeId) -> JsResult<bool> {
        Ok(true)
    }
    fn report_validity(_vm: &mut Vm, _this: NodeId) -> JsResult<bool> {
        Ok(true)
    }
    fn set_custom_validity(_vm: &mut Vm, _this: NodeId, _error: String) -> JsResult<()> {
        Ok(())
    }
}

impl g::HTMLEmbedElementMethods for Imp {
    fn get_svg_document(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(crate::frames::frame_svg_document(vm, this))
    }
}

// ------------------------------------------------------------ activation

/// Activation behaviour (<https://dom.spec.whatwg.org/#eventtarget-activation-behavior>)
/// of form controls, labels, links and `summary`.
pub mod activation {
    use super::*;

    /// Whether `el` has activation behaviour.
    pub fn has_activation_behavior(vm: &Vm, el: NodeId) -> bool {
        with_dom(vm, |d| {
            if d.is_html_element(el, "input")
                || d.is_html_element(el, "button")
                || d.is_html_element(el, "label")
            {
                return true;
            }
            if d.is_html_element(el, "summary") {
                return d.parent(el).is_some_and(|p| {
                    d.is_html_element(p, "details")
                        && d.element_children(p)
                            .find(|&c| d.is_html_element(c, "summary"))
                            == Some(el)
                });
            }
            (d.is_html_element(el, "a") || d.is_html_element(el, "area"))
                && d.get_attribute(el, "href").is_some()
        })
    }

    fn is_interactive(d: &Dom, n: NodeId) -> bool {
        [
            "button", "details", "embed", "iframe", "label", "select", "textarea",
        ]
        .iter()
        .any(|t| d.is_html_element(n, t))
            || (d.is_html_element(n, "a") && d.get_attribute(n, "href").is_some())
            || (d.is_html_element(n, "input") && ftypes::input_type(d, n) != InputType::Hidden)
    }

    /// Activation behaviour that needs the event target (`label`).
    pub fn activate_with_target(
        vm: &mut Vm,
        el: NodeId,
        target: Option<NodeId>,
        saved: Saved,
    ) -> JsResult<()> {
        if with_dom(vm, |d| d.is_html_element(el, "label")) {
            if let Some(t) = target {
                // Clicks on interactive content inside the label do nothing.
                let inside = with_dom(vm, |d| {
                    std::iter::once(t)
                        .chain(d.ancestors(t))
                        .take_while(|&n| n != el)
                        .any(|n| is_interactive(d, n))
                });
                if inside {
                    return Ok(());
                }
            }
            let control = with_dom(vm, |d| owner::labeled_control(d, el));
            if let Some(c) = control
                && Some(c) != target
            {
                let focusable = with_dom(vm, |d| owner::is_focusable(d, c));
                if focusable {
                    let w = crate::wrap(vm, c);
                    crate::view::call_hook(vm, "focusAt", &[w])?;
                }
                <Imp as HTMLElementMethods>::click(vm, c)?;
            }
            return Ok(());
        }
        activate(vm, el, saved)
    }

    /// State saved by [`pre_activate`] for a canceled activation.
    #[derive(Debug, Clone, Copy)]
    pub struct Saved {
        forms: rustomium_forms::activation::Saved,
        kind: Option<&'static str>,
    }

    /// The legacy-pre-activation behaviour.
    pub fn pre_activate(vm: &mut Vm, el: NodeId) -> Saved {
        let kind = activation_kind(vm, el);
        let forms = if kind == Some("toggle") {
            with_dom_mut(vm, |d| rustomium_forms::activation::pre_activate(d, el))
        } else {
            rustomium_forms::activation::Saved::default()
        };
        Saved { forms, kind }
    }

    /// For trusted (user) clicks the embedder follows links itself (it
    /// knows the modifier keys and dispositions).
    pub fn embedder_follows_links(saved: &mut Saved) {
        if saved.kind == Some("link") {
            saved.kind = Some("user-link");
        }
    }

    /// The legacy-canceled-activation behaviour.
    pub fn cancel(vm: &mut Vm, el: NodeId, saved: Saved) {
        with_dom_mut(vm, |d| {
            rustomium_forms::activation::cancel(d, el, saved.forms)
        });
    }

    fn activation_kind(vm: &Vm, el: NodeId) -> Option<&'static str> {
        with_dom(vm, |d| {
            let e = d.element(el)?;
            Some(match &*e.local_name {
                "input" => match ftypes::input_type(d, el) {
                    InputType::Submit | InputType::Image => "submit",
                    InputType::Reset => "reset",
                    InputType::Checkbox | InputType::Radio => "toggle",
                    InputType::File => "file",
                    t if ftypes::has_picker(t) => "picker",
                    _ => "",
                },
                "button" => match ftypes::button_type(d, el) {
                    ftypes::ButtonType::Reset => "reset",
                    ftypes::ButtonType::Button => "",
                    ftypes::ButtonType::Submit => "submit",
                },
                "summary" => "summary",
                "a" | "area" => "link",
                _ => "",
            })
        })
    }

    /// The activation behaviour of the kind determined when dispatch began.
    pub fn activate(vm: &mut Vm, el: NodeId, saved: Saved) -> JsResult<()> {
        let kind = saved.kind;
        let disabled = with_dom(vm, |d| owner::is_disabled(d, el));
        // The popover target attribute activation behaviour (the hook
        // skips submit buttons with a form owner).
        // `commandfor` (buttons) first; a command takes the activation.
        let commanded = !disabled
            && with_dom(vm, |d| {
                d.is_html_element(el, "button") && d.get_attribute(el, "commandfor").is_some()
            })
            && {
                let w = crate::wrap(vm, el);
                crate::view::call_hook(vm, "commandActivate", &[w])?.is_some_and(|v| v.to_boolean())
            };
        if !disabled
            && !commanded
            && with_dom(vm, |d| {
                (d.is_html_element(el, "button") || d.is_html_element(el, "input"))
                    && d.get_attribute(el, "popovertarget").is_some()
            })
        {
            let w = crate::wrap(vm, el);
            crate::view::call_hook(vm, "popoverTargetActivate", &[w])?;
        }
        match kind {
            Some("submit") | Some("reset") => {
                if disabled {
                    return Ok(());
                }
                if let Some(form) = form_of(vm, el)
                    && with_dom(vm, |d| d.is_connected(form))
                {
                    if kind == Some("submit") {
                        submit_form(vm, form, Some(el), false)?;
                    } else {
                        reset_form(vm, form)?;
                    }
                }
                return Ok(());
            }
            Some("summary") => {
                if let Some(details) = with_dom(vm, |d| d.parent(el)) {
                    let open = with_dom(vm, |d| d.get_attribute(details, "open").is_some());
                    rt::reflect::set_bool(vm, details, "open", !open)?;
                    let w = rt::wrap_node(vm, details);
                    crate::dom::events::fire_event(vm, w, "toggle", false, false)?;
                }
                return Ok(());
            }
            Some("link") => {
                if let Some(href) = rt::reflect::get_attr(vm, el, "href") {
                    let url = crate::dom::html::resolve_url(vm, el, &href);
                    let blank = rt::reflect::get_attr(vm, el, "target")
                        .is_some_and(|t| t.eq_ignore_ascii_case("_blank"));
                    let target = rt::reflect::get_attr(vm, el, "target").unwrap_or_default();
                    let p = crate::navigation::NavParams {
                        source: "link",
                        source_element: Some(el),
                        ..Default::default()
                    };
                    if blank {
                        crate::view::open_window(vm, &url);
                    } else if let Some(frame) = target_frame(vm, el, &target) {
                        crate::frames::navigate_frame_with(vm, frame, &url, &p);
                    } else {
                        crate::view::navigate_with(vm, &url, &p);
                    }
                }
                return Ok(());
            }
            Some("user-link") => return Ok(()),
            // https://html.spec.whatwg.org/multipage/input.html#file-upload-state-(type=file)
            // (the activation behaviour shows the picker).
            Some("file") => {
                if !disabled {
                    crate::browser::show_file_picker(vm, el);
                }
                return Ok(());
            }
            // Showing the picker consumes the user activation.
            Some("picker") => {
                if !disabled && let Some(h) = crate::view::host_of(vm) {
                    h.consume_user_activation();
                }
                return Ok(());
            }
            _ => {}
        }
        let changed = with_dom(vm, |d| {
            rustomium_forms::activation::changed(d, el, &saved.forms)
        });
        if kind == Some("toggle") && changed && with_dom(vm, |d| d.is_connected(el)) {
            let w = rt::wrap_node(vm, el);
            let e = crate::dom::events::new_trusted_event(vm, "input", true, false);
            crate::dom::events::set_composed(vm, e);
            crate::dom::events::dispatch(vm, w, e)?;
            crate::dom::events::fire_event(vm, w, "change", true, false)?;
        }
        Ok(())
    }
}

// ------------------------------------------------------------ selector state

/// Element state for selector matching from scripts (`matches()`,
/// `querySelector()`): focus and form state.
#[derive(Debug)]
pub struct ScriptElementState<'a> {
    /// The DOM.
    pub dom: &'a Dom,
    /// The focused element.
    pub focused: Option<NodeId>,
    /// The element under the pointer.
    pub hover: Option<NodeId>,
    /// The element being pressed.
    pub active: Option<NodeId>,
}

impl rustomium_style::matching::ElementStateProvider for ScriptElementState<'_> {
    fn focused(&self) -> Option<NodeId> {
        self.focused
    }
    fn hovered(&self) -> Option<NodeId> {
        self.hover
    }
    fn active(&self) -> Option<NodeId> {
        self.active
    }
    fn checked(&self, el: NodeId) -> Option<bool> {
        let d = self.dom;
        match ftypes::html_name(d, el)? {
            "input" => Some(
                matches!(
                    ftypes::input_type(d, el),
                    InputType::Checkbox | InputType::Radio
                ) && value::checked(d, el),
            ),
            "option" => Some(value::option_selected(d, el)),
            _ => None,
        }
    }
    fn validity(&self, el: NodeId) -> Option<rustomium_style::matching::ConstraintValidity> {
        use rustomium_style::matching::ConstraintValidity as V;
        let d = self.dom;
        if matches!(ftypes::html_name(d, el), Some("form" | "fieldset")) {
            return Some(if validity::container_invalid(d, el) {
                V::Invalid
            } else {
                V::Valid
            });
        }
        if !ftypes::is_submittable(d, el) || !owner::will_validate(d, el) {
            return Some(V::NotApplicable);
        }
        Some(if validity::validity(d, el).valid() {
            V::Valid
        } else {
            V::Invalid
        })
    }
    fn placeholder_shown(&self, el: NodeId) -> Option<bool> {
        let d = self.dom;
        if !d.has_attribute(el, "placeholder") {
            return None;
        }
        match ftypes::html_name(d, el)? {
            "input" if ftypes::input_type(d, el).placeholder_applies() => {
                Some(value::raw_value(d, el).is_empty())
            }
            "textarea" => Some(value::raw_value(d, el).is_empty()),
            _ => Some(false),
        }
    }
}

// ------------------------------------------------------------ prelude natives

/// The forms prelude: `ValidityState`, `FormData`, and the `select.remove`
/// overload.
pub const FORMS_PRELUDE: &str = include_str!("../forms.js");

fn node_arg(vm: &Vm, v: &Value) -> Option<NodeId> {
    let Value::Object(o) = v else { return None };
    let id = rt::wrap::external_of(vm.host_data(*o)?)?;
    let n = NodeId::from_bits(id);
    with_dom(vm, |d| d.contains(n)).then_some(n)
}

/// `N.validity(el)`: the ten `ValidityState` flags.
fn n_validity(vm: &mut Vm, c: &oxide_js::vm::CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let (v, candidate) = with_dom(vm, |d| {
        (validity::validity(d, el), owner::will_validate(d, el))
    });
    let flags = [
        v.value_missing,
        v.type_mismatch,
        v.pattern_mismatch,
        v.too_long,
        v.too_short,
        v.range_underflow,
        v.range_overflow,
        v.step_mismatch,
        v.bad_input,
        v.custom_error,
    ];
    // Flags are reported even for elements that are not candidates (only
    // `valid` and the validation methods consider candidacy).
    let _ = candidate;
    let items: Vec<Value> = flags.iter().map(|&f| Value::Bool(f)).collect();
    Ok(Value::Object(vm.new_array(items)))
}

/// `N.formEntries(form, submitter)`: the entry list as `[name, value]`
/// pairs (flattened); a file entry's value is `[filename, type,
/// ArrayBuffer]`.
fn n_form_entries(vm: &mut Vm, c: &oxide_js::vm::CallCtx<'_>) -> JsResult<Value> {
    let Some(form) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Object(vm.new_array(Vec::new())));
    };
    let submitter = node_arg(vm, &c.arg(1));
    let charset = match c.arg(2) {
        Value::Undefined => "UTF-8".to_owned(),
        v => vm.to_string(&v)?.to_rust_string(),
    };
    let list = with_dom(vm, |d| {
        submit::entry_list_with_charset(d, form, submitter, &charset)
    });
    let mut flat = Vec::with_capacity(list.len() * 2);
    for e in list {
        flat.push(Value::str(&e.name));
        match e.file {
            // A file entry: `[filename, type, ArrayBuffer]` (the prelude
            // makes a `File` of it).
            Some(f) => {
                let buf = crate::workers::clone::new_array_buffer(vm, f.data.to_vec());
                let rec = vm.new_array(vec![Value::str(&e.value), Value::str(&f.mime), buf]);
                flat.push(Value::Object(rec));
            }
            None => flat.push(Value::str(&e.value)),
        }
    }
    Ok(Value::Object(vm.new_array(flat)))
}

/// `N.setFormValue(el, entries, one)`: the submission value of the
/// form-associated custom element `el`: nothing (`entries` is `null`), the
/// value of the only entry (`one`), or the entries.
fn n_set_form_value(vm: &mut Vm, c: &oxide_js::vm::CallCtx<'_>) -> JsResult<Value> {
    use rustomium_dom::{FormDatum, FormValue, forms::SelectedFile};
    let Some(el) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let mut entries = match c.arg(1) {
        Value::Object(list) => read_entries(vm, list)?,
        _ => Vec::new(),
    }
    .into_iter()
    .map(|e| {
        let datum = match e.file {
            Some(f) => FormDatum::File(SelectedFile {
                name: e.value,
                mime: f.mime,
                data: f.data,
                ..SelectedFile::default()
            }),
            None => FormDatum::Text(e.value),
        };
        (e.name, datum)
    });
    let value = if !c.arg(1).is_object() {
        FormValue::None
    } else if c.arg(2).to_boolean() {
        entries
            .next()
            .map_or(FormValue::None, |(_, v)| FormValue::One(v))
    } else {
        FormValue::Entries(entries.collect())
    };
    crate::dom::custom_elements::set_form_value(vm, el, value);
    Ok(Value::Undefined)
}

/// `N.isForm(v)`.
fn n_is_form(vm: &mut Vm, c: &oxide_js::vm::CallCtx<'_>) -> JsResult<Value> {
    let r =
        node_arg(vm, &c.arg(0)).is_some_and(|n| with_dom(vm, |d| ftypes::is_html(d, n, "form")));
    Ok(Value::Bool(r))
}

/// `N.isSubmitButton(v)`.
fn n_is_submit_button(vm: &mut Vm, c: &oxide_js::vm::CallCtx<'_>) -> JsResult<Value> {
    let r =
        node_arg(vm, &c.arg(0)).is_some_and(|n| with_dom(vm, |d| ftypes::is_submit_button(d, n)));
    Ok(Value::Bool(r))
}

/// `N.multipart(flatPairs)`: `[contentType, body]`.
fn n_multipart(vm: &mut Vm, c: &oxide_js::vm::CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(arr) = c.arg(0) else {
        return Ok(Value::Undefined);
    };
    let this = Value::Object(arr);
    let len = vm.get(
        arr,
        &oxide_js::vm::PropertyKey::from_static("length"),
        &this,
    )?;
    let len = vm.to_number(&len)?;
    let len = if len.is_finite() { len as usize } else { 0 };
    let mut entries = Vec::new();
    let mut i = 0;
    while i + 1 < len {
        let n = vm.get(arr, &oxide_js::vm::PropertyKey::from(i as u32), &this)?;
        let v = vm.get(arr, &oxide_js::vm::PropertyKey::from((i + 1) as u32), &this)?;
        let n = vm.to_string(&n)?.to_rust_string();
        let v = vm.to_string(&v)?.to_rust_string();
        entries.push(submit::Entry {
            name: n,
            value: v,
            file: None,
        });
        i += 2;
    }
    let b = submit::new_boundary();
    let body = String::from_utf8_lossy(&submit::multipart(&entries, &b)).into_owned();
    let ct = format!("multipart/form-data; boundary={b}");
    Ok(Value::Object(
        vm.new_array(vec![Value::str(&ct), Value::str(&body)]),
    ))
}

/// `N.setRangeText(el, replacement, start, end, mode)` (`start`/`end`
/// `undefined`: the selection; `mode`: select / start / end / preserve).
fn n_set_range_text(vm: &mut Vm, c: &oxide_js::vm::CallCtx<'_>) -> JsResult<Value> {
    let Some(el) = node_arg(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    if !selection_applies(vm, el) {
        return Err(invalid_state(
            vm,
            "setRangeText does not apply to this element",
        ));
    }
    let repl = vm.to_string(&c.arg(1))?.to_rust_string();
    let explicit = !c.arg(2).is_undefined();
    let start_u = if explicit {
        vm.to_number(&c.arg(2))?
    } else {
        0.0
    };
    let end_u = if explicit {
        vm.to_number(&c.arg(3))?
    } else {
        0.0
    };
    let mode = if c.arg(4).is_undefined() {
        "preserve".to_owned()
    } else {
        vm.to_string(&c.arg(4))?.to_rust_string()
    };
    if explicit && start_u > end_u {
        return Err(rt::dom_exception(
            vm,
            "IndexSizeError",
            "the start offset is after the end offset",
        ));
    }
    dom_w(vm, |d| {
        let v = value::raw_value(d, el);
        let sel = value::selection(d, el);
        let units = v.encode_utf16().count();
        let (mut start, end) = if explicit {
            let s16 = (start_u.max(0.0) as usize).min(units);
            let e16 = (end_u.max(0.0) as usize).min(units);
            (value::byte_offset(&v, s16), value::byte_offset(&v, e16))
        } else {
            (sel.start, sel.end)
        };
        if start > end {
            start = end;
        }
        let mut nv = v.clone();
        nv.replace_range(start..end, &repl);
        let new_end = start + repl.len();
        let delta = repl.len() as isize - (end - start) as isize;
        let new_sel = match mode.as_str() {
            "select" => (start, new_end),
            "start" => (start, start),
            "end" => (new_end, new_end),
            _ => {
                // "preserve": offsets after the replaced range move with
                // it; offsets inside collapse to its start (or, for the
                // end offset, to the end of the new text).
                let adjust_start = |o: usize| -> usize {
                    if o > end {
                        (o as isize + delta) as usize
                    } else if o > start {
                        start
                    } else {
                        o
                    }
                };
                let adjust_end = |o: usize| -> usize {
                    if o > end {
                        (o as isize + delta) as usize
                    } else if o > start {
                        new_end
                    } else {
                        o
                    }
                };
                (adjust_start(sel.start), adjust_end(sel.end))
            }
        };
        let st = d.control_state_mut(el);
        st.value = Some(nv.clone());
        st.selection = Some(TextSelection {
            start: new_sel.0.min(nv.len()),
            end: new_sel.1.min(nv.len()).max(new_sel.0.min(nv.len())),
            direction: SelectionDirection::None,
        });
    });
    Ok(Value::Undefined)
}

/// `N.selectionApplies(el)`.
fn n_selection_applies(vm: &mut Vm, c: &oxide_js::vm::CallCtx<'_>) -> JsResult<Value> {
    let r = node_arg(vm, &c.arg(0)).is_some_and(|el| selection_applies(vm, el));
    Ok(Value::Bool(r))
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("setRangeText", 5, n_set_range_text),
    ("selectionApplies", 1, n_selection_applies),
    ("validity", 1, n_validity),
    ("formEntries", 3, n_form_entries),
    ("isForm", 1, n_is_form),
    ("isSubmitButton", 1, n_is_submit_button),
    (
        "internalsElement",
        1,
        crate::dom::custom_elements::n_internals_element,
    ),
    ("setFormValue", 3, n_set_form_value),
    ("multipart", 1, n_multipart),
    ("trusted", 1, crate::view::n_trusted),
    ("dispatch", 2, crate::view::n_dispatch),
    ("setHook", 2, crate::view::n_set_hook),
];

/// Runs [`FORMS_PRELUDE`] in the current realm.
pub fn install_forms_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:forms", FORMS_PRELUDE, NATIVES);
}
