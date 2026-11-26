//! Maps from attribute values (`id`, `name`) to the first element in tree
//! order that has them, for `getElementById` and named access on the
//! window.
//!
//! Building one walks the whole document. Pages mutate the DOM between
//! lookups all the time (a class here, a text node there), so a map is not
//! thrown away at every DOM version: it is kept when the changes since it
//! was built (the DOM's change log) cannot have changed it: every changed
//! element is already in the map under each of its names (or has none), and
//! no inserted subtree holds a named element. Removals and lost names are
//! not visible that way; an entry is checked when a lookup returns it (still
//! in the document, still carrying the name), and a stale entry rebuilds
//! the map.

use std::collections::{HashMap, HashSet};

use rustomium_dom::{Dom, DomChange, ElementData, NodeId};

/// The names an element is found by (at most two).
pub(crate) type Keys = for<'a> fn(&'a ElementData) -> [Option<&'a str>; 2];

/// Change log entries checked before rebuilding is cheaper.
const MAX_CHANGES: usize = 1024;

/// One document's map (see the module docs).
#[derive(Debug)]
pub(crate) struct IdMap {
    document: NodeId,
    version: u64,
    names: HashMap<String, NodeId>,
    /// The elements in `names`.
    nodes: HashSet<NodeId>,
}

impl IdMap {
    fn build(d: &Dom, doc: NodeId, keys: Keys) -> IdMap {
        let mut names: HashMap<String, NodeId> = HashMap::new();
        for n in d.descendants(doc) {
            let Some(e) = d.element(n) else { continue };
            for v in keys(e).into_iter().flatten() {
                if !v.is_empty() {
                    names.entry(v.to_owned()).or_insert(n);
                }
            }
        }
        let nodes = names.values().copied().collect();
        IdMap {
            document: doc,
            version: d.version(),
            names,
            nodes,
        }
    }

    /// Whether the changes since the map was built leave it as it is.
    fn still_valid(&self, d: &Dom, keys: Keys) -> bool {
        let Some(changes) = d.changes_since(self.version) else {
            return false;
        };
        if changes.len() > MAX_CHANGES {
            return false;
        }
        let named = |n: NodeId| {
            d.contains(n)
                && d.element(n)
                    .is_some_and(|e| keys(e).iter().flatten().any(|v| !v.is_empty()))
        };
        // A changed element is harmless when each of its names already maps
        // to it (a class or style change of an element with an id), or when
        // it is not in this document: a name it lost is caught by `get`,
        // which checks the entry it returns.
        let consistent = |n: NodeId| {
            !d.contains(n)
                || d.root(n) != self.document
                || d.element(n).is_none_or(|e| {
                    keys(e)
                        .into_iter()
                        .flatten()
                        .filter(|v| !v.is_empty())
                        .all(|v| self.names.get(v) == Some(&n))
                })
        };
        changes.iter().all(|(_, c)| match *c {
            DomChange::Data(n) => consistent(n),
            DomChange::Children(_) | DomChange::Removed { .. } => true,
            DomChange::Inserted(n) => {
                !d.contains(n)
                    || !d
                        .descendants(n)
                        .any(|m| self.nodes.contains(&m) || named(m))
            }
        })
    }

    /// The entry for `name`, if it is still right (`Err`: rebuild).
    fn get(&self, d: &Dom, keys: Keys, name: &str) -> Result<Option<NodeId>, ()> {
        let Some(&n) = self.names.get(name) else {
            return Ok(None);
        };
        let ok = d.contains(n)
            && d.root(n) == self.document
            && d.element(n).is_some_and(|e| keys(e).contains(&Some(name)));
        if ok { Ok(Some(n)) } else { Err(()) }
    }
}

/// The first element of `doc` (in tree order) that `keys` names `name`,
/// with the map kept in `slot`.
pub(crate) fn lookup(
    slot: &mut Option<IdMap>,
    d: &Dom,
    doc: NodeId,
    keys: Keys,
    name: &str,
) -> Option<NodeId> {
    if name.is_empty() {
        return None;
    }
    match slot.as_mut() {
        Some(m) if m.document == doc && m.version == d.version() => {}
        Some(m) if m.document == doc && m.still_valid(d, keys) => m.version = d.version(),
        _ => *slot = Some(IdMap::build(d, doc, keys)),
    }
    let m = slot.as_ref()?;
    match m.get(d, keys, name) {
        Ok(found) => found,
        Err(()) => {
            let m = IdMap::build(d, doc, keys);
            let found = m.names.get(name).copied();
            *slot = Some(m);
            found
        }
    }
}

/// `getElementById`: the `id` attribute.
pub(crate) fn id_keys(e: &ElementData) -> [Option<&str>; 2] {
    [e.attribute("id"), None]
}
