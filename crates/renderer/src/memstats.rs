//! Memory breakdown of a renderer, for benchmarks and diagnostics
//! (`RUSTOMIUM_MEM_STATS=1`).
//!
//! With the variable set, the renderer prints one line
//! `rustomium-mem-stats {json}` to stderr when a load completes and when it
//! shuts down (then once before and once after a full garbage collection),
//! which `cargo xtask bench memory --breakdown` parses. The figures are
//! estimates from container sizes (see `oxide_js::vm::memreport`), meant to
//! show which part of a page's memory dominates. `engine` holds the sizes
//! of the style and layout caches (shaped lines, box tree and memos, the
//! styles' journal), `alloc_in_use` the allocator's bytes in use; the last
//! line (`shutdown-after-gc`) also has `freed_by_dropping`: what dropping
//! each cache and the layout state, one after the other, gave back to the
//! allocator (measured, with rustomium-alloc as the global allocator).

use std::collections::HashSet;
use std::fmt::Write as _;

use rustomium_gfx::Image;

pub(crate) fn enabled() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("RUSTOMIUM_MEM_STATS").is_some());
    *ON
}

/// Decoded images counted once each (by pixel data identity).
#[derive(Default)]
pub(crate) struct ImageTally {
    seen: HashSet<u64>,
    pub(crate) count: usize,
    pub(crate) bytes: usize,
}

impl ImageTally {
    pub(crate) fn add(&mut self, image: &Image) {
        if self.seen.insert(image.id()) {
            self.count += 1;
            self.bytes += image.width() as usize * image.height() as usize * 4;
        }
    }
}

/// Builds the JSON object incrementally (keys in insertion order).
#[derive(Default)]
pub(crate) struct JsonOut(String);

impl JsonOut {
    pub(crate) fn num(&mut self, key: &str, v: usize) {
        self.sep();
        let _ = write!(self.0, "\"{key}\":{v}");
    }

    pub(crate) fn count(&mut self, key: &str, count: usize, bytes: usize) {
        self.sep();
        let _ = write!(self.0, "\"{key}\":{{\"count\":{count},\"bytes\":{bytes}}}");
    }

    pub(crate) fn str(&mut self, key: &str, v: &str) {
        self.sep();
        let _ = write!(self.0, "\"{key}\":\"{}\"", v.replace(['"', '\\'], "_"));
    }

    pub(crate) fn raw(&mut self, key: &str, json: &str) {
        self.sep();
        let _ = write!(self.0, "\"{key}\":{json}");
    }

    fn sep(&mut self) {
        if !self.0.is_empty() {
            self.0.push(',');
        }
    }

    pub(crate) fn finish(self) -> String {
        format!("{{{}}}", self.0)
    }
}

/// The JSON of a script heap report.
pub(crate) fn js_json(r: &rustomium_script::JsMemoryReport) -> String {
    let mut o = JsonOut::default();
    o.num("total", r.total());
    o.num("cells", r.cells);
    o.num("slots", r.slots);
    o.num("table_bytes", r.table_bytes);
    let mut kinds = JsonOut::default();
    for (k, v) in &r.kinds {
        kinds.count(k, v.count, v.bytes);
    }
    o.raw("kinds", &kinds.finish());
    o.count("strings", r.strings.count, r.strings.bytes);
    o.count("code", r.code.count, r.code.bytes);
    o.count("syntax_trees", r.syntax_trees.count, r.syntax_trees.bytes);
    o.count("sources", r.sources.count, r.sources.bytes);
    o.count("shapes", r.shapes.count, r.shapes.bytes);
    o.num("stacks", r.stacks);
    o.count("code_cache", r.code_cache.count, r.code_cache.bytes);
    o.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_is_well_formed() {
        let mut o = JsonOut::default();
        o.str("reason", "a\"b");
        o.num("n", 3);
        o.count("c", 1, 2);
        o.raw("r", "{}");
        assert_eq!(
            o.finish(),
            r#"{"reason":"a_b","n":3,"c":{"count":1,"bytes":2},"r":{}}"#
        );
    }

    #[test]
    fn images_are_counted_once() {
        let img = Image::from_rgba(rustomium_gfx::RgbaImage {
            width: 2,
            height: 3,
            data: vec![0; 24],
        });
        let mut t = ImageTally::default();
        t.add(&img);
        t.add(&img.clone());
        assert_eq!((t.count, t.bytes), (1, 24));
    }
}
