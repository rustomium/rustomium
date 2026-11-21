//! Form actions the embedder triggers from user input (implicit
//! submission, label and button activation, reset) run inside the page so
//! that scripts see the `submit`, `reset`, `invalid` and `click` events.

use rustomium_dom::NodeId;

use crate::{Page, loader};

impl Page {
    /// `element.click()` (a synthetic click: activation behaviour of
    /// buttons, checkboxes, labels, links).
    pub fn click_element(&mut self, el: NodeId) {
        self.guard(|vm, s| {
            if !s_contains(vm, el) {
                return Ok(());
            }
            <rustomium_bindings::Imp as rustomium_bindings::generated::HTMLElementMethods>::click(
                vm, el,
            )?;
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// Implicit submission of `form` (Enter in one of its fields).
    pub fn implicit_submission(&mut self, form: NodeId) {
        self.guard(|vm, s| {
            if !s_contains(vm, form) {
                return Ok(());
            }
            rustomium_bindings::dom::forms::implicit_submission(vm, form)?;
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// Submits `form` as if by `requestSubmit(submitter)` (validation and
    /// the `submit` event included).
    pub fn request_submit(&mut self, form: NodeId, submitter: Option<NodeId>) {
        self.guard(|vm, s| {
            if !s_contains(vm, form) {
                return Ok(());
            }
            rustomium_bindings::dom::forms::submit_form(vm, form, submitter, false)?;
            loader::microtask_checkpoint(vm, s)
        });
    }
}

fn s_contains(vm: &oxide_js::vm::Vm, n: NodeId) -> bool {
    rustomium_bindings::state::env(vm).dom.borrow().contains(n)
}
