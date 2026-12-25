//! Shadow trees, slots, the flat tree and custom element state.
//!
//! - **Shadow roots** (<https://dom.spec.whatwg.org/#shadow-trees>) are
//!   DocumentFragments whose `host` is their shadow host; their extra state
//!   ([`ShadowRootData`]) lives in a side table, like form control state.
//!   [`Dom::attach_shadow_root`] creates one; [`Dom::shadow_root`] finds a
//!   host's root.
//! - **Slots** (<https://dom.spec.whatwg.org/#shadow-tree-slots>): slot
//!   assignment is computed from the tree on demand ([`Dom::find_slot`],
//!   [`Dom::find_slottables`], [`Dom::find_flattened_slottables`]); manual
//!   assignments (`slot.assign()`) are stored.
//! - **The flat tree** (<https://drafts.csswg.org/css-scoping/#flat-tree>):
//!   [`Dom::flat_tree_children`] / [`Dom::flat_tree_parent`] are what style
//!   and layout traverse: a host's flat children are its shadow root's
//!   children; a slot's are its assigned nodes (or its own children as
//!   fallback content).
//! - **Custom element state** (<https://dom.spec.whatwg.org/#concept-element-custom-element-state>)
//!   and the `is` value of elements, used by `:defined` and by the custom
//!   element registry in the bindings.

use crate::node::{Dom, Namespace, NodeData, NodeId, NodeMap, NodeType};

/// A shadow root's mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShadowRootMode {
    /// `"open"`.
    Open,
    /// `"closed"`.
    Closed,
}

/// A shadow root's slot assignment mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SlotAssignmentMode {
    /// `"named"`: slottables are assigned by their `slot` attribute.
    #[default]
    Named,
    /// `"manual"`: slottables are assigned with `HTMLSlotElement.assign()`.
    Manual,
}

/// State of a shadow root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowRootData {
    /// The shadow host.
    pub host: NodeId,
    /// Mode.
    pub mode: ShadowRootMode,
    /// `delegatesFocus`.
    pub delegates_focus: bool,
    /// Slot assignment mode.
    pub slot_assignment: SlotAssignmentMode,
    /// `clonable`.
    pub clonable: bool,
    /// `serializable`.
    pub serializable: bool,
    /// Created by declarative shadow DOM (`<template shadowrootmode>`).
    pub declarative: bool,
    /// Available to element internals (`ElementInternals.shadowRoot`).
    pub available_to_element_internals: bool,
}

impl ShadowRootData {
    /// An open root with default options.
    pub fn new(host: NodeId, mode: ShadowRootMode) -> Self {
        Self {
            host,
            mode,
            delegates_focus: false,
            slot_assignment: SlotAssignmentMode::Named,
            clonable: false,
            serializable: false,
            declarative: false,
            available_to_element_internals: false,
        }
    }
}

/// An element's custom element state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CustomElementState {
    /// `"undefined"`: may become a custom element when defined.
    Undefined,
    /// `"failed"`: construction or upgrade failed.
    Failed,
    /// `"uncustomized"`: a normal element.
    #[default]
    Uncustomized,
    /// `"precustomized"`: being constructed.
    Precustomized,
    /// `"custom"`: an upgraded custom element.
    Custom,
}

/// Custom element data of an element.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CustomElementInfo {
    /// State.
    pub state: CustomElementState,
    /// The `is` value (customized built-in elements).
    pub is_value: Option<Box<str>>,
    /// An embedder-defined id of the element's custom element definition.
    pub definition: Option<u32>,
    /// The custom states of the element's `CustomStateSet`
    /// (`ElementInternals.states`, `:state()`).
    pub states: Vec<Box<str>>,
    /// The form-associated custom element's own data (`None`: the element
    /// is not one).
    pub form: Option<Box<FormAssociated>>,
}

/// What a form-associated custom element told its `ElementInternals`, and
/// what it was told last.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormAssociated {
    /// The submission value (`setFormValue()`).
    pub value: FormValue,
    /// The validity flags (`setValidity()`), in the order of
    /// `ValidityStateFlags`.
    pub validity: [bool; 10],
    /// The validation message.
    pub message: String,
    /// The element the message is shown at, if it is another one.
    pub anchor: Option<NodeId>,
    /// The form owner `formAssociatedCallback` was called with last.
    pub owner: Option<NodeId>,
    /// The state `formDisabledCallback` was called with last.
    pub disabled: bool,
}

/// The submission value of a form-associated custom element.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FormValue {
    /// Nothing is submitted.
    #[default]
    None,
    /// One entry, named by the element's `name` attribute.
    One(FormDatum),
    /// The entries of a `FormData`.
    Entries(Vec<(String, FormDatum)>),
}

/// The value of an entry of a [`FormValue`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormDatum {
    /// A string.
    Text(String),
    /// A file.
    File(crate::forms::SelectedFile),
}

/// Side tables for shadow roots, manual slot assignment and custom element
/// state.
#[derive(Debug, Default)]
pub(crate) struct ShadowStates {
    roots: NodeMap<ShadowRootData>,
    host_root: NodeMap<NodeId>,
    custom: NodeMap<CustomElementInfo>,
    /// Manually assigned nodes of slots (`slot.assign()`).
    manual: NodeMap<Vec<NodeId>>,
    /// Last observed assigned nodes per slot (for `slotchange`).
    assigned: NodeMap<Vec<NodeId>>,
    /// `adoptedStyleSheets` texts of documents and shadow roots, with
    /// their version (see [`Dom::adopted_sheets_version`]).
    adopted: NodeMap<(u64, Vec<String>)>,
    /// CSSOM-modified sheets of `<style>` elements: (text content the
    /// sheet was created from, current sheet text).
    cssom: NodeMap<(String, String)>,
    /// The text of the loaded stylesheet of `<link>` elements (their
    /// CSSOM rules), set by the embedder that loads them.
    link_sheets: NodeMap<String>,
    /// `<link>` elements whose `disabled` attribute was removed ("explicitly
    /// enabled"): an alternative style sheet applies then.
    enabled_links: NodeMap<()>,
    /// Changes with every change of `link_sheets` (caches of the CSSOM).
    link_sheets_epoch: u64,
    /// `CSS.registerProperty()` registrations of each document, in order.
    registered_properties: NodeMap<Vec<PropertyRegistrationText>>,
}

/// A `CSS.registerProperty()` registration as given (the style system
/// parses it; see [`Dom::register_property`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertyRegistrationText {
    /// The name (`--x`).
    pub name: String,
    /// The syntax string.
    pub syntax: String,
    /// Whether the property inherits.
    pub inherits: bool,
    /// The initial value's text.
    pub initial_value: Option<String>,
}

impl ShadowStates {
    pub(crate) fn remove(&mut self, id: NodeId) {
        // Called for every freed node: skip hashing for the (usually
        // empty) maps.
        fn take<V>(map: &mut NodeMap<V>, id: NodeId) -> Option<V> {
            if map.is_empty() {
                None
            } else {
                map.remove(&id)
            }
        }
        if let Some(r) = take(&mut self.roots, id) {
            self.host_root.remove(&r.host);
        }
        take(&mut self.custom, id);
        take(&mut self.cssom, id);
        take(&mut self.link_sheets, id);
        take(&mut self.enabled_links, id);
        take(&mut self.manual, id);
        take(&mut self.assigned, id);
        take(&mut self.adopted, id);
        take(&mut self.registered_properties, id);
    }
}

/// Iterator over flat-tree children ([`Dom::flat_children`]).
#[derive(Debug)]
pub enum FlatChildren<'a> {
    /// The DOM children.
    Dom(crate::node::Children<'a>),
    /// An explicit list (shadow root children or assigned nodes).
    List(std::vec::IntoIter<NodeId>),
}

impl Iterator for FlatChildren<'_> {
    type Item = NodeId;

    fn next(&mut self) -> Option<NodeId> {
        match self {
            FlatChildren::Dom(c) => c.next(),
            FlatChildren::List(l) => l.next(),
        }
    }
}

/// Whether `name` is a valid custom element name.
///
/// <https://html.spec.whatwg.org/multipage/custom-elements.html#valid-custom-element-name>
pub fn is_valid_custom_element_name(name: &str) -> bool {
    let mut chars = name.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_lowercase()) || !name.contains('-') {
        return false;
    }
    if name.chars().any(|c| c.is_ascii_uppercase()) {
        return false;
    }
    let pcen = |c: char| {
        matches!(c,
            '-' | '.' | '0'..='9' | '_' | 'a'..='z' | '\u{B7}'
            | '\u{C0}'..='\u{D6}' | '\u{D8}'..='\u{F6}' | '\u{F8}'..='\u{37D}'
            | '\u{37F}'..='\u{1FFF}' | '\u{200C}'..='\u{200D}' | '\u{203F}'..='\u{2040}'
            | '\u{2070}'..='\u{218F}' | '\u{2C00}'..='\u{2FEF}' | '\u{3001}'..='\u{D7FF}'
            | '\u{F900}'..='\u{FDCF}' | '\u{FDF0}'..='\u{FFFD}' | '\u{10000}'..='\u{EFFFF}')
    };
    if !chars.all(pcen) {
        return false;
    }
    !matches!(
        name,
        "annotation-xml"
            | "color-profile"
            | "font-face"
            | "font-face-src"
            | "font-face-uri"
            | "font-face-format"
            | "font-face-name"
            | "missing-glyph"
    )
}

impl Dom {
    // ------------------------------------------------------------------
    // Shadow roots
    // ------------------------------------------------------------------

    /// Creates a shadow root for `host` (the caller checked that `host` may
    /// have one) and returns it.
    pub fn attach_shadow_root(&mut self, host: NodeId, data: ShadowRootData) -> NodeId {
        let document = self.node_document(host);
        let root = self.create_document_fragment(document);
        if let NodeData::DocumentFragment { host: h } = self.data_mut(root) {
            *h = Some(host);
        }
        let data = ShadowRootData { host, ..data };
        self.shadow.roots.insert(root, data);
        self.shadow.host_root.insert(host, root);
        // The host's flat-tree children are now its shadow root's.
        self.record_children_change(host);
        root
    }

    /// Whether `el` may be a shadow host (`attachShadow()` step 2): an
    /// element in the HTML namespace that is a valid custom element name
    /// or one of the allowed built-in elements.
    ///
    /// <https://dom.spec.whatwg.org/#valid-shadow-host-name>
    pub fn valid_shadow_host(&self, el: NodeId) -> bool {
        let Some(e) = self.element(el) else {
            return false;
        };
        if e.namespace != Some(Namespace::Html) {
            return false;
        }
        matches!(
            &*e.local_name,
            "article"
                | "aside"
                | "blockquote"
                | "body"
                | "div"
                | "footer"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
                | "header"
                | "main"
                | "nav"
                | "p"
                | "section"
                | "span"
        ) || is_valid_custom_element_name(&e.local_name)
    }

    /// The shadow root of `host`, if it has one.
    pub fn shadow_root(&self, host: NodeId) -> Option<NodeId> {
        self.shadow.host_root.get(&host).copied()
    }

    /// Every shadow root in the arena (of any document, connected or
    /// not), in no particular order: finding the shadow roots of a
    /// document this way costs nothing for its other nodes.
    pub fn shadow_roots(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.shadow.roots.keys().copied()
    }

    /// Whether `id` is a shadow root.
    pub fn is_shadow_root(&self, id: NodeId) -> bool {
        self.shadow.roots.contains_key(&id)
    }

    /// The state of shadow root `root`.
    pub fn shadow_root_data(&self, root: NodeId) -> Option<&ShadowRootData> {
        self.shadow.roots.get(&root)
    }

    /// The state of shadow root `root`, mutably.
    pub fn shadow_root_data_mut(&mut self, root: NodeId) -> Option<&mut ShadowRootData> {
        // (Logged as a change of the host's flat-tree children: the mode
        // of slot assignment may change.)
        if let Some(host) = self.shadow_host(root) {
            self.record_children_change(host);
        } else {
            self.bump_version();
        }
        self.shadow.roots.get_mut(&root)
    }

    /// The host of shadow root `root`.
    pub fn shadow_host(&self, root: NodeId) -> Option<NodeId> {
        self.shadow.roots.get(&root).map(|d| d.host)
    }

    /// The shadow root containing `node` (its root, if that is a shadow
    /// root).
    pub fn containing_shadow_root(&self, node: NodeId) -> Option<NodeId> {
        let r = self.root(node);
        self.is_shadow_root(r).then_some(r)
    }

    /// Whether `node` is in a shadow tree.
    pub fn in_shadow_tree(&self, node: NodeId) -> bool {
        self.containing_shadow_root(node).is_some()
    }

    /// The shadow-including root of `node`.
    ///
    /// <https://dom.spec.whatwg.org/#concept-shadow-including-root>
    pub fn shadow_including_root(&self, node: NodeId) -> NodeId {
        let mut r = self.root(node);
        while let Some(h) = self.shadow_host(r) {
            r = self.root(h);
        }
        r
    }

    /// `getRootNode({composed})`.
    pub fn get_root_node(&self, node: NodeId, composed: bool) -> NodeId {
        if composed {
            self.shadow_including_root(node)
        } else {
            self.root(node)
        }
    }

    /// The parent of `node` for event paths and shadow-including
    /// traversal: its parent, or the host of a shadow root.
    pub fn parent_or_host(&self, node: NodeId) -> Option<NodeId> {
        self.parent(node).or_else(|| self.shadow_host(node))
    }

    /// Whether `ancestor` is a shadow-including inclusive ancestor of
    /// `node`.
    pub fn is_shadow_including_inclusive_ancestor(&self, ancestor: NodeId, node: NodeId) -> bool {
        let mut cur = Some(node);
        while let Some(n) = cur {
            if n == ancestor {
                return true;
            }
            cur = self.parent_or_host(n);
        }
        false
    }

    /// The shadow-including inclusive descendants of `root` in
    /// shadow-including tree order (a host's shadow root comes right after
    /// the host, before its children).
    pub fn shadow_including_descendants(&self, root: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            out.push(n);
            let mut kids: Vec<NodeId> = self.children(n).collect();
            kids.reverse();
            stack.extend(kids);
            if let Some(sr) = self.shadow_root(n) {
                stack.push(sr);
            }
        }
        out
    }

    /// Retargets `a` against `b`: the shadow-including ancestor of `a`
    /// (inclusive) whose root is a shadow-including inclusive ancestor of
    /// `b`'s position.
    ///
    /// <https://dom.spec.whatwg.org/#retarget>
    pub fn retarget(&self, a: NodeId, b: NodeId) -> NodeId {
        let mut a = a;
        loop {
            let root = self.root(a);
            let Some(host) = self.shadow_host(root) else {
                return a;
            };
            if self.is_shadow_including_inclusive_ancestor(root, b) {
                return a;
            }
            a = host;
        }
    }

    /// Whether `node` is closed-shadow-hidden from `other`.
    ///
    /// <https://dom.spec.whatwg.org/#concept-closed-shadow-hidden>
    pub fn is_closed_shadow_hidden(&self, node: NodeId, other: NodeId) -> bool {
        let mut a = node;
        loop {
            let root = self.root(a);
            let Some(data) = self.shadow_root_data(root) else {
                return false;
            };
            if self.is_shadow_including_inclusive_ancestor(root, other) {
                return false;
            }
            if data.mode == ShadowRootMode::Closed {
                return true;
            }
            a = data.host;
        }
    }

    // ------------------------------------------------------------------
    // Slots
    // ------------------------------------------------------------------

    /// Whether `node` is a slot: an HTML `slot` element in a shadow tree.
    pub fn is_slot(&self, node: NodeId) -> bool {
        self.contains(node) && self.is_html_element(node, "slot") && self.in_shadow_tree(node)
    }

    /// A slot's name (its `name` attribute, or the empty string).
    pub fn slot_name(&self, slot: NodeId) -> &str {
        self.element(slot)
            .and_then(|e| e.attribute_ns(None, "name"))
            .unwrap_or("")
    }

    /// Whether `node` is a slottable (an element or a Text node).
    pub fn is_slottable(&self, node: NodeId) -> bool {
        matches!(self.node_type(node), NodeType::Element | NodeType::Text)
    }

    /// A slottable's name (its `slot` attribute, or the empty string).
    pub fn slottable_name(&self, node: NodeId) -> &str {
        self.element(node)
            .and_then(|e| e.attribute_ns(None, "slot"))
            .unwrap_or("")
    }

    /// The slots of shadow root `root` in tree order.
    pub fn slots_in(&self, root: NodeId) -> Vec<NodeId> {
        self.descendants(root)
            .filter(|&n| self.is_html_element(n, "slot"))
            .collect()
    }

    /// "Find a slot" for `slottable`.
    ///
    /// <https://dom.spec.whatwg.org/#find-a-slot>
    pub fn find_slot(&self, slottable: NodeId, open: bool) -> Option<NodeId> {
        let parent = self.parent(slottable)?;
        let root = self.shadow_root(parent)?;
        let data = self.shadow_root_data(root)?;
        if open && data.mode != ShadowRootMode::Open {
            return None;
        }
        if data.slot_assignment == SlotAssignmentMode::Manual {
            return self
                .slots_in(root)
                .into_iter()
                .find(|s| self.manual_assigned(*s).contains(&slottable));
        }
        let name = self.slottable_name(slottable);
        self.descendants(root)
            .find(|&n| self.is_html_element(n, "slot") && self.slot_name(n) == name)
    }

    fn manual_assigned(&self, slot: NodeId) -> &[NodeId] {
        self.shadow.manual.get(&slot).map_or(&[], Vec::as_slice)
    }

    /// The nodes passed to `slot.assign()` (in order).
    pub fn manually_assigned_nodes(&self, slot: NodeId) -> Vec<NodeId> {
        self.manual_assigned(slot).to_vec()
    }

    /// Sets the manually assigned nodes of `slot` (removing them from any
    /// other slot's manual assignment).
    pub fn set_manually_assigned_nodes(&mut self, slot: NodeId, nodes: Vec<NodeId>) {
        // The hosts whose slots' assignments change: their flat-tree
        // children change (logged as such, not a reset of the change log).
        let mut touched = vec![slot];
        for (s, v) in self.shadow.manual.iter_mut() {
            if *s != slot {
                let before = v.len();
                v.retain(|n| !nodes.contains(n));
                if v.len() != before {
                    touched.push(*s);
                }
            }
        }
        self.shadow.manual.insert(slot, nodes);
        let mut hosts: Vec<NodeId> = touched
            .into_iter()
            .filter(|&s| self.contains(s))
            .filter_map(|s| self.containing_shadow_root(s))
            .filter_map(|r| self.shadow_host(r))
            .collect();
        hosts.sort_unstable_by_key(|h| (h.index(), h.generation()));
        hosts.dedup();
        if hosts.is_empty() {
            // (A slot outside any shadow tree assigns nothing.)
            self.note_invisible_change();
        }
        for h in hosts {
            self.record_children_change(h);
        }
    }

    /// "Find slottables" for `slot`.
    ///
    /// <https://dom.spec.whatwg.org/#find-slottables>
    pub fn find_slottables(&self, slot: NodeId) -> Vec<NodeId> {
        let Some(root) = self.containing_shadow_root(slot) else {
            return Vec::new();
        };
        let Some(data) = self.shadow_root_data(root) else {
            return Vec::new();
        };
        let host = data.host;
        if data.slot_assignment == SlotAssignmentMode::Manual {
            return self
                .manual_assigned(slot)
                .iter()
                .copied()
                .filter(|&n| self.contains(n) && self.parent(n) == Some(host))
                .collect();
        }
        if !self.is_html_element(slot, "slot") {
            return Vec::new();
        }
        // The first slot with the slot's name wins.
        let name = self.slot_name(slot);
        let first = self
            .descendants(root)
            .find(|&n| self.is_html_element(n, "slot") && self.slot_name(n) == name);
        if first != Some(slot) {
            return Vec::new();
        }
        self.children(host)
            .filter(|&c| self.is_slottable(c) && self.slottable_name(c) == name)
            .collect()
    }

    /// "Find flattened slottables" for `slot`.
    ///
    /// <https://dom.spec.whatwg.org/#find-flattened-slottables>
    pub fn find_flattened_slottables(&self, slot: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        self.flatten_into(slot, &mut out, 0);
        out
    }

    fn flatten_into(&self, slot: NodeId, out: &mut Vec<NodeId>, depth: u32) {
        if !self.in_shadow_tree(slot) || depth > 64 {
            return;
        }
        let mut slottables = self.find_slottables(slot);
        if slottables.is_empty() {
            slottables = self
                .children(slot)
                .filter(|&c| self.is_slottable(c))
                .collect();
        }
        for n in slottables {
            if self.is_slot(n) {
                self.flatten_into(n, out, depth + 1);
            } else {
                out.push(n);
            }
        }
    }

    /// The assigned slot of `slottable` (`assignedSlot` without the
    /// open-only restriction).
    pub fn assigned_slot(&self, slottable: NodeId) -> Option<NodeId> {
        let slot = self.find_slot(slottable, false)?;
        self.find_slottables(slot)
            .contains(&slottable)
            .then_some(slot)
    }

    /// The assigned nodes recorded for `slot` by the last
    /// [`Dom::update_slot_assignment`].
    pub fn recorded_assigned_nodes(&self, slot: NodeId) -> &[NodeId] {
        self.shadow.assigned.get(&slot).map_or(&[], Vec::as_slice)
    }

    /// Recomputes the assigned nodes of every slot in shadow root `root`
    /// and returns the slots whose assignment changed since the last call
    /// (they get a `slotchange` event).
    pub fn update_slot_assignment(&mut self, root: NodeId) -> Vec<NodeId> {
        let mut changed = Vec::new();
        if !self.is_shadow_root(root) {
            return changed;
        }
        for slot in self.slots_in(root) {
            let now = self.find_slottables(slot);
            let before = self.shadow.assigned.get(&slot);
            if before.map_or(!now.is_empty(), |b| *b != now) {
                changed.push(slot);
            }
            self.shadow.assigned.insert(slot, now);
        }
        changed
    }

    /// Forgets the recorded assignment of a slot that left its shadow tree
    /// and returns whether it had assigned nodes.
    pub fn clear_slot_assignment(&mut self, slot: NodeId) -> bool {
        self.shadow
            .assigned
            .remove(&slot)
            .is_some_and(|v| !v.is_empty())
    }

    // ------------------------------------------------------------------
    // The flat tree
    // ------------------------------------------------------------------

    /// The children of `node` in the flat tree.
    ///
    /// <https://drafts.csswg.org/css-scoping/#flat-tree>
    pub fn flat_tree_children(&self, node: NodeId) -> Vec<NodeId> {
        if let Some(root) = self.shadow_root(node) {
            return self.children(root).collect();
        }
        if self.is_slot(node) {
            let assigned = self.find_slottables(node);
            if !assigned.is_empty() {
                return assigned;
            }
        }
        self.children(node).collect()
    }

    /// Iterates the children of `node` in the flat tree (no allocation
    /// unless `node` is a shadow host or a slot with assigned nodes).
    pub fn flat_children(&self, node: NodeId) -> FlatChildren<'_> {
        if self.has_flat_tree_override(node) {
            FlatChildren::List(self.flat_tree_children(node).into_iter())
        } else {
            FlatChildren::Dom(self.children(node))
        }
    }

    /// Whether `node`'s flat-tree children differ from its DOM children
    /// (it is a shadow host or a slot with assigned nodes).
    pub fn has_flat_tree_override(&self, node: NodeId) -> bool {
        if self.shadow.roots.is_empty() {
            return false;
        }
        self.shadow_root(node).is_some()
            || (self.is_slot(node) && !self.find_slottables(node).is_empty())
    }

    /// The parent of `node` in the flat tree.
    pub fn flat_tree_parent(&self, node: NodeId) -> Option<NodeId> {
        let parent = self.parent(node)?;
        if !self.shadow.roots.is_empty() {
            if let Some(slot) = self.assigned_slot(node) {
                return Some(slot);
            }
            if self.shadow_root(parent).is_some() {
                // A host's light child that is not assigned is not in the
                // flat tree.
                return None;
            }
            if let Some(host) = self.shadow_host(parent) {
                return Some(host);
            }
            if self.is_slot(parent) && !self.find_slottables(parent).is_empty() {
                // Fallback content of a slot with assigned nodes.
                return None;
            }
        }
        Some(parent)
    }

    /// Whether any shadow root exists in the arena (fast path for
    /// traversals).
    pub fn has_shadow_roots(&self) -> bool {
        !self.shadow.roots.is_empty()
    }

    /// The CSS texts of the `adoptedStyleSheets` of a document or shadow
    /// root, in order.
    pub fn adopted_style_sheets(&self, root: NodeId) -> &[String] {
        self.shadow
            .adopted
            .get(&root)
            .map_or(&[], |a| a.1.as_slice())
    }

    /// Identifies the texts of [`Dom::adopted_style_sheets`]: 0 without
    /// any, else a number no other list had (of any DOM).
    pub fn adopted_sheets_version(&self, root: NodeId) -> u64 {
        self.shadow.adopted.get(&root).map_or(0, |a| a.0)
    }

    /// The CSSOM text of a `<style>` element whose sheet was modified with
    /// `insertRule()` / `deleteRule()`, valid while the element's text
    /// content is still `base` (replacing the text replaces the sheet).
    pub fn style_cssom_text(&self, style: NodeId, base: &str) -> Option<&str> {
        self.shadow
            .cssom
            .get(&style)
            .filter(|(b, _)| b == base)
            .map(|(_, t)| t.as_str())
    }

    /// Records (or clears) the CSSOM text of a `<style>` element's sheet
    /// (see [`Dom::style_cssom_text`]).
    pub fn set_style_cssom_text(&mut self, style: NodeId, sheet: Option<(String, String)>) {
        match sheet {
            Some(v) => self.shadow.cssom.insert(style, v),
            None => self.shadow.cssom.remove(&style),
        };
        // Like a change of its text: consumers see which sheet changed
        // (style resolution then restyles only what its changed rules
        // match) instead of losing the change log.
        self.record_data_change(style);
    }

    /// The text of the stylesheet loaded for the `<link>` element `link`
    /// (`None`: none loaded, or it failed).
    pub fn link_sheet_text(&self, link: NodeId) -> Option<&str> {
        self.shadow.link_sheets.get(&link).map(String::as_str)
    }

    /// Records (or clears) the stylesheet text of a `<link>` element (see
    /// [`Dom::link_sheet_text`]). Its rules reach the style system through
    /// the embedder, not through the DOM: this is what the CSSOM shows.
    pub fn set_link_sheet_text(&mut self, link: NodeId, text: Option<String>) {
        match text {
            Some(t) => self.shadow.link_sheets.insert(link, t),
            None => self.shadow.link_sheets.remove(&link),
        };
        self.shadow.link_sheets_epoch += 1;
    }

    /// Records that the `disabled` attribute of the `<link>` element `link`
    /// was removed.
    pub fn set_link_enabled(&mut self, link: NodeId) {
        self.shadow.enabled_links.insert(link, ());
    }

    /// Whether the `<link>` element `link` asks for a style sheet to load:
    /// not while it is `disabled`, nor for an alternative one unless it was
    /// explicitly enabled.
    /// <https://html.spec.whatwg.org/multipage/links.html#link-type-stylesheet>
    pub fn link_wants_sheet(&self, link: NodeId) -> bool {
        let Some(e) = self.element(link) else {
            return false;
        };
        let rel = e.attribute("rel").unwrap_or("");
        let has = |token: &str| {
            rel.split_ascii_whitespace()
                .any(|r| r.eq_ignore_ascii_case(token))
        };
        has("stylesheet")
            && e.attribute("disabled").is_none()
            && (!has("alternate") || self.shadow.enabled_links.contains_key(&link))
    }

    /// Changes with every [`Dom::set_link_sheet_text`].
    pub fn link_sheets_epoch(&self) -> u64 {
        self.shadow.link_sheets_epoch
    }

    /// The `CSS.registerProperty()` registrations of `document`, in order.
    pub fn registered_properties(&self, document: NodeId) -> &[PropertyRegistrationText] {
        self.shadow
            .registered_properties
            .get(&document)
            .map_or(&[], Vec::as_slice)
    }

    /// Records a `CSS.registerProperty()` registration (validated by the
    /// caller). Returns `false`, changing nothing, when the name is
    /// already registered.
    pub fn register_property(
        &mut self,
        document: NodeId,
        registration: PropertyRegistrationText,
    ) -> bool {
        let list = self
            .shadow
            .registered_properties
            .entry(document)
            .or_default();
        if list.iter().any(|r| r.name == registration.name) {
            return false;
        }
        list.push(registration);
        // Every element's style may change.
        self.record_data_change(document);
        true
    }

    /// Sets the `adoptedStyleSheets` texts of a document or shadow root.
    pub fn set_adopted_style_sheets(&mut self, root: NodeId, sheets: Vec<String>) {
        if sheets.is_empty() {
            self.shadow.adopted.remove(&root);
        } else {
            static VERSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            let version = VERSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.shadow.adopted.insert(root, (version, sheets));
        }
        self.record_data_change(root);
    }

    // ------------------------------------------------------------------
    // Custom element state
    // ------------------------------------------------------------------

    /// Custom element data of `el`.
    pub fn custom_element_info(&self, el: NodeId) -> Option<&CustomElementInfo> {
        self.shadow.custom.get(&el)
    }

    /// Custom element data of `el`, mutably (created on first use). Logged
    /// as a change of `el` (its state may change what `:defined` matches).
    pub fn custom_element_info_mut(&mut self, el: NodeId) -> &mut CustomElementInfo {
        self.record_data_change(el);
        self.shadow.custom.entry(el).or_default()
    }

    /// The custom element state of `el`.
    pub fn custom_element_state(&self, el: NodeId) -> CustomElementState {
        self.shadow
            .custom
            .get(&el)
            .map_or(CustomElementState::Uncustomized, |c| c.state)
    }

    /// Sets the custom element state of `el`.
    pub fn set_custom_element_state(&mut self, el: NodeId, state: CustomElementState) {
        self.custom_element_info_mut(el).state = state;
    }

    /// The `is` value of `el`.
    pub fn is_value(&self, el: NodeId) -> Option<&str> {
        self.shadow
            .custom
            .get(&el)
            .and_then(|c| c.is_value.as_deref())
    }

    /// Whether `el`'s custom state set holds `state` (`:state()`).
    pub fn has_custom_state(&self, el: NodeId, state: &str) -> bool {
        self.shadow
            .custom
            .get(&el)
            .is_some_and(|c| c.states.iter().any(|s| &**s == state))
    }

    /// Replaces the custom states of `el` (its `CustomStateSet` changed).
    pub fn set_custom_states(&mut self, el: NodeId, states: Vec<Box<str>>) {
        if self
            .shadow
            .custom
            .get(&el)
            .is_some_and(|c| c.states == states)
        {
            return;
        }
        self.custom_element_info_mut(el).states = states;
    }

    /// The data of the form-associated custom element `el` (`None`: it is
    /// not one).
    pub fn form_associated(&self, el: NodeId) -> Option<&FormAssociated> {
        self.shadow.custom.get(&el)?.form.as_deref()
    }

    /// Whether `el` is defined (`:defined`): its state is "custom" or
    /// "uncustomized".
    pub fn is_defined(&self, el: NodeId) -> bool {
        matches!(
            self.custom_element_state(el),
            CustomElementState::Custom | CustomElementState::Uncustomized
        )
    }

    /// Clone steps: the copy gets the original's `is` value.
    pub(crate) fn copy_is_value(&mut self, from: NodeId, to: NodeId) {
        let Some(is) = self.is_value(from).map(Box::<str>::from) else {
            return;
        };
        let info = self.shadow.custom.entry(to).or_default();
        info.is_value = Some(is);
        info.state = CustomElementState::Undefined;
    }

    /// Sets the initial custom element state of a newly created element
    /// (`"undefined"` for HTML elements with a valid custom element name or
    /// an `is` value).
    pub(crate) fn init_custom_element_state(&mut self, el: NodeId, is_value: Option<&str>) {
        let undefined = match self.element(el) {
            Some(e) if e.namespace == Some(Namespace::Html) => {
                is_value.is_some() || is_valid_custom_element_name(&e.local_name)
            }
            _ => false,
        };
        if undefined {
            self.shadow.custom.insert(
                el,
                CustomElementInfo {
                    state: CustomElementState::Undefined,
                    is_value: is_value.map(Into::into),
                    definition: None,
                    states: Vec::new(),
                    form: None,
                },
            );
        }
    }
}
