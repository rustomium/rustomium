//! The top layer, popover and modal dialog state, and inertness.
//!
//! <https://fullscreen.spec.whatwg.org/#top-layer>,
//! <https://html.spec.whatwg.org/multipage/popover.html>,
//! <https://html.spec.whatwg.org/multipage/interaction.html#inert-subtrees>
//!
//! The bindings run the popover and dialog algorithms; this module keeps
//! the state that style (`:popover-open`, `:modal`), layout (top-layer
//! boxes) and hit testing (inertness) need. Every change bumps the DOM
//! version so the next layout restyles.

use std::collections::{HashMap, HashSet};

use crate::node::{Dom, NodeId};

/// Top-layer state of an arena.
#[derive(Debug, Default)]
pub(crate) struct TopLayerState {
    /// Elements in the top layer, bottom to top.
    stack: Vec<NodeId>,
    /// Popovers in the showing state.
    popovers: HashSet<NodeId>,
    /// The invokers of showing popovers (their implicit anchors, CSS
    /// Anchor Positioning 1 §2.1).
    invokers: HashMap<NodeId, NodeId>,
    /// Dialogs whose "is modal" flag is set.
    modal: HashSet<NodeId>,
    /// The fullscreen element (<https://fullscreen.spec.whatwg.org/>; one
    /// at a time, in the top-level document).
    fullscreen: Option<NodeId>,
    /// The video in Picture-in-Picture
    /// (<https://w3c.github.io/picture-in-picture/>; one per page).
    picture_in_picture: Option<NodeId>,
    /// The pointer lock target (<https://w3c.github.io/pointerlock/>; one
    /// at a time): mouse events go to it while the pointer is locked.
    pointer_lock: Option<NodeId>,
}

impl Dom {
    /// Whether a top-layer entry is still rendered: connected, and (for a
    /// modal dialog) still `open` (removing the attribute closes it).
    fn top_layer_live(&self, el: NodeId) -> bool {
        self.contains(el)
            && self.is_connected(el)
            && self.element(el).is_some_and(|e| {
                !(e.is_html("dialog")
                    && self.top_layer.modal.contains(&el)
                    && e.attribute("open").is_none())
            })
    }

    /// The top layer, bottom-most first.
    pub fn top_layer(&self) -> Vec<NodeId> {
        self.top_layer
            .stack
            .iter()
            .copied()
            .filter(|&e| self.top_layer_live(e))
            .collect()
    }

    /// Whether `el` is in the top layer.
    pub fn in_top_layer(&self, el: NodeId) -> bool {
        self.top_layer.stack.contains(&el) && self.top_layer_live(el)
    }

    /// Adds `el` to the top layer (moving it to the top if present).
    pub fn top_layer_add(&mut self, el: NodeId) {
        self.top_layer.stack.retain(|&e| e != el);
        self.top_layer.stack.push(el);
        self.bump_version();
    }

    /// Removes `el` from the top layer.
    pub fn top_layer_remove(&mut self, el: NodeId) {
        let before = self.top_layer.stack.len();
        self.top_layer.stack.retain(|&e| e != el);
        if self.top_layer.stack.len() != before {
            self.bump_version();
        }
    }

    /// Sets the popover showing state of `el` (`:popover-open`).
    pub fn set_popover_showing(&mut self, el: NodeId, showing: bool) {
        let changed = if showing {
            self.top_layer.popovers.insert(el)
        } else {
            self.top_layer.invokers.remove(&el);
            self.top_layer.popovers.remove(&el)
        };
        if changed {
            self.bump_version();
        }
    }

    /// Sets the invoker of the showing popover `el`.
    pub fn set_popover_invoker(&mut self, el: NodeId, invoker: Option<NodeId>) {
        let old = match invoker {
            Some(i) => self.top_layer.invokers.insert(el, i),
            None => self.top_layer.invokers.remove(&el),
        };
        if old != invoker {
            self.bump_version();
        }
    }

    /// The invoker of the showing popover `el`.
    pub fn popover_invoker(&self, el: NodeId) -> Option<NodeId> {
        self.top_layer.invokers.get(&el).copied()
    }

    /// Whether `el` is a showing popover.
    pub fn is_popover_showing(&self, el: NodeId) -> bool {
        self.top_layer.popovers.contains(&el)
    }

    /// Sets the "is modal" flag of dialog `el` (`:modal`).
    pub fn set_modal(&mut self, el: NodeId, modal: bool) {
        let changed = if modal {
            self.top_layer.modal.insert(el)
        } else {
            self.top_layer.modal.remove(&el)
        };
        if changed {
            self.bump_version();
        }
    }

    /// Sets the fullscreen element (`:fullscreen`); `None` leaves
    /// fullscreen.
    pub fn set_fullscreen_element(&mut self, el: Option<NodeId>) {
        if self.top_layer.fullscreen != el {
            self.top_layer.fullscreen = el;
            self.bump_version();
        }
    }

    /// The fullscreen element, if it is still connected.
    pub fn fullscreen_element(&self) -> Option<NodeId> {
        self.top_layer
            .fullscreen
            .filter(|&e| self.contains(e) && self.is_connected(e))
    }

    /// Whether `el` is the fullscreen element (`:fullscreen`).
    pub fn is_fullscreen(&self, el: NodeId) -> bool {
        self.top_layer.fullscreen == Some(el) && self.fullscreen_element().is_some()
    }

    /// Sets the video in Picture-in-Picture (`:picture-in-picture`).
    pub fn set_picture_in_picture_element(&mut self, el: Option<NodeId>) {
        if self.top_layer.picture_in_picture != el {
            self.top_layer.picture_in_picture = el;
            self.bump_version();
        }
    }

    /// Whether `el` is the video in Picture-in-Picture.
    pub fn is_picture_in_picture(&self, el: NodeId) -> bool {
        self.top_layer.picture_in_picture == Some(el)
    }

    /// Sets the pointer lock target; `None` unlocks.
    pub fn set_pointer_lock_element(&mut self, el: Option<NodeId>) {
        self.top_layer.pointer_lock = el;
    }

    /// The pointer lock target, if it is still connected.
    pub fn pointer_lock_element(&self) -> Option<NodeId> {
        self.top_layer
            .pointer_lock
            .filter(|&e| self.contains(e) && self.is_connected(e))
    }

    /// The pointer lock target as set, connected or not (to notice that
    /// it was removed).
    pub fn pointer_lock_target(&self) -> Option<NodeId> {
        self.top_layer.pointer_lock
    }

    /// Whether dialog `el` is modal.
    pub fn is_modal(&self, el: NodeId) -> bool {
        self.top_layer.modal.contains(&el) && self.top_layer_live(el)
    }

    /// Forgets top-layer state of nodes no longer connected (called by the
    /// bindings after removals). Returns the elements dropped.
    pub fn prune_top_layer(&mut self) -> Vec<NodeId> {
        let dead: Vec<NodeId> = self
            .top_layer
            .stack
            .iter()
            .chain(&self.top_layer.popovers)
            .chain(&self.top_layer.modal)
            .copied()
            .filter(|&n| !self.contains(n) || !self.is_connected(n))
            .collect();
        if dead.is_empty() {
            return dead;
        }
        let st = &mut self.top_layer;
        st.stack.retain(|n| !dead.contains(n));
        st.popovers.retain(|n| !dead.contains(n));
        st.modal.retain(|n| !dead.contains(n));
        self.bump_version();
        dead
    }

    /// The topmost modal dialog in the top layer of `document`, if any (it
    /// blocks the rest of the document).
    pub fn blocking_modal(&self, document: NodeId) -> Option<NodeId> {
        self.top_layer.stack.iter().rev().copied().find(|&e| {
            self.top_layer.modal.contains(&e)
                && self.top_layer_live(e)
                && self.node_document(e) == document
        })
    }

    /// Whether `node` is inert: inside an element with the `inert`
    /// attribute, or outside the blocking modal dialog of its document.
    ///
    /// <https://html.spec.whatwg.org/multipage/interaction.html#inert>
    pub fn is_inert(&self, node: NodeId) -> bool {
        if !self.contains(node) {
            return false;
        }
        let doc = self.node_document(node);
        let modal = self.blocking_modal(doc);
        let mut cur = Some(node);
        while let Some(n) = cur {
            if Some(n) == modal {
                return false;
            }
            if self.element(n).is_some_and(|e| {
                e.namespace == Some(crate::Namespace::Html) && e.attribute("inert").is_some()
            }) {
                return true;
            }
            cur = self.parent(n).or_else(|| self.shadow_host_of(n));
        }
        modal.is_some()
    }

    fn shadow_host_of(&self, n: NodeId) -> Option<NodeId> {
        if self.is_shadow_root(n) {
            self.shadow_host(n)
        } else {
            None
        }
    }
}
