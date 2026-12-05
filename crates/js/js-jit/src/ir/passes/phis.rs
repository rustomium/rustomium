//! Redundant block parameters (design-jsir.md §4.2: "parameters for the
//! registers live there whose incoming values differ"). The builder gives
//! every join a parameter for each live register; a parameter whose
//! incoming values are all one value `x` (or the parameter itself, around
//! a loop) is `x`: its uses are rewritten and it is removed with its
//! arguments. Repeated until nothing changes.
//!
//! Sound for any value `x`: it reaches the end of every predecessor that
//! does not pass the parameter itself, so it dominates the block.

use super::super::graph::{BlockId, Graph, Op, ValueId};

/// Removes redundant parameters; returns how many.
pub(crate) fn run(g: &mut Graph) -> usize {
    let mut subst: Vec<Option<ValueId>> = vec![None; g.insts.len()];
    let resolve = |s: &[Option<ValueId>], mut v: ValueId| {
        while let Some(w) = s.get(v.index()).copied().flatten() {
            v = w;
        }
        v
    };
    let entry: Vec<bool> = {
        let mut e = vec![false; g.blocks.len()];
        for &(_, b) in &g.entries {
            e[b.index()] = true;
        }
        e
    };
    let mut removed = 0;
    loop {
        let preds = g.preds();
        let mut changed = false;
        for bi in 0..g.blocks.len() {
            if entry[bi] || preds[bi].is_empty() {
                continue;
            }
            let b = BlockId(bi as u32);
            let mut i = g.block(b).params.len();
            while i > 0 {
                i -= 1;
                let p = g.block(b).params[i];
                let mut same: Option<ValueId> = None;
                let mut ok = true;
                for &(from, ei) in &preds[bi] {
                    let a = resolve(&subst, g.block(from).term.edges()[ei].args[i]);
                    if a == p {
                        continue;
                    }
                    match same {
                        None => same = Some(a),
                        Some(x) if x == a => {}
                        Some(_) => {
                            ok = false;
                            break;
                        }
                    }
                }
                let Some(x) = same.filter(|_| ok) else {
                    continue;
                };
                subst[p.index()] = Some(x);
                g.block_mut(b).params.remove(i);
                for &(from, ei) in &preds[bi] {
                    g.block_mut(from).term.edges_mut()[ei].args.remove(i);
                }
                removed += 1;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    if removed > 0 {
        let s = subst;
        g.substitute(&|v| resolve(&s, v));
        // Parameter indices.
        for bi in 0..g.blocks.len() {
            let ps = g.blocks[bi].params.clone();
            for (k, p) in ps.into_iter().enumerate() {
                g.insts[p.index()].op = Op::Param(k as u32);
            }
        }
    }
    removed
}
