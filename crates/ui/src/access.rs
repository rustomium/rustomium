//! The accessibility tree of the widget tree (AccessKit nodes) and actions
//! from assistive technologies.

use crate::tree::Ui;
use crate::widget::{Semantics, WidgetId};

/// First AccessKit node id of widgets: `UI_NODE_BASE | generation << 32 |
/// slot index` (a reused slot is a new node).
pub const UI_NODE_BASE: u64 = 1 << 62;

fn rect(r: rustomium_gfx::Rect) -> accesskit::Rect {
    accesskit::Rect {
        x0: f64::from(r.x0),
        y0: f64::from(r.y0),
        x1: f64::from(r.x1),
        y1: f64::from(r.y1),
    }
}

/// Builds the AccessKit node for a widget with semantics.
pub(crate) fn node_for(
    s: Semantics,
    bounds: rustomium_gfx::Rect,
    focusable: bool,
    interactive: bool,
) -> accesskit::Node {
    let mut n = accesskit::Node::new(s.role);
    n.set_bounds(rect(bounds));
    if let Some(l) = s.label {
        n.set_label(l);
    }
    if let Some(d) = s.description {
        n.set_description(d);
    }
    if let Some(v) = s.value {
        n.set_value(v);
    }
    if let Some(p) = s.placeholder {
        n.set_placeholder(p);
    }
    if let Some(k) = s.shortcut {
        n.set_keyboard_shortcut(k);
    }
    if s.disabled {
        n.set_disabled();
    }
    if let Some(sel) = s.selected {
        n.set_selected(sel);
    }
    if let Some(e) = s.expanded {
        n.set_expanded(e);
    }
    if let Some(t) = s.toggled {
        n.set_toggled(accesskit::Toggled::from(t));
    }
    if s.has_popup {
        n.set_has_popup(accesskit::HasPopup::Menu);
    }
    if s.modal {
        n.set_modal();
    }
    if focusable && !s.disabled {
        n.add_action(accesskit::Action::Focus);
    }
    if interactive && !s.disabled {
        n.add_action(accesskit::Action::Click);
        // Buttons opening a pop-up expand and collapse it.
        if s.expanded.is_some() && s.role == accesskit::Role::Button {
            n.add_action(if s.expanded == Some(true) {
                accesskit::Action::Collapse
            } else {
                accesskit::Action::Expand
            });
        }
    }
    if matches!(
        s.role,
        accesskit::Role::TextInput
            | accesskit::Role::SearchInput
            | accesskit::Role::EditableComboBox
    ) {
        n.add_action(accesskit::Action::SetValue);
    }
    n
}

impl Ui {
    /// The AccessKit node id of a widget.
    pub fn access_id(&self, id: WidgetId) -> accesskit::NodeId {
        accesskit::NodeId(
            UI_NODE_BASE | (u64::from(id.generation & 0x3fff_ffff) << 32) | u64::from(id.index),
        )
    }
}
