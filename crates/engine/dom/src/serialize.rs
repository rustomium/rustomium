//! HTML serialization.
//!
//! <https://html.spec.whatwg.org/multipage/parsing.html#serialising-html-fragments>

use crate::node::{Dom, Namespace, NodeData, NodeId};

/// Elements whose start tag is serialized without children or end tag.
const VOID: &[&str] = &[
    "area", "base", "basefont", "bgsound", "br", "col", "embed", "frame", "hr", "img", "input",
    "keygen", "link", "meta", "param", "source", "track", "wbr",
];

/// Parents whose Text children are serialized literally.
const RAW_TEXT_PARENTS: &[&str] = &[
    "style",
    "script",
    "xmp",
    "iframe",
    "noembed",
    "noframes",
    "plaintext",
];

fn serializes_as_void(dom: &Dom, id: NodeId) -> bool {
    dom.element(id)
        .is_some_and(|e| e.namespace == Some(Namespace::Html) && VOID.contains(&&*e.local_name))
}

fn escape(out: &mut String, s: &str, attribute_mode: bool) {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '\u{A0}' => out.push_str("&nbsp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attribute_mode => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
}

enum Work {
    Node(NodeId),
    EndTag(String),
    /// The `<template shadowrootmode>` start tag of a serialized shadow
    /// root.
    ShadowStart(NodeId),
}

/// Which shadow roots the serialization includes (`getHTML()` options).
#[derive(Debug, Clone, Copy, Default)]
struct ShadowOpts<'a> {
    /// `serializableShadowRoots`.
    serializable: bool,
    /// `shadowRoots`.
    roots: &'a [NodeId],
}

/// The HTML fragment serialization algorithm: serializes the children of
/// `node` (an Element, Document or DocumentFragment). For a `template`
/// element, its template contents are serialized. Shadow roots are not
/// supported yet.
pub fn serialize_children(dom: &Dom, node: NodeId) -> String {
    serialize_children_with(dom, node, ShadowOpts::default())
}

/// `getHTML(options)`: like [`serialize_children`], but shadow roots that
/// are serializable (with `serializable_shadow_roots`) or listed in
/// `shadow_roots` are serialized as declarative `<template
/// shadowrootmode>` elements.
///
/// <https://html.spec.whatwg.org/multipage/dynamic-markup-insertion.html#html-fragment-serialisation-algorithm>
pub fn serialize_children_with_shadow_roots(
    dom: &Dom,
    node: NodeId,
    serializable_shadow_roots: bool,
    shadow_roots: &[NodeId],
) -> String {
    serialize_children_with(
        dom,
        node,
        ShadowOpts {
            serializable: serializable_shadow_roots,
            roots: shadow_roots,
        },
    )
}

fn serialize_children_with(dom: &Dom, node: NodeId, opts: ShadowOpts<'_>) -> String {
    let mut out = String::new();
    if serializes_as_void(dom, node) {
        return out;
    }
    let mut work = Vec::new();
    push_children(dom, node, &mut work, opts);
    run(dom, &mut work, &mut out, opts);
    out
}

/// Serializes `node` itself (`outerHTML` for elements).
pub fn serialize_node(dom: &Dom, node: NodeId) -> String {
    let mut out = String::new();
    let mut work = vec![Work::Node(node)];
    run(dom, &mut work, &mut out, ShadowOpts::default());
    out
}

fn push_children(dom: &Dom, node: NodeId, work: &mut Vec<Work>, opts: ShadowOpts<'_>) {
    let parent = dom.template_contents(node).unwrap_or(node);
    for child in dom.children(parent).rev() {
        work.push(Work::Node(child));
    }
    if let Some(root) = dom.shadow_root(node)
        && let Some(data) = dom.shadow_root_data(root)
        && ((opts.serializable && data.serializable) || opts.roots.contains(&root))
    {
        work.push(Work::EndTag("template".to_owned()));
        for child in dom.children(root).rev() {
            work.push(Work::Node(child));
        }
        work.push(Work::ShadowStart(root));
    }
}

fn run(dom: &Dom, work: &mut Vec<Work>, out: &mut String, opts: ShadowOpts<'_>) {
    while let Some(item) = work.pop() {
        let id = match item {
            Work::EndTag(name) => {
                out.push_str("</");
                out.push_str(&name);
                out.push('>');
                continue;
            }
            Work::ShadowStart(root) => {
                if let Some(d) = dom.shadow_root_data(root) {
                    out.push_str("<template shadowrootmode=\"");
                    out.push_str(match d.mode {
                        crate::shadow::ShadowRootMode::Open => "open",
                        crate::shadow::ShadowRootMode::Closed => "closed",
                    });
                    out.push('"');
                    if d.delegates_focus {
                        out.push_str(" shadowrootdelegatesfocus=\"\"");
                    }
                    if d.serializable {
                        out.push_str(" shadowrootserializable=\"\"");
                    }
                    if d.clonable {
                        out.push_str(" shadowrootclonable=\"\"");
                    }
                    out.push('>');
                }
                continue;
            }
            Work::Node(id) => id,
        };
        match dom.data(id) {
            NodeData::Element(e) => {
                let tag_name = match e.namespace {
                    Some(Namespace::Html | Namespace::Svg | Namespace::MathMl) => {
                        e.local_name.to_string()
                    }
                    _ => e.qualified_name(),
                };
                out.push('<');
                out.push_str(&tag_name);
                for a in &e.attributes {
                    out.push(' ');
                    match &a.namespace {
                        None => out.push_str(&a.local_name),
                        Some(Namespace::Xml) => {
                            out.push_str("xml:");
                            out.push_str(&a.local_name);
                        }
                        Some(Namespace::Xmlns) if &*a.local_name == "xmlns" => {
                            out.push_str("xmlns")
                        }
                        Some(Namespace::Xmlns) => {
                            out.push_str("xmlns:");
                            out.push_str(&a.local_name);
                        }
                        Some(Namespace::XLink) => {
                            out.push_str("xlink:");
                            out.push_str(&a.local_name);
                        }
                        Some(_) => out.push_str(&a.qualified_name()),
                    }
                    out.push_str("=\"");
                    escape(out, &a.value, true);
                    out.push('"');
                }
                out.push('>');
                if serializes_as_void(dom, id) {
                    continue;
                }
                work.push(Work::EndTag(tag_name));
                push_children(dom, id, work, opts);
            }
            NodeData::Text(data) => {
                let literal = dom
                    .parent(id)
                    .and_then(|p| dom.element(p))
                    .is_some_and(|p| {
                        p.namespace == Some(Namespace::Html)
                            && (RAW_TEXT_PARENTS.contains(&&*p.local_name)
                                || (&*p.local_name == "noscript"
                                    && dom.scripting_enabled(dom.node_document(id))))
                    });
                if literal {
                    out.push_str(data);
                } else {
                    escape(out, data, false);
                }
            }
            NodeData::Comment(data) => {
                out.push_str("<!--");
                out.push_str(data);
                out.push_str("-->");
            }
            NodeData::ProcessingInstruction { target, data } => {
                out.push_str("<?");
                out.push_str(target);
                out.push(' ');
                out.push_str(data);
                out.push_str("?>");
            }
            NodeData::DocumentType { name, .. } => {
                out.push_str("<!DOCTYPE ");
                out.push_str(name);
                out.push('>');
            }
            NodeData::Document(_) | NodeData::DocumentFragment { .. } => {
                push_children(dom, id, work, opts);
            }
            NodeData::Attr(_) => {}
        }
    }
}
