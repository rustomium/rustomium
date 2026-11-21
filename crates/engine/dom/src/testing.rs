//! Conformance hooks driven by `cargo xtask html5lib`.
//!
//! Tree-construction tests from html5lib-tests (maintained in WPT under
//! `html/syntax/parsing/resources/`) are run through the real DOM: the input
//! is parsed with [`crate::parse_document`] / [`crate::parse_fragment`] and
//! the result is dumped in the html5lib `#document` format.

use crate::html::{ParseOptions, parse_document, parse_fragment};
use crate::node::{Dom, Namespace, NodeData, NodeId};

/// Parses `input` as a document (or as a fragment when `fragment_context` is
/// given, e.g. `"td"` or `"svg path"`) and returns the tree serialized in the
/// html5lib-tests `#document` format: one node per line, each starting with
/// `"| "` and indented by two spaces per depth level, with no trailing newline.
pub fn tree_construction(input: &str, fragment_context: Option<&str>, scripting: bool) -> String {
    let mut dom = Dom::new();
    let root = match fragment_context {
        None => parse_document(
            &mut dom,
            input,
            ParseOptions {
                scripting,
                iframe_srcdoc: false,
            },
        ),
        Some(context) => {
            let document = dom.create_document();
            dom.set_scripting_enabled(document, scripting);
            let (namespace, local_name) = if let Some(name) = context.strip_prefix("svg ") {
                (Namespace::Svg, name)
            } else if let Some(name) = context.strip_prefix("math ") {
                (Namespace::MathMl, name)
            } else {
                (Namespace::Html, context)
            };
            let element =
                dom.create_element(document, Some(namespace), None, local_name, Vec::new());
            parse_fragment(&mut dom, element, input)
        }
    };
    dump(&dom, root)
}

/// Dumps the children of `root` in the html5lib-tests tree format.
pub fn dump(dom: &Dom, root: NodeId) -> String {
    let mut lines: Vec<String> = Vec::new();
    // (next node to print, depth); siblings are pushed lazily.
    let mut stack: Vec<(NodeId, usize)> = Vec::new();
    if let Some(first) = dom.first_child(root) {
        stack.push((first, 0));
    }
    while let Some((node, depth)) = stack.pop() {
        if let Some(next) = dom.next_sibling(node) {
            stack.push((next, depth));
        }
        let indent = "  ".repeat(depth);
        match dom.data(node) {
            NodeData::Element(e) => {
                let prefix = match e.namespace {
                    Some(Namespace::Svg) => "svg ",
                    Some(Namespace::MathMl) => "math ",
                    _ => "",
                };
                lines.push(format!("| {indent}<{prefix}{}>", e.local_name));
                let mut attributes: Vec<(String, &str)> = e
                    .attributes
                    .iter()
                    .map(|a| {
                        let name = match a.namespace {
                            Some(Namespace::XLink) => format!("xlink {}", a.local_name),
                            Some(Namespace::Xml) => format!("xml {}", a.local_name),
                            Some(Namespace::Xmlns) => format!("xmlns {}", a.local_name),
                            _ => a.local_name.to_string(),
                        };
                        (name, a.value.as_str())
                    })
                    .collect();
                attributes.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
                for (name, value) in attributes {
                    lines.push(format!("| {indent}  {name}=\"{value}\""));
                }
                if let Some(first) = dom.first_child(node) {
                    stack.push((first, depth + 1));
                }
                if let Some(contents) = e.template_contents {
                    lines.push(format!("| {indent}  content"));
                    if let Some(first) = dom.first_child(contents) {
                        stack.push((first, depth + 2));
                    }
                }
            }
            NodeData::Text(data) => lines.push(format!("| {indent}\"{data}\"")),
            NodeData::Comment(data) => lines.push(format!("| {indent}<!-- {data} -->")),
            NodeData::ProcessingInstruction { target, data } => {
                lines.push(format!("| {indent}<?{target} {data}?>"));
            }
            NodeData::DocumentType {
                name,
                public_id,
                system_id,
            } => {
                if public_id.is_empty() && system_id.is_empty() {
                    lines.push(format!("| {indent}<!DOCTYPE {name}>"));
                } else {
                    lines.push(format!(
                        "| {indent}<!DOCTYPE {name} \"{public_id}\" \"{system_id}\">"
                    ));
                }
            }
            NodeData::Document(_) | NodeData::DocumentFragment { .. } | NodeData::Attr(_) => {}
        }
    }
    lines.join("\n")
}
