//! `DOM`, `CSS` and `Overlay`, read-only (DEV-002 phase 1): the document
//! tree for the Elements panel (node ids per document, whitespace-only
//! text left out as Chrome does), outer HTML, selector queries, node
//! handles for the console, box models, computed styles and the inline
//! style. Matched rules, editing and highlighting come later.

use std::collections::{HashMap, HashSet};

use rustomium_dom::{Dom, NodeData, NodeId};
use serde_json::{Value, json};

use super::super::Renderer;
use super::Reply;

/// DOM node ids handed out to the frontend for the current document
/// (backend node ids are the same numbers).
#[derive(Debug, Default)]
pub(crate) struct NodeIds {
    to_id: HashMap<u64, u64>,
    to_node: HashMap<u64, u64>,
    next: u64,
    /// Nodes whose children the frontend has.
    children_sent: HashSet<u64>,
}

impl NodeIds {
    /// Forgets every id (a new document).
    pub(crate) fn clear(&mut self) {
        *self = NodeIds::default();
    }

    fn id(&mut self, node: NodeId) -> u64 {
        let bits = node.to_bits();
        if let Some(&id) = self.to_id.get(&bits) {
            return id;
        }
        self.next += 1;
        self.to_id.insert(bits, self.next);
        self.to_node.insert(self.next, bits);
        self.next
    }

    fn node(&self, id: u64) -> Option<NodeId> {
        self.to_node.get(&id).map(|b| NodeId::from_bits(*b))
    }
}

/// The children the frontend sees (no whitespace-only text).
fn children(dom: &Dom, node: NodeId) -> Vec<NodeId> {
    dom.children(node)
        .filter(|c| !matches!(dom.data(*c), NodeData::Text(t) if t.trim().is_empty()))
        .collect()
}

/// A `DOM.Node`; `depth` levels of children are included (-1: all).
fn node_json(dom: &Dom, ids: &mut NodeIds, node: NodeId, depth: i64, url: &str) -> Value {
    let id = ids.id(node);
    let kids = children(dom, node);
    let (node_type, name, local, value) = match dom.data(node) {
        NodeData::Element(e) => {
            let q = e.qualified_name();
            let name = if e.namespace == Some(rustomium_dom::Namespace::Html) {
                q.to_ascii_uppercase()
            } else {
                q.clone()
            };
            (1, name, e.local_name.to_string(), String::new())
        }
        NodeData::Text(t) => (3, "#text".into(), String::new(), t.clone()),
        NodeData::Comment(t) => (8, "#comment".into(), String::new(), t.clone()),
        NodeData::Document(_) => (9, "#document".into(), String::new(), String::new()),
        NodeData::DocumentType { name, .. } => (10, name.to_string(), String::new(), String::new()),
        NodeData::DocumentFragment { .. } => (
            11,
            "#document-fragment".into(),
            String::new(),
            String::new(),
        ),
        _ => (7, String::new(), String::new(), String::new()),
    };
    let mut j = json!({
        "nodeId": id,
        "backendNodeId": id,
        "nodeType": node_type,
        "nodeName": name,
        "localName": local,
        "nodeValue": value,
        "childNodeCount": kids.len(),
    });
    if let NodeData::Element(e) = dom.data(node) {
        let attrs: Vec<String> = e
            .attributes
            .iter()
            .flat_map(|a| [a.qualified_name(), a.value.to_string()])
            .collect();
        j["attributes"] = json!(attrs);
    }
    if let NodeData::DocumentType {
        public_id,
        system_id,
        ..
    } = dom.data(node)
    {
        j["publicId"] = json!(public_id.to_string());
        j["systemId"] = json!(system_id.to_string());
    }
    if matches!(dom.data(node), NodeData::Document(_)) {
        j["documentURL"] = json!(url);
        j["baseURL"] = json!(url);
        j["xmlVersion"] = json!("");
    }
    if depth != 0 {
        ids.children_sent.insert(id);
        let list: Vec<Value> = kids
            .iter()
            .map(|c| node_json(dom, ids, *c, depth - 1, url))
            .collect();
        j["children"] = Value::Array(list);
    }
    j
}

fn int(p: &Value, name: &str) -> Option<u64> {
    p.get(name).and_then(Value::as_u64)
}

fn no_node() -> (i64, String) {
    (-32000, "Could not find node with given id".into())
}

/// A quad (x1 y1 … x4 y4) of a rectangle.
fn quad(x: f64, y: f64, w: f64, h: f64) -> Value {
    json!([x, y, x + w, y, x + w, y + h, x, y + h])
}

/// The inline style (`style` attribute) as a `CSS.CSSStyle`.
fn inline_style(text: &str) -> Value {
    let props: Vec<Value> = text
        .split(';')
        .filter_map(|decl| {
            let (name, value) = decl.split_once(':')?;
            let (value, important) = match value.trim().strip_suffix("!important") {
                Some(v) => (v.trim(), true),
                None => (value.trim(), false),
            };
            Some(json!({
                "name": name.trim(),
                "value": value,
                "important": important,
                "implicit": false,
                "text": decl.trim(),
                "disabled": false,
            }))
        })
        .collect();
    json!({ "cssProperties": props, "shorthandEntries": [], "cssText": text })
}

impl Renderer {
    /// Ids of `node` and its ancestors' children, sending the frontend
    /// the ancestors' children it does not have yet (`DOM.setChildNodes`).
    fn push_path(&mut self, node: NodeId) -> Option<u64> {
        let url = self.doc.as_ref()?.url.href();
        let mut events = Vec::new();
        let id = {
            let doc = self.doc.as_ref()?;
            let (dom, _) = doc.dom()?;
            if !dom.contains(node) {
                return None;
            }
            let mut chain: Vec<NodeId> = dom.ancestors(node).collect();
            chain.reverse();
            let ids = &mut self.devtools.nodes;
            for a in chain {
                let aid = ids.id(a);
                if ids.children_sent.insert(aid) {
                    let nodes: Vec<Value> = children(&dom, a)
                        .iter()
                        .map(|c| node_json(&dom, ids, *c, 0, &url))
                        .collect();
                    events.push(json!({ "parentId": aid, "nodes": nodes }));
                }
            }
            ids.id(node)
        };
        for e in events {
            self.devtools_event(None, "DOM.setChildNodes", e);
        }
        Some(id)
    }

    /// The node a command names (`nodeId`, `backendNodeId` or `objectId`).
    fn param_node(&mut self, p: &Value) -> Option<NodeId> {
        if let Some(id) = int(p, "nodeId").or_else(|| int(p, "backendNodeId")) {
            return self.devtools.nodes.node(id);
        }
        let object = p.get("objectId")?.as_str()?.to_owned();
        let bits = self.doc.as_mut()?.with_page(|page| {
            page.devtools_task(|vm| Ok(rustomium_bindings::inspector::object_node(vm, &object)))
                .flatten()
        })??;
        Some(NodeId::from_bits(bits))
    }

    pub(super) fn devtools_dom(&mut self, method: &str, p: &Value) -> Reply {
        let Some(doc) = self.doc.as_ref() else {
            return Err((-32000, "The page has no document".into()));
        };
        let url = doc.url.href();
        match method {
            "DOM.getDocument" => {
                let depth = p.get("depth").and_then(Value::as_i64).unwrap_or(1);
                let doc = self.doc.as_ref().ok_or_else(no_node)?;
                let (dom, document) = doc.dom().ok_or_else(no_node)?;
                let ids = &mut self.devtools.nodes;
                ids.clear();
                Ok(json!({ "root": node_json(&dom, ids, document, depth.max(-1), &url) }))
            }
            "DOM.requestChildNodes" => {
                let id = int(p, "nodeId").ok_or_else(no_node)?;
                let depth = p.get("depth").and_then(Value::as_i64).unwrap_or(1);
                let node = self.devtools.nodes.node(id).ok_or_else(no_node)?;
                let nodes = {
                    let doc = self.doc.as_ref().ok_or_else(no_node)?;
                    let (dom, _) = doc.dom().ok_or_else(no_node)?;
                    if !dom.contains(node) {
                        return Err(no_node());
                    }
                    let ids = &mut self.devtools.nodes;
                    ids.children_sent.insert(id);
                    let depth = if depth < 0 { -1 } else { depth - 1 };
                    children(&dom, node)
                        .iter()
                        .map(|c| node_json(&dom, ids, *c, depth, &url))
                        .collect::<Vec<_>>()
                };
                self.devtools_event(
                    None,
                    "DOM.setChildNodes",
                    json!({ "parentId": id, "nodes": nodes }),
                );
                Ok(json!({}))
            }
            "DOM.describeNode" => {
                let node = self.param_node(p).ok_or_else(no_node)?;
                let depth = p.get("depth").and_then(Value::as_i64).unwrap_or(0);
                let doc = self.doc.as_ref().ok_or_else(no_node)?;
                let (dom, _) = doc.dom().ok_or_else(no_node)?;
                if !dom.contains(node) {
                    return Err(no_node());
                }
                Ok(json!({ "node": node_json(&dom, &mut self.devtools.nodes, node, depth, &url) }))
            }
            "DOM.getOuterHTML" => {
                let node = self.param_node(p).ok_or_else(no_node)?;
                let doc = self.doc.as_ref().ok_or_else(no_node)?;
                let (dom, _) = doc.dom().ok_or_else(no_node)?;
                if !dom.contains(node) {
                    return Err(no_node());
                }
                Ok(json!({ "outerHTML": rustomium_dom::serialize_node(&dom, node) }))
            }
            "DOM.querySelector" | "DOM.querySelectorAll" => {
                let all = method == "DOM.querySelectorAll";
                let node = self.param_node(p).ok_or_else(no_node)?;
                let selector = p
                    .get("selector")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let doc = self.doc.as_mut().ok_or_else(no_node)?;
                let found = doc
                    .with_page(|page| {
                        page.devtools_task(
                            |vm| match rustomium_bindings::inspector::query_selector(
                                vm,
                                node.to_bits(),
                                &selector,
                                all,
                            ) {
                                Ok(v) => Ok(Ok(v)),
                                Err(Ok(halt)) => Err(halt),
                                Err(Err(message)) => Ok(Err(message)),
                            },
                        )
                    })
                    .flatten()
                    .ok_or((
                        -32000,
                        "Selector queries need the page's scripts".to_owned(),
                    ))?
                    .map_err(|m| (-32000, m))?;
                let ids: Vec<u64> = found
                    .into_iter()
                    .filter_map(|n| self.push_path(NodeId::from_bits(n)))
                    .collect();
                if all {
                    Ok(json!({ "nodeIds": ids }))
                } else {
                    Ok(json!({ "nodeId": ids.first().copied().unwrap_or(0) }))
                }
            }
            "DOM.resolveNode" => {
                let node = self.param_node(p).ok_or_else(no_node)?;
                let group = p
                    .get("objectGroup")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let doc = self.doc.as_mut().ok_or_else(no_node)?;
                let object = doc
                    .with_page(|page| {
                        page.devtools_task(|vm| {
                            Ok(rustomium_bindings::inspector::node_object(
                                vm,
                                node.to_bits(),
                                group.as_deref(),
                            ))
                        })
                    })
                    .flatten()
                    .flatten()
                    .ok_or_else(no_node)?;
                Ok(json!({ "object": object }))
            }
            "DOM.requestNode" => {
                let node = self.param_node(p).ok_or_else(no_node)?;
                let id = self.push_path(node).ok_or_else(no_node)?;
                Ok(json!({ "nodeId": id }))
            }
            "DOM.pushNodesByBackendIdsToFrontend" => {
                let ids: Vec<u64> = p
                    .get("backendNodeIds")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_u64).collect())
                    .unwrap_or_default();
                let out: Vec<u64> = ids
                    .into_iter()
                    .map(|id| {
                        self.devtools
                            .nodes
                            .node(id)
                            .and_then(|n| self.push_path(n))
                            .unwrap_or(0)
                    })
                    .collect();
                Ok(json!({ "nodeIds": out }))
            }
            "DOM.getBoxModel" => {
                let node = self.param_node(p).ok_or_else(no_node)?;
                let doc = self.doc.as_ref().ok_or_else(no_node)?;
                let (dom, document) = doc.dom().ok_or_else(no_node)?;
                let m = doc
                    .engine
                    .borrow_mut()
                    .metrics(&dom, document, node)
                    .ok_or((-32000, "Could not compute box model.".to_owned()))?;
                let b = m
                    .border_boxes
                    .first()
                    .ok_or((-32000, "Could not compute box model.".to_owned()))?;
                let [bt, br, bb, bl] = m.border_widths;
                let pad = m.padding_box.unwrap_or(*b);
                Ok(json!({ "model": {
                    "content": quad(pad.x, pad.y, pad.width, pad.height),
                    "padding": quad(pad.x, pad.y, pad.width, pad.height),
                    "border": quad(b.x, b.y, b.width, b.height),
                    "margin": quad(b.x, b.y, b.width, b.height),
                    "width": b.width,
                    "height": b.height,
                    "borderWidths": [bt, br, bb, bl],
                }}))
            }
            "DOM.setInspectedNode"
            | "DOM.discardSearchResults"
            | "DOM.markUndoableState"
            | "DOM.hideHighlight"
            | "DOM.highlightNode"
            | "Overlay.enable"
            | "Overlay.disable"
            | "Overlay.highlightNode"
            | "Overlay.highlightRect"
            | "Overlay.highlightQuad"
            | "Overlay.hideHighlight"
            | "Overlay.setInspectMode"
            | "Overlay.setShowViewportSizeOnResize"
            | "Overlay.setShowGridOverlays"
            | "Overlay.setShowFlexOverlays"
            | "Overlay.setShowScrollSnapOverlays"
            | "Overlay.setShowContainerQueryOverlays"
            | "Overlay.setShowIsolatedElements"
            | "Overlay.setPausedInDebuggerMessage"
            | "CSS.trackComputedStyleUpdates"
            | "CSS.trackComputedStyleUpdatesForNode"
            | "CSS.setLocalFontsEnabled" => Ok(json!({})),
            "CSS.takeComputedStyleUpdates" => Ok(json!({ "nodeIds": [] })),
            "CSS.getPlatformFontsForNode" => Ok(json!({ "fonts": [] })),
            "CSS.getBackgroundColors" => Ok(json!({})),
            "CSS.getEnvironmentVariables" => Ok(json!({ "environmentVariables": {} })),
            "CSS.getComputedStyleForNode" => {
                let node = self.param_node(p).ok_or_else(no_node)?;
                let doc = self.doc.as_mut().ok_or_else(no_node)?;
                let props = doc
                    .with_page(|page| {
                        page.devtools_task(
                            |vm| match rustomium_bindings::inspector::computed_style(
                                vm,
                                node.to_bits(),
                            ) {
                                Ok(v) => Ok(Ok(v)),
                                Err(Ok(halt)) => Err(halt),
                                Err(Err(m)) => Ok(Err(m)),
                            },
                        )
                    })
                    .flatten()
                    .ok_or((-32000, "Computed styles need the page's scripts".to_owned()))?
                    .map_err(|m| (-32000, m))?;
                let list: Vec<Value> = props
                    .into_iter()
                    .map(|(name, value)| json!({ "name": name, "value": value }))
                    .collect();
                Ok(json!({ "computedStyle": list }))
            }
            "CSS.getMatchedStylesForNode" | "CSS.getInlineStylesForNode" => {
                let node = self.param_node(p).ok_or_else(no_node)?;
                let doc = self.doc.as_ref().ok_or_else(no_node)?;
                let (dom, _) = doc.dom().ok_or_else(no_node)?;
                if !dom.contains(node) {
                    return Err(no_node());
                }
                let style = dom
                    .get_attribute(node, "style")
                    .map(inline_style)
                    .unwrap_or_else(|| inline_style(""));
                if method == "CSS.getInlineStylesForNode" {
                    return Ok(json!({ "inlineStyle": style }));
                }
                Ok(json!({
                    "inlineStyle": style,
                    "matchedCSSRules": [],
                    "pseudoElements": [],
                    "inherited": [],
                    "inheritedPseudoElements": [],
                    "cssKeyframesRules": [],
                    "cssPositionTryRules": [],
                    "parentLayoutNodeId": null,
                }))
            }
            m => Err(super::not_found(m)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_styles() {
        let s = inline_style("color: red; margin:0 !important;");
        let props = s["cssProperties"].as_array().unwrap();
        assert_eq!(props.len(), 2);
        assert_eq!(props[0]["name"], "color");
        assert_eq!(props[0]["value"], "red");
        assert_eq!(props[1]["important"], true);
        assert_eq!(props[1]["value"], "0");
    }

    #[test]
    fn quads() {
        assert_eq!(
            quad(1.0, 2.0, 3.0, 4.0),
            json!([1.0, 2.0, 4.0, 2.0, 4.0, 6.0, 1.0, 6.0])
        );
    }
}
