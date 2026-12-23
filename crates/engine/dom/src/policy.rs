//! What a Content Security Policy has to look at, and what it refused.
//!
//! The policies themselves are the bindings' business. The arena only keeps
//! a log of the new elements they decide about — every HTML `meta`, and,
//! once a document has a policy, `style` elements and elements with a
//! `style`, `nonce` or event handler attribute — so nobody has to walk the documents for
//! them, and the inline styles that were refused, which style resolution
//! must ignore.

use crate::node::{Attribute, Dom, Namespace, NodeId, NodeMap};

/// See the module documentation.
#[derive(Debug, Default)]
pub(crate) struct PolicyState {
    /// Whether more than `meta` elements is logged.
    watching: bool,
    created: Vec<NodeId>,
    /// Elements whose tag had an attribute twice, while watching.
    duplicates: NodeMap<()>,
    /// The value of a refused `style` attribute, or `None` for a `style`
    /// element.
    refused: NodeMap<Option<String>>,
}

/// Whether an element's name and attributes make it a policy `meta`.
fn declares_policy(attributes: &[Attribute]) -> bool {
    attributes.iter().any(|a| {
        a.namespace.is_none()
            && &*a.local_name == "http-equiv"
            && a.value.eq_ignore_ascii_case("content-security-policy")
    })
}

impl PolicyState {
    /// Whether a new element belongs in the log.
    pub(crate) fn wants(
        &mut self,
        namespace: Option<&Namespace>,
        local_name: &str,
        attributes: &[Attribute],
    ) -> bool {
        if local_name == "meta" && namespace == Some(&Namespace::Html) {
            self.watching |= declares_policy(attributes);
            return true;
        }
        self.watching
            && (matches!(local_name, "style" | "object" | "embed")
                || attributes.iter().any(|a| {
                    a.namespace.is_none()
                        && (matches!(&*a.local_name, "style" | "nonce")
                            || a.local_name.starts_with("on"))
                }))
    }

    pub(crate) fn log(&mut self, id: NodeId) {
        self.created.push(id);
    }

    pub(crate) fn forget(&mut self, id: NodeId) {
        if !self.refused.is_empty() {
            self.refused.remove(&id);
        }
        if !self.duplicates.is_empty() {
            self.duplicates.remove(&id);
        }
    }
}

impl Dom {
    /// Whether elements were created that a policy has to look at.
    pub fn has_policy_candidates(&self) -> bool {
        !self.policy.created.is_empty()
    }

    /// Takes the log of the new `meta` elements and, while a policy is
    /// watched for, the new elements with inline style or a nonce; oldest
    /// first. Some may be gone.
    pub fn take_policy_candidates(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.policy.created)
    }

    /// From now on, logs more than `meta` elements (see
    /// [`Dom::take_policy_candidates`]).
    pub fn watch_for_policies(&mut self) {
        self.policy.watching = true;
    }

    /// Notes that the tag of `element` had an attribute twice, if a policy
    /// may ask.
    pub fn note_duplicate_attributes(&mut self, element: NodeId) {
        if self.policy.watching {
            self.policy.duplicates.insert(element, ());
        }
    }

    /// Whether the tag of `element` had an attribute twice.
    pub fn had_duplicate_attributes(&self, element: NodeId) -> bool {
        self.policy.duplicates.contains_key(&element)
    }

    /// Refuses the inline style of `element`: that of a `style` element
    /// (`text` is `None`), until it is allowed again, or its `style`
    /// attribute while the value is `text`.
    pub fn refuse_style(&mut self, element: NodeId, text: Option<String>) {
        self.policy.refused.insert(element, text);
        self.set_inline_style(element, None);
        self.record_data_change(element);
    }

    /// Takes back [`Dom::refuse_style`].
    pub fn allow_style(&mut self, element: NodeId) {
        if self.policy.refused.remove(&element).is_some() {
            self.set_inline_style(element, None);
            self.record_data_change(element);
        }
    }

    /// Whether the `style` element `element` has no style sheet because a
    /// policy refused it.
    pub fn style_element_refused(&self, element: NodeId) -> bool {
        !self.policy.refused.is_empty() && matches!(self.policy.refused.get(&element), Some(None))
    }

    /// Whether the `style` attribute of `element`, whose value is `text`,
    /// was refused.
    pub fn style_attribute_refused(&self, element: NodeId, text: &str) -> bool {
        !self.policy.refused.is_empty()
            && matches!(self.policy.refused.get(&element), Some(Some(t)) if t == text)
    }
}
