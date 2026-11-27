//! The renderer's incremental serializer: compares a freshly built tree
//! with the last one sent and produces an [`AxTreeUpdate`] holding only
//! the nodes that changed, plus live-region announcements.

use std::collections::{HashMap, HashSet};

use crate::protocol::{
    AxAnnouncement, AxNode, AxRole, AxTreeUpdate, MAX_ANNOUNCEMENT, MAX_ANNOUNCEMENTS,
};
use crate::tree::Built;

/// The text nodes of a live region, in order (id, text).
type RegionText = Vec<(u64, String)>;

/// State kept between updates.
#[derive(Debug, Default)]
pub struct Serializer {
    last: HashMap<u64, AxNode>,
    root: u64,
    focus: Option<u64>,
    regions: HashMap<u64, RegionText>,
    /// The next update is a full one.
    full: bool,
    started: bool,
}

impl Serializer {
    /// A serializer whose first update is a full tree.
    pub fn new() -> Serializer {
        Serializer {
            full: true,
            ..Serializer::default()
        }
    }

    /// Forgets what was sent: the next update is a full tree (new
    /// document, re-enabled).
    pub fn reset(&mut self) {
        self.last.clear();
        self.regions.clear();
        self.focus = None;
        self.root = 0;
        self.full = true;
    }

    /// Number of nodes the browser has.
    pub fn len(&self) -> usize {
        self.last.len()
    }

    /// Whether nothing was sent yet.
    pub fn is_empty(&self) -> bool {
        self.last.is_empty()
    }

    /// The update that turns the last tree sent into `built`, or `None`
    /// when nothing changed.
    pub fn update(&mut self, built: Built) -> Option<AxTreeUpdate> {
        let full = std::mem::take(&mut self.full) || built.root != self.root;
        let announcements = if full {
            self.record_regions(&built);
            Vec::new()
        } else {
            self.announcements(&built)
        };
        let mut nodes: Vec<AxNode> = Vec::new();
        if full {
            nodes = built.nodes.values().cloned().collect();
        } else {
            for (id, n) in &built.nodes {
                if self.last.get(id) != Some(n) {
                    nodes.push(n.clone());
                }
            }
        }
        let focus_changed = built.focus != self.focus;
        if !full && nodes.is_empty() && !focus_changed && announcements.is_empty() {
            return None;
        }
        // Deterministic order (parents before children is not required,
        // but stable output keeps tests and traces readable).
        nodes.sort_by_key(|n| n.id);
        self.root = built.root;
        self.focus = built.focus;
        self.last = built.nodes;
        self.started = true;
        Some(AxTreeUpdate {
            reset: full,
            root: self.root,
            nodes,
            focus: self.focus,
            announcements,
        })
    }

    fn region_text(built: &Built, root: u64) -> RegionText {
        let mut out = Vec::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            let Some(n) = built.nodes.get(&id) else {
                continue;
            };
            if n.role == Some(AxRole::StaticText) {
                if let Some(t) = &n.name {
                    out.push((id, t.clone()));
                }
            } else if id != root && n.role != Some(AxRole::RootWebArea) {
                // Text alternatives of images and controls count too.
                if matches!(n.role, Some(AxRole::Image))
                    && let Some(t) = &n.name
                {
                    out.push((id, t.clone()));
                }
            }
            stack.extend(n.children.iter().rev().copied());
        }
        out
    }

    fn record_regions(&mut self, built: &Built) {
        self.regions = built
            .live_regions
            .iter()
            .map(|r| (r.root, Self::region_text(built, r.root)))
            .collect();
    }

    fn announcements(&mut self, built: &Built) -> Vec<AxAnnouncement> {
        let mut out = Vec::new();
        let mut next = HashMap::new();
        let mut seen = HashSet::new();
        for r in &built.live_regions {
            if !seen.insert(r.root) {
                continue;
            }
            let now = Self::region_text(built, r.root);
            if r.busy {
                // Announced when no longer busy.
                if let Some(old) = self.regions.get(&r.root) {
                    next.insert(r.root, old.clone());
                }
                continue;
            }
            let Some(old) = self.regions.get(&r.root) else {
                // A region that just appeared (or became visible): its
                // initial content is announced only for alerts (they are
                // usually inserted with their message).
                if r.live == crate::protocol::AxLive::Assertive && !now.is_empty() {
                    push(&mut out, join(&now), r.live);
                }
                next.insert(r.root, now);
                continue;
            };
            if *old != now {
                let text = if r.atomic {
                    join(&now)
                } else {
                    let before: HashMap<u64, &str> =
                        old.iter().map(|(id, t)| (*id, t.as_str())).collect();
                    let changed: Vec<&str> = now
                        .iter()
                        .filter(|(id, t)| match before.get(id) {
                            None => r.additions,
                            Some(prev) => r.text && prev != t,
                        })
                        .map(|(_, t)| t.as_str())
                        .collect();
                    let mut text = changed.join(" ");
                    if r.removals {
                        let ids: HashSet<u64> = now.iter().map(|(id, _)| *id).collect();
                        let removed: Vec<&str> = old
                            .iter()
                            .filter(|(id, _)| !ids.contains(id))
                            .map(|(_, t)| t.as_str())
                            .collect();
                        if !removed.is_empty() {
                            if !text.is_empty() {
                                text.push(' ');
                            }
                            text.push_str(&removed.join(" "));
                        }
                    }
                    text
                };
                if !text.trim().is_empty() {
                    push(&mut out, text, r.live);
                }
            }
            next.insert(r.root, now);
        }
        self.regions = next;
        out
    }
}

fn join(t: &RegionText) -> String {
    t.iter()
        .map(|(_, s)| s.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

fn push(out: &mut Vec<AxAnnouncement>, text: String, live: crate::protocol::AxLive) {
    if out.len() >= MAX_ANNOUNCEMENTS {
        return;
    }
    let text = crate::name::truncate(text.trim().to_owned(), MAX_ANNOUNCEMENT);
    out.push(AxAnnouncement { text, live });
}
