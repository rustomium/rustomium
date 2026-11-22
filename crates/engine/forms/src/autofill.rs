//! Password manager hooks (FEA-007): finding sign-in forms, reading what
//! the user submitted and filling saved or generated credentials.
//!
//! These are pure DOM algorithms; the renderer decides *when* to run them
//! (focus, load, submission, navigation) and adds layout-based visibility.
//! Fields are classified from the `type` and `autocomplete` attributes:
//!
//! - a password field with `autocomplete="new-password"` is a **new
//!   password** (sign-up or change form: the generator is offered and a
//!   second password field after it is its confirmation);
//! - other password fields are **current passwords**;
//! - the **username** is the field with `autocomplete="username"` (or
//!   `email`) in the same form, else the nearest text, email or tel input
//!   before the first password field.

use rustomium_dom::{Dom, NodeId};

use crate::owner::{form_owner, is_disabled};
use crate::types::{InputType, input_type, is_html};
use crate::value;

/// What a sign-in field is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginFieldKind {
    /// The username (or email) field of a sign-in form.
    Username,
    /// The password of an existing account.
    CurrentPassword,
    /// A new password (`autocomplete="new-password"`).
    NewPassword,
}

/// A sign-in (or sign-up) form: its password fields and username field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginForm {
    /// The form element (`None`: fields outside any form).
    pub form: Option<NodeId>,
    /// The username field.
    pub username: Option<NodeId>,
    /// The password fields, in tree order.
    pub passwords: Vec<NodeId>,
    /// The first password field is a new password.
    pub new_password: bool,
}

/// What the user entered in a sign-in form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Captured {
    /// The username (may be empty).
    pub username: String,
    /// The password (the new one on a change-password form).
    pub password: String,
    /// It is a new password (sign-up or change form).
    pub new_password: bool,
}

fn autocomplete_tokens(dom: &Dom, el: NodeId) -> Vec<String> {
    dom.get_attribute(el, "autocomplete")
        .unwrap_or("")
        .split_ascii_whitespace()
        .map(str::to_ascii_lowercase)
        .collect()
}

fn is_usable_input(dom: &Dom, el: NodeId) -> bool {
    is_html(dom, el, "input") && !is_disabled(dom, el) && !dom.has_attribute(el, "hidden")
}

/// A password input.
pub fn is_password_field(dom: &Dom, el: NodeId) -> bool {
    is_usable_input(dom, el) && input_type(dom, el) == InputType::Password
}

fn is_username_candidate(dom: &Dom, el: NodeId) -> bool {
    is_usable_input(dom, el)
        && matches!(
            input_type(dom, el),
            InputType::Text | InputType::Email | InputType::Tel
        )
        && !autocomplete_tokens(dom, el)
            .iter()
            .any(|t| matches!(t.as_str(), "off" | "one-time-code" | "cc-number"))
}

fn is_new_password(dom: &Dom, el: NodeId) -> bool {
    autocomplete_tokens(dom, el)
        .iter()
        .any(|t| t == "new-password")
}

/// The sign-in forms of `document` (one per form owner with a password
/// field), in tree order.
pub fn login_forms(dom: &Dom, document: NodeId) -> Vec<LoginForm> {
    let inputs: Vec<NodeId> = dom
        .descendants(document)
        .filter(|&n| is_html(dom, n, "input"))
        .collect();
    let mut forms: Vec<LoginForm> = Vec::new();
    for &el in &inputs {
        if !is_password_field(dom, el) {
            continue;
        }
        let owner = form_owner(dom, el);
        match forms.iter_mut().find(|f| f.form == owner) {
            Some(f) => f.passwords.push(el),
            None => forms.push(LoginForm {
                form: owner,
                username: None,
                passwords: vec![el],
                new_password: is_new_password(dom, el),
            }),
        }
    }
    for f in &mut forms {
        let same_form: Vec<NodeId> = inputs
            .iter()
            .copied()
            .filter(|&n| form_owner(dom, n) == f.form && is_username_candidate(dom, n))
            .collect();
        let tagged = same_form.iter().copied().find(|&n| {
            autocomplete_tokens(dom, n)
                .iter()
                .any(|t| t == "username" || t == "email")
        });
        let first_password = f.passwords[0];
        let before = same_form.iter().rev().copied().find(|&n| {
            inputs.iter().position(|&i| i == n) < inputs.iter().position(|&i| i == first_password)
        });
        f.username = tagged.or(before);
    }
    forms
}

/// What `el` is in its sign-in form, if it is part of one.
pub fn field_kind(dom: &Dom, document: NodeId, el: NodeId) -> Option<LoginFieldKind> {
    if is_password_field(dom, el) {
        return Some(if is_new_password(dom, el) {
            LoginFieldKind::NewPassword
        } else {
            LoginFieldKind::CurrentPassword
        });
    }
    login_forms(dom, document)
        .iter()
        .any(|f| f.username == Some(el))
        .then_some(LoginFieldKind::Username)
}

/// The credentials entered in the sign-in forms of `document`: the first
/// form with a non-empty password. On a change-password form (several
/// password fields) the new password is taken.
pub fn captured(dom: &Dom, document: NodeId) -> Option<Captured> {
    for f in login_forms(dom, document) {
        let values: Vec<String> = f.passwords.iter().map(|&p| value::value(dom, p)).collect();
        let new_index = f.passwords.iter().position(|&p| is_new_password(dom, p));
        let password = match new_index {
            Some(i) => values[i].clone(),
            // Old, new, confirm: the new one is the last value repeated.
            None if values.len() >= 2 => values
                .iter()
                .rev()
                .find(|v| !v.is_empty())
                .cloned()
                .unwrap_or_default(),
            None => values[0].clone(),
        };
        if password.is_empty() {
            continue;
        }
        let username = f
            .username
            .map(|u| value::value(dom, u).trim().to_owned())
            .unwrap_or_default();
        return Some(Captured {
            username,
            password,
            new_password: new_index.is_some() || values.len() >= 2,
        });
    }
    None
}

/// The sign-in form to fill: the one containing `focused`, else the first
/// form with a current-password field.
pub fn form_to_fill(dom: &Dom, document: NodeId, focused: Option<NodeId>) -> Option<LoginForm> {
    let forms = login_forms(dom, document);
    if let Some(f) = focused
        && let Some(form) = forms
            .iter()
            .find(|lf| lf.username == Some(f) || lf.passwords.contains(&f))
    {
        return Some(form.clone());
    }
    forms.into_iter().find(|f| !f.new_password)
}

/// Fills `username` and `password` into `form` (as if typed: the values
/// become dirty). Returns the fields changed.
pub fn fill(dom: &mut Dom, form: &LoginForm, username: &str, password: &str) -> Vec<NodeId> {
    let mut changed = Vec::new();
    if let Some(u) = form.username
        && !username.is_empty()
    {
        let len = username.encode_utf16().count();
        value::set_user_value(
            dom,
            u,
            username.to_owned(),
            rustomium_dom::forms::TextSelection::caret(len),
        );
        changed.push(u);
    }
    if let Some(&p) = form.passwords.first() {
        let len = password.encode_utf16().count();
        value::set_user_value(
            dom,
            p,
            password.to_owned(),
            rustomium_dom::forms::TextSelection::caret(len),
        );
        changed.push(p);
    }
    changed
}

/// The fields a generated password goes into: the new-password field
/// `focused` and a confirmation password field right after it.
pub fn new_password_fields(dom: &Dom, document: NodeId, focused: NodeId) -> Vec<NodeId> {
    let Some(form) = login_forms(dom, document)
        .into_iter()
        .find(|f| f.passwords.contains(&focused))
    else {
        return Vec::new();
    };
    let i = form
        .passwords
        .iter()
        .position(|&p| p == focused)
        .unwrap_or(0);
    form.passwords.iter().skip(i).take(2).copied().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(html: &str) -> (Dom, NodeId) {
        Dom::parse_html(html, rustomium_dom::ParseOptions::default())
    }

    fn by_id(dom: &Dom, doc: NodeId, id: &str) -> NodeId {
        dom.descendants(doc)
            .find(|&n| dom.get_attribute(n, "id") == Some(id))
            .unwrap()
    }

    #[test]
    fn finds_sign_in_forms_and_usernames() {
        let (dom, doc) = parse(
            "<form id=f><input id=q type=search><input id=u type=email><input id=p type=password></form>\
             <form id=g><input id=tag autocomplete=username><input id=x><input id=np type=password autocomplete=new-password><input id=c type=password></form>\
             <input id=lonely type=password>",
        );
        let forms = login_forms(&dom, doc);
        assert_eq!(forms.len(), 3);
        assert_eq!(forms[0].username, Some(by_id(&dom, doc, "u")));
        assert!(!forms[0].new_password);
        assert_eq!(forms[1].username, Some(by_id(&dom, doc, "tag")));
        assert!(forms[1].new_password);
        assert_eq!(forms[1].passwords.len(), 2);
        assert_eq!(forms[2].form, None);
        assert_eq!(
            field_kind(&dom, doc, by_id(&dom, doc, "u")),
            Some(LoginFieldKind::Username)
        );
        assert_eq!(
            field_kind(&dom, doc, by_id(&dom, doc, "np")),
            Some(LoginFieldKind::NewPassword)
        );
        assert_eq!(
            field_kind(&dom, doc, by_id(&dom, doc, "p")),
            Some(LoginFieldKind::CurrentPassword)
        );
        assert_eq!(field_kind(&dom, doc, by_id(&dom, doc, "q")), None);
        assert_eq!(
            new_password_fields(&dom, doc, by_id(&dom, doc, "np")),
            [by_id(&dom, doc, "np"), by_id(&dom, doc, "c")]
        );
    }

    #[test]
    fn fills_and_captures() {
        let (mut dom, doc) = parse(
            "<form><input id=u name=user><input id=p type=password><input id=d type=password disabled></form>",
        );
        assert!(captured(&dom, doc).is_none(), "empty password");
        let form = form_to_fill(&dom, doc, None).unwrap();
        let changed = fill(&mut dom, &form, "ann", "s3cret");
        assert_eq!(changed.len(), 2);
        assert_eq!(value::value(&dom, by_id(&dom, doc, "u")), "ann");
        assert_eq!(value::value(&dom, by_id(&dom, doc, "p")), "s3cret");
        assert_eq!(
            captured(&dom, doc),
            Some(Captured {
                username: "ann".into(),
                password: "s3cret".into(),
                new_password: false
            })
        );
    }

    #[test]
    fn change_password_forms_capture_the_new_password() {
        let (mut dom, doc) = parse(
            "<form><input id=u value=bob><input id=old type=password><input id=new type=password><input id=conf type=password></form>",
        );
        for (id, v) in [("old", "old-pw"), ("new", "new-pw"), ("conf", "new-pw")] {
            let el = by_id(&dom, doc, id);
            value::set_user_value(
                &mut dom,
                el,
                v.into(),
                rustomium_dom::forms::TextSelection::caret(0),
            );
        }
        let c = captured(&dom, doc).unwrap();
        assert_eq!(c.password, "new-pw");
        assert!(c.new_password);
        assert_eq!(c.username, "bob");
    }
}
