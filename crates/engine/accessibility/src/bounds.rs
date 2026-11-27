//! Bounding boxes of nodes from a layout (fragment tree).

use std::collections::HashMap;

use rustomium_dom::NodeId;
use rustomium_layout::{Fragment, FragmentTree};

use crate::protocol::AxRect;

/// Adds the union of the border boxes of every box and text fragment of
/// each node in `tree` to `out` (document coordinates; transforms are not
/// applied). Pseudo-element boxes count for their element.
pub fn collect(tree: &FragmentTree, out: &mut HashMap<NodeId, AxRect>) {
    let mut stack: Vec<(&Fragment, f32, f32)> =
        tree.root.children.iter().map(|c| (c, 0.0, 0.0)).collect();
    while let Some((f, ox, oy)) = stack.pop() {
        let r = f.rect();
        let (x, y) = (r.x + ox, r.y + oy);
        let node = match f {
            Fragment::Box(b) => b.node,
            Fragment::Text(t) => t.node,
            Fragment::Line(_) => None,
        };
        if let Some(n) = node {
            let rect = AxRect {
                x,
                y,
                width: r.width.max(0.0),
                height: r.height.max(0.0),
            };
            out.entry(n)
                .and_modify(|b| *b = b.union(rect))
                .or_insert(rect);
        }
        for c in f.children() {
            stack.push((c, x, y));
        }
    }
}
