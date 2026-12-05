//! JSIR's passes after building (design-jsir.md §5), stage (b):
//!
//! 1. [`phis`]: block parameters every edge gives the same value are
//!    replaced by it (the builder makes every live register a parameter at
//!    every join);
//! 2. [`licm`]: shape checks of values the loop does not change are copied
//!    to the loop's preheader (§5.6);
//! 3. [`facts`]: redundant shape checks are removed and field loads
//!    forwarded (§5.1, §5.2).
//!
//! `OXJS_IR_PASSES=<list>` runs only the named passes (`phis`, `licm`,
//! `facts`; `none`: none of them).

use super::graph::Graph;

pub(crate) mod facts;
pub(crate) mod licm;
pub(crate) mod phis;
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
    let mut out = String::new();
    if enabled("phis") {
        let n = phis::run(g);
        out.push_str(&format!("phis: {n} parameters removed; "));
    }
    if enabled("licm") {
        let n = licm::run(g);
        out.push_str(&format!("licm: {n} checks hoisted; "));
    }
    if enabled("facts") {
        let s = facts::run(g);
        out.push_str(&format!(
            "facts: {} shape checks removed, {} loads forwarded",
            s.checks, s.loads
        ));
    }
    out
}
