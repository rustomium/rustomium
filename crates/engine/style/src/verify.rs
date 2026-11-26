//! Checking incremental restyles against full ones (a debugging aid).
//!
//! An incremental restyle ([`crate::Stylist::resolve_incremental`]) must
//! give exactly the styles a full resolve gives. [`compare_styles`] finds
//! the elements (and pseudo-elements) where two resolves of the same
//! document differ and which properties differ, and [`ChangeJournal`]
//! describes the DOM changes behind a restyle (attribute and class changes
//! with their old and new values, insertions, text). The renderer's
//! `RUSTOMIUM_VERIFY_STYLE=1` mode and the test runners' `--verify-style`
//! options build their reports from these; nothing here runs otherwise.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use rustomium_dom::{Dom, DomChange, NodeData, NodeId};

use crate::ComputedStyles;
use crate::computed::{ComputedValues, ElementStyles, StyleLookup};

/// Longest value kept in a report (longer ones are cut).
const MAX_VALUE_LEN: usize = 160;
/// Most properties listed per mismatch.
const MAX_PROPERTIES: usize = 8;

/// One property whose value differs between two resolves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertyDifference {
    /// The property (the computed-values field, `snake_case` as
    /// `kebab-case`; `custom properties` and `(styled)` are synthetic).
    pub property: String,
    /// The value of the incremental (or checked) resolve.
    pub incremental: String,
    /// The value of the full resolve.
    pub full: String,
}

/// An element or pseudo-element whose styles differ between two resolves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyleMismatch {
    /// The element.
    pub node: NodeId,
    /// Its path from the root (`html > body > div#main.a.b`, shadow trees
    /// as `#shadow-root`).
    pub path: String,
    /// `::before`, `::after`, ... (`None`: the element itself).
    pub pseudo: Option<&'static str>,
    /// The differing properties (at most a few; see `more`).
    pub differences: Vec<PropertyDifference>,
    /// How many more properties differ.
    pub more: usize,
    /// More about the element (its animations), for the report.
    pub note: Option<String>,
}

impl StyleMismatch {
    /// A key for de-duplicating reports: the element's label (not its
    /// position), the pseudo-element and the differing properties.
    pub fn signature(&self) -> String {
        let label = self.path.rsplit(" > ").next().unwrap_or(&self.path);
        let props: Vec<&str> = self
            .differences
            .iter()
            .map(|d| d.property.as_str())
            .collect();
        format!("{label}{} [{}]", self.pseudo.unwrap_or(""), props.join(","))
    }
}

impl fmt::Display for StyleMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}:", self.path, self.pseudo.unwrap_or(""))?;
        for d in &self.differences {
            write!(
                f,
                " {}: incremental {} vs full {};",
                d.property, d.incremental, d.full
            )?;
        }
        if self.more > 0 {
            write!(f, " (+{} more properties)", self.more)?;
        }
        if let Some(note) = &self.note {
            write!(f, " [{note}]")?;
        }
        Ok(())
    }
}

fn cut(s: &str) -> String {
    let s: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.len() <= MAX_VALUE_LEN {
        return s;
    }
    let mut end = MAX_VALUE_LEN;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// The top-level fields of a value's pretty debug output, by name.
fn fields(debug: &str) -> Vec<(&str, String)> {
    let mut out: Vec<(&str, String)> = Vec::new();
    for line in debug.lines().skip(1) {
        let top = line.len() > 4
            && line.starts_with("    ")
            && !line[4..].starts_with(' ')
            && line[4..]
                .split_once(": ")
                .is_some_and(|(k, _)| k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        if top {
            let (k, v) = line[4..].split_once(": ").expect("checked");
            out.push((k, v.to_owned()));
        } else if let Some((_, v)) = out.last_mut() {
            v.push(' ');
            v.push_str(line.trim());
        }
    }
    out
}

/// The properties whose values differ between `a` (incremental) and `b`
/// (full), from their debug output: at most eight (with
/// the count of the others).
pub fn value_differences(
    a: &ComputedValues,
    b: &ComputedValues,
) -> (Vec<PropertyDifference>, usize) {
    let (da, db) = (format!("{a:#?}"), format!("{b:#?}"));
    let (fa, fb) = (fields(&da), fields(&db));
    let mut out = Vec::new();
    let mut more = 0;
    for ((ka, va), (kb, vb)) in fa.iter().zip(&fb) {
        if ka != kb {
            // Not the same layout (cannot happen for one type): give up.
            break;
        }
        if va != vb {
            if out.len() < MAX_PROPERTIES {
                out.push(PropertyDifference {
                    property: ka.replace('_', "-"),
                    incremental: cut(va),
                    full: cut(vb),
                });
            } else {
                more += 1;
            }
        }
    }
    if out.is_empty() && a != b {
        // Equal debug output (floating-point noise below the printed
        // precision, NaN): say so rather than nothing.
        out.push(PropertyDifference {
            property: "(unprinted)".into(),
            incremental: String::new(),
            full: String::new(),
        });
    }
    (out, more)
}

/// `tag#id.class1.class2` for an element (`#text`, `#document`, ...).
pub fn element_label(dom: &Dom, node: NodeId) -> String {
    if !dom.contains(node) {
        return "(removed)".into();
    }
    match dom.data(node) {
        NodeData::Element(e) => {
            let mut s = e.local_name.to_string();
            if let Some(id) = e.attribute("id").filter(|v| !v.is_empty()) {
                s.push('#');
                s.push_str(&cut(id));
            }
            if let Some(class) = e.attribute("class") {
                for c in class.split_ascii_whitespace().take(4) {
                    s.push('.');
                    s.push_str(c);
                }
            }
            s
        }
        NodeData::Text(_) => "#text".into(),
        NodeData::Comment(_) => "#comment".into(),
        NodeData::Document(_) => "#document".into(),
        NodeData::DocumentFragment { .. } if dom.is_shadow_root(node) => "#shadow-root".into(),
        NodeData::DocumentFragment { .. } => "#fragment".into(),
        _ => "#node".into(),
    }
}

/// The path of `node` from its document's root element (through shadow
/// hosts), elided in the middle when deep.
pub fn element_path(dom: &Dom, node: NodeId) -> String {
    let mut chain = Vec::new();
    let mut at = Some(node);
    while let Some(n) = at {
        if !dom.contains(n) || matches!(dom.data(n), NodeData::Document(_)) {
            break;
        }
        chain.push(element_label(dom, n));
        at = dom.parent(n).or_else(|| dom.shadow_host(n));
        if chain.len() > 200 {
            break;
        }
    }
    chain.reverse();
    if chain.len() > 8 {
        let tail = chain.split_off(chain.len() - 5);
        chain.truncate(2);
        chain.push("…".into());
        chain.extend(tail);
    }
    chain.join(" > ")
}

fn pseudo_slots(s: &ElementStyles) -> [(Option<&'static str>, Option<&Arc<ComputedValues>>); 6] {
    [
        (None, Some(&s.primary)),
        (Some("::before"), s.before.as_ref()),
        (Some("::after"), s.after.as_ref()),
        (Some("::marker"), s.marker.as_ref()),
        (Some("::selection"), s.selection.as_ref()),
        (Some("::backdrop"), s.backdrop.as_ref()),
    ]
}

fn presence(v: bool) -> String {
    if v { "styled" } else { "unstyled" }.into()
}

/// Compares the styles of every element of `document` (shadow trees
/// included) in `incremental` with `full`: each element, each of its
/// pseudo-elements and its custom properties. `skip` leaves elements out
/// (animated ones, whose values depend on when they were sampled).
pub fn compare_styles(
    dom: &Dom,
    document: NodeId,
    incremental: &ComputedStyles,
    full: &ComputedStyles,
    skip: &dyn Fn(NodeId) -> bool,
) -> Vec<StyleMismatch> {
    let mut out = Vec::new();
    for n in dom.shadow_including_descendants(document) {
        if dom.element(n).is_none() || skip(n) {
            continue;
        }
        let (a, b) = (incremental.element_styles(n), full.element_styles(n));
        let mismatch = |pseudo, differences: Vec<PropertyDifference>, more| StyleMismatch {
            node: n,
            path: element_path(dom, n),
            pseudo,
            differences,
            more,
            note: None,
        };
        match (a, b) {
            (None, None) => {}
            (Some(_), None) | (None, Some(_)) => {
                // Where styles stop: the flat-tree parent's state.
                let parent = dom.flat_tree_parent(n);
                let state = |s: &ComputedStyles| match parent {
                    None => "no flat-tree parent".to_owned(),
                    Some(p) if dom.element(p).is_none() => element_label(dom, p),
                    Some(p) => match s.element_styles(p) {
                        None => "unstyled".to_owned(),
                        Some(e) => format!("{:?}", e.primary.display),
                    },
                };
                out.push(mismatch(
                    None,
                    vec![
                        PropertyDifference {
                            property: "(styled)".into(),
                            incremental: presence(a.is_some()),
                            full: presence(b.is_some()),
                        },
                        PropertyDifference {
                            property: format!(
                                "(flat-tree parent {})",
                                parent.map_or("-".into(), |p| element_label(dom, p))
                            ),
                            incremental: state(incremental),
                            full: state(full),
                        },
                    ],
                    0,
                ));
            }
            (Some(a), Some(b)) => {
                if a != b {
                    for ((pseudo, x), (_, y)) in pseudo_slots(a).into_iter().zip(pseudo_slots(b)) {
                        match (x, y) {
                            (Some(x), Some(y)) if Arc::ptr_eq(x, y) || x == y => {}
                            (Some(x), Some(y)) => {
                                let (d, more) = value_differences(x, y);
                                out.push(mismatch(pseudo, d, more));
                            }
                            (None, None) => {}
                            _ => out.push(mismatch(
                                pseudo,
                                vec![PropertyDifference {
                                    property: "(generated)".into(),
                                    incremental: (x.is_some()).to_string(),
                                    full: (y.is_some()).to_string(),
                                }],
                                0,
                            )),
                        }
                    }
                }
                let (ca, cb) = (incremental.custom_of(n), full.custom_of(n));
                let d = custom_differences(ca.map(|c| &**c), cb.map(|c| &**c));
                if !d.is_empty() {
                    let more = d.len().saturating_sub(MAX_PROPERTIES);
                    out.push(mismatch(
                        None,
                        d.into_iter().take(MAX_PROPERTIES).collect(),
                        more,
                    ));
                }
            }
        }
    }
    out
}

/// The custom properties whose values differ.
fn custom_differences(
    a: Option<&crate::cascade::CustomProperties>,
    b: Option<&crate::cascade::CustomProperties>,
) -> Vec<PropertyDifference> {
    let empty = crate::cascade::CustomProperties::default();
    let (a, b) = (a.unwrap_or(&empty), b.unwrap_or(&empty));
    let show = |v: Option<&Arc<[rustomium_css_parser::ComponentValue]>>| match v {
        Some(v) => cut(rustomium_css_parser::serialize_component_values(v).trim()),
        None => "(unset)".into(),
    };
    let mut out = Vec::new();
    for (k, v) in a.iter() {
        let w = b.get(k);
        if w.is_none_or(|w| !Arc::ptr_eq(v, w) && **v != **w) {
            out.push(PropertyDifference {
                property: k.to_string(),
                incremental: show(Some(v)),
                full: show(w),
            });
        }
    }
    for (k, w) in b.iter() {
        if a.get(k).is_none() {
            out.push(PropertyDifference {
                property: k.to_string(),
                incremental: show(None),
                full: show(Some(w)),
            });
        }
    }
    out.sort_by(|x, y| x.property.cmp(&y.property));
    out
}

/// Describes DOM changes for reports: remembers the attributes of the
/// elements of a document so that an attribute change can be reported
/// with its old and new values (`class: "a" -> "a open"`).
#[derive(Debug, Default)]
pub struct ChangeJournal {
    attributes: HashMap<NodeId, Vec<(String, String)>>,
    /// The DOM version the snapshot is at (`None`: no snapshot yet).
    version: Option<u64>,
}

fn attributes_of(dom: &Dom, n: NodeId) -> Option<Vec<(String, String)>> {
    dom.element(n).map(|e| {
        e.attributes
            .iter()
            .map(|a| (a.local_name.to_string(), a.value.clone()))
            .collect()
    })
}

/// Most change descriptions listed per report.
const MAX_CHANGES: usize = 12;
/// Most changes kept per call of [`ChangeJournal::changes`].
const MAX_KEPT_CHANGES: usize = 5000;

/// A described DOM change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// The node the change is about (the changed element, the inserted
    /// node, the parent whose children changed, a text node).
    pub node: NodeId,
    /// The description.
    pub text: String,
}

/// How the node of a change relates to `element`: `self`, `ancestor`,
/// `descendant`, `sibling` (a sibling or inside one: sibling combinators,
/// `:nth-*`) or `None` (unrelated in the tree).
pub fn relation(dom: &Dom, node: NodeId, element: NodeId) -> Option<&'static str> {
    if !dom.contains(node) || !dom.contains(element) {
        return None;
    }
    if node == element {
        return Some("self");
    }
    let up = |n: NodeId| dom.parent(n).or_else(|| dom.shadow_host(n));
    let mut at = up(element);
    while let Some(a) = at {
        if a == node {
            return Some("ancestor");
        }
        at = up(a);
    }
    let mut at = up(node);
    let parent = dom.parent(element);
    let mut sibling_subtree = false;
    while let Some(a) = at {
        if a == element {
            return Some("descendant");
        }
        if Some(a) == parent {
            sibling_subtree = true;
        }
        at = up(a);
    }
    if sibling_subtree || dom.parent(node) == parent {
        return Some("sibling");
    }
    None
}

impl ChangeJournal {
    /// A journal with no snapshot (the first [`ChangeJournal::describe`]
    /// takes one).
    pub fn new() -> Self {
        ChangeJournal::default()
    }

    /// Describes the DOM changes since the last call (at most a dozen,
    /// then a count) and brings the snapshot up to date. The first call
    /// only takes the snapshot.
    pub fn describe(&mut self, dom: &Dom, document: NodeId) -> Vec<String> {
        let all = self.changes(dom, document);
        let mut out: Vec<String> = all
            .iter()
            .take(MAX_CHANGES)
            .map(|c| c.text.clone())
            .collect();
        if all.len() > out.len() {
            out.push(format!("(+{} more changes)", all.len() - out.len()));
        }
        out
    }

    /// The DOM changes since the last call (de-duplicated), with the node
    /// each is about, and brings the snapshot up to date. The first call
    /// only takes the snapshot.
    pub fn changes(&mut self, dom: &Dom, document: NodeId) -> Vec<Change> {
        let now = dom.version();
        let Some(since) = self.version else {
            self.snapshot(dom, document);
            return Vec::new();
        };
        if since == now {
            return Vec::new();
        }
        let Some(changes) = dom.changes_since(since) else {
            self.snapshot(dom, document);
            return vec![Change {
                node: document,
                text: "(the DOM change log does not reach back)".into(),
            }];
        };
        let mut out: Vec<Change> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut push = |node: NodeId, text: String, out: &mut Vec<Change>| {
            if out.len() < MAX_KEPT_CHANGES && seen.insert(text.clone()) {
                out.push(Change { node, text });
            }
        };
        let mut touched = Vec::new();
        for &(_, change) in changes {
            match change {
                DomChange::Data(n) => {
                    if !dom.contains(n) {
                        continue;
                    }
                    match dom.data(n) {
                        NodeData::Element(_) => {
                            let now = attributes_of(dom, n).unwrap_or_default();
                            let was = self.attributes.get(&n).cloned().unwrap_or_default();
                            let mut any = false;
                            for (k, v) in &now {
                                let old = was.iter().find(|(o, _)| o == k).map(|(_, v)| v);
                                if old != Some(v) {
                                    any = true;
                                    push(
                                        n,
                                        format!(
                                            "attribute {k} of {}: {} -> {:?}",
                                            element_label(dom, n),
                                            old.map_or("(none)".into(), |o| format!(
                                                "{:?}",
                                                cut(o)
                                            )),
                                            cut(v)
                                        ),
                                        &mut out,
                                    );
                                }
                            }
                            for (k, v) in &was {
                                if !now.iter().any(|(o, _)| o == k) {
                                    any = true;
                                    push(
                                        n,
                                        format!(
                                            "attribute {k} of {} removed (was {:?})",
                                            element_label(dom, n),
                                            cut(v)
                                        ),
                                        &mut out,
                                    );
                                }
                            }
                            if !any {
                                push(
                                    n,
                                    format!(
                                        "state of {} (no attribute change)",
                                        element_label(dom, n)
                                    ),
                                    &mut out,
                                );
                            }
                            touched.push(n);
                        }
                        NodeData::Text(t) => {
                            let parent = dom
                                .parent(n)
                                .map_or("(detached)".into(), |p| element_label(dom, p));
                            push(n, format!("text in {parent}: {:?}", cut(t)), &mut out);
                        }
                        _ => push(n, format!("data of {}", element_label(dom, n)), &mut out),
                    }
                }
                DomChange::Inserted(n) => {
                    if !dom.contains(n) {
                        continue;
                    }
                    let parent = dom
                        .parent(n)
                        .map_or("(detached)".into(), |p| element_label(dom, p));
                    push(
                        n,
                        format!("inserted {} into {parent}", element_label(dom, n)),
                        &mut out,
                    );
                    if dom.element(n).is_some() {
                        touched.extend(dom.descendants(n).filter(|&d| dom.element(d).is_some()));
                    }
                }
                DomChange::Children(p) => {
                    if !dom.contains(p) {
                        continue;
                    }
                    push(
                        p,
                        format!("children of {} changed", element_label(dom, p)),
                        &mut out,
                    );
                } // Described by the `Children` change before it.
                DomChange::Removed { .. } => {}
            }
        }
        for n in touched {
            if let Some(a) = attributes_of(dom, n) {
                self.attributes.insert(n, a);
            }
        }
        if self.attributes.len() > 4 * dom.len().max(1024) {
            self.snapshot(dom, document);
        }
        self.version = Some(now);
        out
    }

    fn snapshot(&mut self, dom: &Dom, document: NodeId) {
        self.attributes.clear();
        for n in dom.shadow_including_descendants(document) {
            if let Some(a) = attributes_of(dom, n) {
                self.attributes.insert(n, a);
            }
        }
        self.version = Some(dom.version());
    }
}
