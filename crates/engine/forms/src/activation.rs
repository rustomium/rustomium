//! The legacy-pre-activation and legacy-canceled-activation behaviour of
//! checkboxes and radio buttons (HTML §4.10.5.1.15–16), shared by the
//! bindings (script-dispatched clicks) and the renderer (pages without
//! scripts).

use rustomium_dom::{Dom, NodeId};

use crate::types::{ControlKind, InputType, control_kind};
use crate::value;

/// State saved by [`pre_activate`] to undo a canceled activation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Saved {
    /// Previous checkedness (checkbox / radio).
    pub checked: Option<bool>,
    /// Previous indeterminate state (checkbox).
    pub indeterminate: bool,
    /// The radio that was checked before (radio).
    pub radio_previous: Option<NodeId>,
}

/// Toggles a checkbox or checks a radio before the `click` event is
/// dispatched.
pub fn pre_activate(dom: &mut Dom, el: NodeId) -> Saved {
    // (Disabled controls toggle too: real user clicks on them are never
    // dispatched, but a script-dispatched click event activates them.)
    let mut saved = Saved::default();
    match control_kind(dom, el) {
        Some(ControlKind::Input(InputType::Checkbox)) => {
            let c = value::checked(dom, el);
            saved.checked = Some(c);
            saved.indeterminate = value::indeterminate(dom, el);
            value::set_checked(dom, el, !c);
            dom.control_state_mut(el).indeterminate = false;
        }
        Some(ControlKind::Input(InputType::Radio)) => {
            saved.checked = Some(value::checked(dom, el));
            saved.radio_previous = value::radio_group(dom, el)
                .into_iter()
                .find(|&n| n != el && value::checked(dom, n));
            value::set_checked(dom, el, true);
        }
        _ => {}
    }
    saved
}

/// Restores the state saved by [`pre_activate`] (the click was canceled).
pub fn cancel(dom: &mut Dom, el: NodeId, saved: Saved) {
    if let Some(c) = saved.checked {
        value::set_checked(dom, el, c);
        if saved.indeterminate {
            dom.control_state_mut(el).indeterminate = true;
        }
    }
    if let Some(p) = saved.radio_previous {
        value::set_checked(dom, p, true);
    }
}

/// Whether the activation changed the control (fire `input`/`change`).
pub fn changed(dom: &Dom, el: NodeId, saved: &Saved) -> bool {
    saved.checked.is_some_and(|c| c != value::checked(dom, el))
}
