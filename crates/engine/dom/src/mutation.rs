//! Tree mutation algorithms.
//!
//! <https://dom.spec.whatwg.org/#mutation-algorithms>
//!
//! Live ranges are updated in the linking primitives (see
//! [`crate::range`]); mutation observers, node iterators, slots and custom
//! element reactions are handled by the callers (the bindings).

use std::fmt;

use crate::node::{Dom, NodeData, NodeId, NodeType};

/// DOM exceptions raised by the mutation algorithms.
///
/// <https://webidl.spec.whatwg.org/#idl-DOMException-error-names>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DomException {
    /// "HierarchyRequestError": the operation would yield an incorrect node tree.
    HierarchyRequestError,
    /// "NotFoundError": the object can not be found here.
    NotFoundError,
    /// "NotSupportedError": the operation is not supported.
    NotSupportedError,
}

impl fmt::Display for DomException {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DomException::HierarchyRequestError => "HierarchyRequestError",
            DomException::NotFoundError => "NotFoundError",
            DomException::NotSupportedError => "NotSupportedError",
        })
    }
}

impl std::error::Error for DomException {}

use DomException::{HierarchyRequestError, NotFoundError};

impl Dom {
    fn is_character_data(&self, id: NodeId) -> bool {
        matches!(
            self.node_type(id),
            NodeType::Text | NodeType::Comment | NodeType::ProcessingInstruction
        )
    }

    fn fragment_host(&self, id: NodeId) -> Option<NodeId> {
        match self.data(id) {
            NodeData::DocumentFragment { host } => *host,
            _ => None,
        }
    }

    /// True if `ancestor` is a host-including inclusive ancestor of `node`.
    ///
    /// <https://dom.spec.whatwg.org/#concept-tree-host-including-inclusive-ancestor>
    pub fn is_host_including_inclusive_ancestor(&self, ancestor: NodeId, node: NodeId) -> bool {
        let mut cur = Some(node);
        while let Some(n) = cur {
            if n == ancestor {
                return true;
            }
            cur = self.parent(n).or_else(|| self.fragment_host(n));
        }
        false
    }

    fn has_element_child(&self, parent: NodeId) -> bool {
        self.children(parent)
            .any(|c| self.node_type(c) == NodeType::Element)
    }

    fn doctype_following(&self, child: NodeId) -> bool {
        let mut cur = self.next_sibling(child);
        while let Some(c) = cur {
            if self.node_type(c) == NodeType::DocumentType {
                return true;
            }
            cur = self.next_sibling(c);
        }
        false
    }

    fn element_preceding(&self, child: NodeId) -> bool {
        let mut cur = self.previous_sibling(child);
        while let Some(c) = cur {
            if self.node_type(c) == NodeType::Element {
                return true;
            }
            cur = self.previous_sibling(c);
        }
        false
    }

    /// Steps 1-5 shared by pre-insert and replace validity.
    fn check_common(
        &self,
        node: NodeId,
        parent: NodeId,
        child: Option<NodeId>,
    ) -> Result<(), DomException> {
        if !matches!(
            self.node_type(parent),
            NodeType::Document | NodeType::DocumentFragment | NodeType::Element
        ) {
            return Err(HierarchyRequestError);
        }
        if self.is_host_including_inclusive_ancestor(node, parent) {
            return Err(HierarchyRequestError);
        }
        if let Some(child) = child
            && self.parent(child) != Some(parent)
        {
            return Err(NotFoundError);
        }
        let node_type = self.node_type(node);
        if !matches!(
            node_type,
            NodeType::DocumentFragment | NodeType::DocumentType | NodeType::Element
        ) && !self.is_character_data(node)
        {
            return Err(HierarchyRequestError);
        }
        let parent_is_document = self.node_type(parent) == NodeType::Document;
        if (node_type == NodeType::Text && parent_is_document)
            || (node_type == NodeType::DocumentType && !parent_is_document)
        {
            return Err(HierarchyRequestError);
        }
        Ok(())
    }

    /// <https://dom.spec.whatwg.org/#concept-node-ensure-pre-insert-validity>
    pub fn ensure_pre_insert_validity(
        &self,
        node: NodeId,
        parent: NodeId,
        child: Option<NodeId>,
    ) -> Result<(), DomException> {
        self.check_common(node, parent, child)?;
        if self.node_type(parent) != NodeType::Document {
            return Ok(());
        }
        let child_is_doctype = child.is_some_and(|c| self.node_type(c) == NodeType::DocumentType);
        let bad = match self.node_type(node) {
            NodeType::DocumentFragment => {
                let elements = self.element_children(node).count();
                let has_text = self
                    .children(node)
                    .any(|c| self.node_type(c) == NodeType::Text);
                elements > 1
                    || has_text
                    || (elements == 1
                        && (self.has_element_child(parent)
                            || child_is_doctype
                            || child.is_some_and(|c| self.doctype_following(c))))
            }
            NodeType::Element => {
                self.has_element_child(parent)
                    || child_is_doctype
                    || child.is_some_and(|c| self.doctype_following(c))
            }
            NodeType::DocumentType => {
                self.doctype(parent).is_some()
                    || child.is_some_and(|c| self.element_preceding(c))
                    || (child.is_none() && self.has_element_child(parent))
            }
            _ => false,
        };
        if bad {
            Err(HierarchyRequestError)
        } else {
            Ok(())
        }
    }

    /// Inserts `node` into `parent` before `child` after validating.
    /// Returns `node`.
    ///
    /// <https://dom.spec.whatwg.org/#concept-node-pre-insert>
    pub fn pre_insert(
        &mut self,
        node: NodeId,
        parent: NodeId,
        child: Option<NodeId>,
    ) -> Result<NodeId, DomException> {
        self.ensure_pre_insert_validity(node, parent, child)?;
        let mut reference = child;
        if reference == Some(node) {
            reference = self.next_sibling(node);
        }
        self.insert(node, parent, reference);
        Ok(node)
    }

    /// `parent.appendChild(node)`.
    ///
    /// <https://dom.spec.whatwg.org/#dom-node-appendchild>
    pub fn append_child(&mut self, parent: NodeId, node: NodeId) -> Result<NodeId, DomException> {
        self.pre_insert(node, parent, None)
    }

    /// `parent.insertBefore(node, child)`.
    ///
    /// <https://dom.spec.whatwg.org/#dom-node-insertbefore>
    pub fn insert_before(
        &mut self,
        parent: NodeId,
        node: NodeId,
        child: Option<NodeId>,
    ) -> Result<NodeId, DomException> {
        self.pre_insert(node, parent, child)
    }

    /// The "insert" algorithm. Validity must already be ensured.
    ///
    /// <https://dom.spec.whatwg.org/#concept-node-insert>
    pub fn insert(&mut self, node: NodeId, parent: NodeId, child: Option<NodeId>) {
        let nodes: Vec<NodeId> = if self.node_type(node) == NodeType::DocumentFragment {
            let children: Vec<NodeId> = self.children(node).collect();
            for &c in &children {
                self.unlink(c);
            }
            children
        } else {
            vec![node]
        };
        let document = self.node_document(parent);
        for n in nodes {
            self.adopt(n, document);
            self.link_before(n, parent, child);
        }
    }

    /// `parent.replaceChild(node, child)`. Returns `child`.
    ///
    /// <https://dom.spec.whatwg.org/#concept-node-replace>
    pub fn replace_child(
        &mut self,
        parent: NodeId,
        node: NodeId,
        child: NodeId,
    ) -> Result<NodeId, DomException> {
        self.check_common(node, parent, Some(child))?;
        if self.node_type(parent) == NodeType::Document {
            let other_element_child = self.element_children(parent).any(|c| c != child);
            let bad = match self.node_type(node) {
                NodeType::DocumentFragment => {
                    let elements = self.element_children(node).count();
                    let has_text = self
                        .children(node)
                        .any(|c| self.node_type(c) == NodeType::Text);
                    elements > 1
                        || has_text
                        || (elements == 1 && (other_element_child || self.doctype_following(child)))
                }
                NodeType::Element => other_element_child || self.doctype_following(child),
                NodeType::DocumentType => {
                    self.children(parent)
                        .any(|c| c != child && self.node_type(c) == NodeType::DocumentType)
                        || self.element_preceding(child)
                }
                _ => false,
            };
            if bad {
                return Err(HierarchyRequestError);
            }
        }
        let mut reference = self.next_sibling(child);
        if reference == Some(node) {
            reference = self.next_sibling(node);
        }
        if self.parent(child).is_some() {
            self.remove(child);
        }
        self.insert(node, parent, reference);
        Ok(child)
    }

    /// `parent.removeChild(child)`. Returns `child`.
    ///
    /// <https://dom.spec.whatwg.org/#concept-node-pre-remove>
    pub fn remove_child(&mut self, parent: NodeId, child: NodeId) -> Result<NodeId, DomException> {
        if self.parent(child) != Some(parent) {
            return Err(NotFoundError);
        }
        self.remove(child);
        Ok(child)
    }

    /// The "remove" algorithm: detaches `node` from its parent (no-op if it
    /// has none). The node stays alive (it is owned by the arena until
    /// garbage collected).
    ///
    /// <https://dom.spec.whatwg.org/#concept-node-remove>
    pub fn remove(&mut self, node: NodeId) {
        self.unlink(node);
    }

    /// Adopts `node` (and its inclusive descendants) into `document`.
    /// Template contents are adopted into the new document's appropriate
    /// template contents owner document. Document nodes are left alone.
    ///
    /// <https://dom.spec.whatwg.org/#concept-node-adopt>
    pub fn adopt(&mut self, node: NodeId, document: NodeId) {
        if self.node_type(node) == NodeType::Document {
            return;
        }
        if self.parent(node).is_some() {
            self.remove(node);
        }
        let mut work = vec![(node, document)];
        while let Some((root, doc)) = work.pop() {
            if self.node_document(root) == doc {
                continue;
            }
            let all: Vec<NodeId> = self.descendants(root).collect();
            // (Each write below counts for the document the node leaves.)
            self.note_adopted_into(doc);
            for d in all {
                self.node_mut(d).node_document = doc;
                if let Some(contents) = self.template_contents(d) {
                    let owner = self.template_contents_owner_document(doc);
                    work.push((contents, owner));
                }
                if let Some(sr) = self.shadow_root(d) {
                    work.push((sr, doc));
                }
            }
        }
    }

    /// Links a detached `node` into `parent` before `child`.
    pub(crate) fn link_before(&mut self, node: NodeId, parent: NodeId, child: Option<NodeId>) {
        debug_assert!(self.parent(node).is_none());
        // Every node of a tree has the node document of its root: what
        // `Dom::document_version` relies on.
        debug_assert_eq!(self.node_document(node), self.node_document(parent));
        self.ranges_before_insert(parent, child);
        let prev = match child {
            Some(c) => self.previous_sibling(c),
            None => self.last_child(parent),
        };
        {
            let n = self.node_mut_unrecorded(node);
            n.parent = Some(parent);
            n.prev_sibling = prev;
            n.next_sibling = child;
        }
        match prev {
            Some(p) => self.node_mut_unrecorded(p).next_sibling = Some(node),
            None => self.node_mut_unrecorded(parent).first_child = Some(node),
        }
        match child {
            Some(c) => self.node_mut_unrecorded(c).prev_sibling = Some(node),
            None => self.node_mut_unrecorded(parent).last_child = Some(node),
        }
        self.node_mut_unrecorded(parent).child_count += 1;
        self.index_linked(node, parent, child.is_none());
        self.record_change(crate::node::DomChange::Children(parent));
        self.record_change(crate::node::DomChange::Inserted(node));
    }

    /// Detaches `node` from its parent.
    pub(crate) fn unlink(&mut self, node: NodeId) {
        if let Some(parent) = self.parent(node) {
            self.ranges_before_remove(node, parent);
        }
        let (parent, prev, next) = {
            let n = self.node_mut_unrecorded(node);
            let Some(parent) = n.parent.take() else {
                return;
            };
            (parent, n.prev_sibling.take(), n.next_sibling.take())
        };
        match prev {
            Some(p) => self.node_mut_unrecorded(p).next_sibling = next,
            None => self.node_mut_unrecorded(parent).first_child = next,
        }
        match next {
            Some(n) => self.node_mut_unrecorded(n).prev_sibling = prev,
            None => self.node_mut_unrecorded(parent).last_child = prev,
        }
        self.node_mut_unrecorded(parent).child_count -= 1;
        self.index_unlinked(node, parent, next.is_none());
        self.record_change(crate::node::DomChange::Children(parent));
        self.record_change(crate::node::DomChange::Removed { node, parent, next });
    }

    /// Frees `root` and all its inclusive descendants (and their template
    /// contents). Used for parser-internal temporary documents; general
    /// reclamation goes through [`Dom::collect_garbage`].
    pub(crate) fn free_subtree(&mut self, root: NodeId) {
        self.unlink(root);
        let mut work = vec![root];
        while let Some(r) = work.pop() {
            let all: Vec<NodeId> = self.descendants(r).collect();
            for d in all {
                if let Some(contents) = self.template_contents(d) {
                    work.push(contents);
                }
                self.free_node(d);
            }
        }
    }

    /// Clones `node` (and, with `subtree`, its descendants and template
    /// contents) into the node's node document. The copy has no parent.
    ///
    /// <https://dom.spec.whatwg.org/#concept-node-clone>
    pub fn clone_node(&mut self, node: NodeId, subtree: bool) -> NodeId {
        let document = self.node_document(node);
        let copy = self.shallow_clone(node, document);
        self.copy_control_state(node, copy);
        self.copy_is_value(node, copy);
        let mut work = Vec::new();
        if subtree {
            work.push((node, copy));
        } else {
            // A clonable shadow root is copied (with its children) even by
            // a shallow clone.
            self.clone_shadow_root(node, copy, &mut work);
        }
        self.clone_subtrees(work);
        copy
    }

    /// Clones a clonable shadow root of `src` onto `dst` (queuing its
    /// children for copying).
    fn clone_shadow_root(&mut self, src: NodeId, dst: NodeId, work: &mut Vec<(NodeId, NodeId)>) {
        let Some(root) = self.shadow_root(src) else {
            return;
        };
        let Some(data) = self.shadow_root_data(root).cloned() else {
            return;
        };
        if !data.clonable || self.shadow_root(dst).is_some() {
            return;
        }
        let new_root = self.attach_shadow_root(
            dst,
            crate::shadow::ShadowRootData {
                declarative: false,
                ..data
            },
        );
        work.push((root, new_root));
    }

    fn clone_subtrees(&mut self, mut work: Vec<(NodeId, NodeId)>) {
        while let Some((src, dst)) = work.pop() {
            self.clone_shadow_root(src, dst, &mut work);
            if let (Some(src_contents), Some(dst_contents)) =
                (self.template_contents(src), self.template_contents(dst))
            {
                work.push((src_contents, dst_contents));
            }
            let children: Vec<NodeId> = self.children(src).collect();
            let dst_document = self.node_document(dst);
            for child in children {
                let c = self.shallow_clone(child, dst_document);
                self.copy_control_state(child, c);
                self.copy_is_value(child, c);
                self.link_before(c, dst, None);
                work.push((child, c));
            }
        }
    }

    fn shallow_clone(&mut self, node: NodeId, document: NodeId) -> NodeId {
        match self.data(node).clone() {
            NodeData::Document(d) => {
                let doc = self.create_document();
                if let Some(data) = self.document_data_mut(doc) {
                    data.mode = d.mode;
                    data.scripting_enabled = d.scripting_enabled;
                    data.xml = d.xml;
                    data.content_type = d.content_type.clone();
                    data.url = d.url.clone();
                    data.fallback_base_url = d.fallback_base_url.clone();
                    data.xml_document_interface = d.xml_document_interface;
                    data.encoding = d.encoding;
                }
                doc
            }
            NodeData::DocumentType {
                name,
                public_id,
                system_id,
            } => self.create_document_type(document, &name, &public_id, &system_id),
            NodeData::DocumentFragment { .. } => self.create_document_fragment(document),
            NodeData::Element(e) => self.create_element(
                document,
                e.namespace,
                e.prefix.as_deref(),
                &e.local_name,
                e.attributes,
            ),
            NodeData::Text(data) => self.create_text(document, &data),
            NodeData::Comment(data) => self.create_comment(document, &data),
            NodeData::ProcessingInstruction { target, data } => {
                self.create_processing_instruction(document, &target, &data)
            }
            NodeData::Attr(a) => {
                let value = self.attr_value(node).unwrap_or_default();
                self.create_attr(
                    document,
                    a.namespace,
                    a.prefix.as_deref(),
                    &a.local_name,
                    &value,
                )
            }
        }
    }

    /// Replaces all children of `parent` with `node` (or with nothing).
    /// Validity must already be ensured.
    ///
    /// <https://dom.spec.whatwg.org/#concept-node-replace-all>
    pub fn replace_all(&mut self, node: Option<NodeId>, parent: NodeId) {
        while let Some(child) = self.first_child(parent) {
            self.remove(child);
        }
        if let Some(node) = node {
            self.insert(node, parent, None);
        }
    }

    /// True if the node's root is a document.
    ///
    /// <https://dom.spec.whatwg.org/#connected>
    pub fn is_connected(&self, node: NodeId) -> bool {
        self.node_type(self.shadow_including_root(node)) == NodeType::Document
    }
}
