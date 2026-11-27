//! The accessibility tree of web content (FEA-020,
//! `docs/design-accessibility.md`).
//!
//! The renderer builds a tree of [`protocol::AxNode`]s from the DOM, the
//! computed styles and the layout ([`tree::build`], through the
//! [`AxSource`] trait), following HTML-AAM, WAI-ARIA 1.2 and accname 1.2:
//!
//! - [`role`]: explicit (`role`) and implicit (HTML-AAM) roles;
//! - [`name`]: accessible names and descriptions;
//! - [`tree`]: which nodes are exposed, their states, values, table
//!   positions, live regions and bounds;
//! - [`serialize`]: the renderer's incremental serializer (diffs against
//!   the last tree sent, live-region announcements);
//! - [`mirror`]: the browser's validating copy of a frame's tree, which
//!   repairs whatever a (possibly compromised) renderer sends before it is
//!   converted for the platform (AccessKit);
//! - [`protocol`]: the wire format.
//!
//! Nothing is computed until an assistive technology asks the browser for
//! the tree (`AxRequest::Enable`).

#![forbid(unsafe_code)]

pub mod bounds;
pub mod mirror;
pub mod name;
pub mod protocol;
pub mod role;
pub mod serialize;
pub mod tree;

#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::HashMap;

use rustomium_dom::{Dom, NodeId};

pub use protocol::{
    AxActionKind, AxAnnouncement, AxFlags, AxLive, AxNode, AxRect, AxRequest, AxRole, AxToggle,
    AxTreeUpdate,
};

/// How an element is displayed, as far as accessibility cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AxDisplay {
    /// `display: none`.
    None,
    /// `display: contents`.
    Contents,
    /// Inline-level (`inline`, `inline-block`, ...).
    Inline,
    /// Block-level and everything else (table parts, flex, grid, list items).
    Block,
}

/// The computed style facts the tree needs about an element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxStyle {
    /// `display`.
    pub display: AxDisplay,
    /// `visibility: visible`.
    pub visible: bool,
    /// The text of `::before` generated content.
    pub before: Option<String>,
    /// The text of `::after` generated content.
    pub after: Option<String>,
    /// A scroll container (`overflow` not `visible`/`clip`).
    pub scrollable: bool,
}

/// A frame shown by an `<iframe>` (or `<frame>`, `<object>`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AxFrame {
    /// An in-process document: its document node and the offset of its
    /// coordinates in the embedder's document (content-box origin minus the
    /// frame's scroll).
    Local {
        /// The frame's document.
        document: NodeId,
        /// The offset.
        offset: (f32, f32),
    },
    /// An out-of-process frame: its window id and the content-box origin
    /// in the embedder's document coordinates.
    Remote {
        /// The window id.
        window: u64,
        /// The origin.
        offset: (f32, f32),
    },
}

/// What the tree builder reads: DOM, styles, layout and focus.
pub trait AxSource {
    /// The DOM.
    fn dom(&self) -> &Dom;
    /// Style facts of `el`; `None` when it has no computed style (not
    /// rendered: inside `display: none`, or not in a styled document).
    fn style(&self, el: NodeId) -> Option<AxStyle>;
    /// The bounding box of a node (document coordinates of its document).
    fn bounds(&self, _node: NodeId) -> Option<AxRect> {
        None
    }
    /// The focused element of the top-level document (or of a frame).
    fn focused(&self) -> Option<NodeId> {
        None
    }
    /// The frame shown by a frame element.
    fn frame(&self, _el: NodeId) -> Option<AxFrame> {
        None
    }
    /// The absolute URL a link points to (default: its `href` as written).
    fn link_url(&self, el: NodeId) -> Option<String> {
        self.dom().get_attribute(el, "href").map(str::to_owned)
    }
    /// The title of a document.
    fn title(&self, document: NodeId) -> Option<String> {
        let dom = self.dom();
        let html = dom.document_element(document)?;
        let title = dom
            .descendants(html)
            .find(|&n| dom.is_html_element(n, "title"))?;
        dom.text_content(title)
    }
}

/// A computation over one [`AxSource`] with caches (id lookups, labels,
/// hidden states).
pub struct Cx<'a> {
    /// The source.
    pub src: &'a dyn AxSource,
    ids: RefCell<HashMap<NodeId, HashMap<String, NodeId>>>,
    labels: RefCell<HashMap<NodeId, HashMap<NodeId, Vec<NodeId>>>>,
    hidden: RefCell<HashMap<NodeId, bool>>,
}

impl std::fmt::Debug for Cx<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cx").finish_non_exhaustive()
    }
}

impl<'a> Cx<'a> {
    /// A context over `src`.
    pub fn new(src: &'a dyn AxSource) -> Cx<'a> {
        Cx {
            src,
            ids: RefCell::new(HashMap::new()),
            labels: RefCell::new(HashMap::new()),
            hidden: RefCell::new(HashMap::new()),
        }
    }

    /// The element with id `id` in the tree (document or shadow root) of
    /// `from` (`getElementById`: the first in tree order).
    pub fn element_by_id(&self, from: NodeId, id: &str) -> Option<NodeId> {
        let dom = self.src.dom();
        let root = dom.root(from);
        let mut ids = self.ids.borrow_mut();
        let index = ids.entry(root).or_insert_with(|| {
            let mut map = HashMap::new();
            for n in dom.descendants(root) {
                if let Some(v) = dom.get_attribute(n, "id")
                    && !v.is_empty()
                {
                    map.entry(v.to_owned()).or_insert(n);
                }
            }
            map
        });
        index.get(id).copied()
    }

    /// The `<label>`s of a labelable element.
    pub fn labels(&self, el: NodeId) -> Vec<NodeId> {
        let dom = self.src.dom();
        if !rustomium_forms::types::is_labelable(dom, el) {
            return Vec::new();
        }
        let root = dom.root(el);
        let mut all = self.labels.borrow_mut();
        let index = all.entry(root).or_insert_with(|| {
            let mut map: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
            for n in dom.descendants(root) {
                if dom.is_html_element(n, "label")
                    && let Some(c) = rustomium_forms::owner::labeled_control(dom, n)
                {
                    map.entry(c).or_default().push(n);
                }
            }
            map
        });
        index.get(&el).cloned().unwrap_or_default()
    }

    /// Whether `el` is excluded from the tree with its subtree: not
    /// rendered, `aria-hidden="true"`, `hidden`, `inert`, or a
    /// non-rendered element (`script`, `template`, ...) — itself or an
    /// ancestor.
    pub fn is_hidden(&self, el: NodeId) -> bool {
        if let Some(&h) = self.hidden.borrow().get(&el) {
            return h;
        }
        let dom = self.src.dom();
        let own = self.hidden_self(el);
        let h = own || dom.parent_element(el).is_some_and(|p| self.is_hidden(p));
        self.hidden.borrow_mut().insert(el, h);
        h
    }

    fn hidden_self(&self, el: NodeId) -> bool {
        let dom = self.src.dom();
        if dom.element(el).is_none() {
            return false;
        }
        if dom
            .get_attribute(el, "aria-hidden")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
        {
            return true;
        }
        if let Some(tag) = role::html_tag(self.src, el)
            && matches!(
                tag,
                "head"
                    | "script"
                    | "style"
                    | "template"
                    | "noscript"
                    | "title"
                    | "meta"
                    | "link"
                    | "base"
                    | "param"
                    | "source"
                    | "track"
            )
        {
            // `noscript` is shown when scripting is off.
            return tag != "noscript" || dom.scripting_enabled(dom.node_document(el));
        }
        if dom.is_inert(el) {
            return true;
        }
        match self.src.style(el) {
            None => true,
            Some(s) => s.display == AxDisplay::None,
        }
    }

    /// Whether `el` itself is visible (`visibility: visible`).
    pub fn is_visible(&self, el: NodeId) -> bool {
        self.src.style(el).is_some_and(|s| s.visible)
    }
}

/// The role `test_driver.get_computed_role(el)` reports (WPT).
pub fn computed_role(src: &dyn AxSource, el: NodeId) -> String {
    if src.dom().element(el).is_none() {
        return String::new();
    }
    let cx = Cx::new(src);
    let role = role::role_of(src, el);
    let role = tree::effective_role(&cx, el, role);
    role.as_str().to_owned()
}

/// The name `test_driver.get_computed_label(el)` reports (WPT).
pub fn computed_label(src: &dyn AxSource, el: NodeId) -> String {
    let cx = Cx::new(src);
    if cx.is_hidden(el) {
        return String::new();
    }
    name::name(&cx, el).0
}
