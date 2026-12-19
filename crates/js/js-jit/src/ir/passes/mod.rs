//! JSIR's passes after building (design-jsir.md §5), stage (b):
//!
//! 1. [`phis`]: block parameters every edge gives the same value are
//!    replaced by it (the builder makes every live register a parameter at
//!    every join);
//! 2. [`licm`]: shape checks of values the loop does not change are copied
//!    to the loop's preheader (§5.6);
//! 3. [`facts`]: redundant shape checks are removed and field loads
//!    forwarded (§5.1, §5.2);
//! 4. LICM and facts again (at most three rounds) while LICM hoists
//!    something (the checks, fields and Number checks of a hoisted load's
//!    value);
//! 5. stage (e), with `ir::ranges` ([`bounds`], [`ranges`]): typed-array
//!    views hoisted out of loops that run no JavaScript and shared, range
//!    analysis with overflow-check and bounds-check removal, bounds checks
//!    hoisted to preheaders (§5.5, §5.6);
//! 6. stage (d), [`escape`]: allocations that do not escape replaced by
//!    their fields (§5.4), then [`phis`] and [`facts`] again;
//! 7. [`gvn`]: unboxes of boxes folded, value numbering of pure and
//!    checked numeric operations and of element loads, one budget charge per
//!    block (`OXJS_IR_GVN=0`: off);
//! 8. [`budget`]: the step budget charged at back edges and the entry only
//!    (`OXJS_IR_BUDGET_EDGES=0`: one charge per block);
//! 9. [`roots`] (by `ir::translate`, after these): extra root slots for
//!    values live across safepoints in no slot (§6.2).
//!
//! `OXJS_JIT_STATS` adds each pass's time to the process totals printed
//! with the JSIR summary (`ir::PHASES`).
//!
//! `OXJS_IR_PASSES=<list>` runs only the named passes (`phis`, `licm`,
//! `facts`, `escape`, `ranges`, `gvn`, `budget`; `none`: none of them).

use super::graph::Graph;

pub(crate) mod bounds;
pub(crate) mod budget;
pub(crate) mod escape;
pub(crate) mod facts;
pub(crate) mod gvn;
pub(crate) mod licm;
pub(crate) mod phis;
pub(crate) mod ranges;
pub(crate) mod roots;

/// Whether pass `name` runs (`OXJS_IR_PASSES`, default: all).
pub(crate) fn enabled(name: &str) -> bool {
    static LIST: std::sync::OnceLock<Option<Vec<String>>> = std::sync::OnceLock::new();
    LIST.get_or_init(|| {
        std::env::var("OXJS_IR_PASSES").ok().map(|v| {
            v.split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
    })
    .as_ref()
    .is_none_or(|l| l.iter().any(|n| n == name))
}

/// Runs the passes on `g` (after building and phi representation
/// selection). Returns a short summary for dumps.
pub(crate) fn run(g: &mut Graph) -> String {
    use super::timed;
    let mut out = String::new();
    if enabled("phis") {
        let n = timed(2, || phis::run(g));
        out.push_str(&format!("phis: {n} parameters removed; "));
    }
    // A second round of LICM and facts when the first hoisted something:
    // the checks of values loaded in the preheader (a hoisted field load's
    // own fields) become invariant once the facts pass forwarded them.
    // The mid profile (`OXJS_IR_PROFILE=mid`) stops after one round.
    let rounds = if super::mid_profile() { 1 } else { 3 };
    for round in 0..rounds {
        let mut hoisted = 0;
        if enabled("licm") {
            hoisted = timed(3, || licm::run(g));
            out.push_str(&format!("licm: {hoisted} checks and loads hoisted; "));
        }
        if enabled("facts") {
            let s = timed(4, || facts::run(g));
            out.push_str(&format!(
                "facts: {} shape checks removed, {} loads forwarded; ",
                s.checks, s.loads
            ));
        }
        if hoisted == 0 || round + 1 == rounds {
            break;
        }
    }
    // Stage (d): escape analysis (design-jsir.md §5.4), then the phis and
    // facts its folds and removed parameters leave.
    if escape::enabled() {
        let e = timed(4, || escape::run(g));
        if e.candidates > 0 {
            out.push_str(&format!(
                "escape: {} of {} allocations sunk, {} slow paths deopt; ",
                e.sunk, e.candidates, e.arms
            ));
        }
        if e.sunk > 0 {
            if enabled("phis") {
                timed(2, || phis::run(g));
            }
            if enabled("facts") {
                timed(4, || facts::run(g));
            }
        }
    }
    if super::ranges() && enabled("ranges") {
        let (b, r) = timed(9, || bounds::run(g));
        out.push_str(&format!(
            "ranges: {} views hoisted, {} dense views, {} lengths and {} packed checks hoisted, {} shared, {} overflow checks and {} bounds checks removed, {} bounds checks hoisted ({} passes); ",
            b.views_hoisted,
            b.dense_hoisted,
            b.lengths_hoisted,
            b.packed,
            b.views_shared,
            r.overflow,
            r.bounds,
            b.checks_hoisted,
            r.passes
        ));
    }
    if gvn::enabled() && enabled("gvn") {
        let s = timed(10, || gvn::run(g));
        out.push_str(&format!(
            "gvn: {} unboxes and conversions folded, {} operations and {} element loads numbered, {} charges merged, {} frame stores removed; ",
            s.folded, s.numbered, s.loads, s.charges, s.stores
        ));
    }
    if budget::enabled() && enabled("budget") {
        let s = timed(11, || budget::run(g));
        out.push_str(&format!(
            "budget: {} charges replaced by {} at back edges and the entry; ",
            s.removed, s.placed
        ));
    }
    out
}
