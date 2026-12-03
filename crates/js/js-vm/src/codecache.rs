//! Per-agent cache of compiled code, keyed by source text.
//!
//! Pages evaluate the same source text again and again: every realm (each
//! iframe) runs the embedder's preludes, ad frames load the same scripts
//! and modules, and libraries rebuild code with `eval` or `new Function`
//! from the same strings. Parsing and compiling are pure functions of the source (and,
//! for a direct eval, of the call site's [`EvalInfo`]), so the compiled
//! [`CodeBlock`] can be reused: it is immutable apart from its inline
//! caches and JIT state, which are valid for any execution (inline caches
//! check shapes and realms). Reusing it also keeps the baseline JIT's
//! machine code for `eval`-created functions instead of recompiling it.
//!
//! Code that contains tagged templates is never cached: their template
//! objects are per parse node ("site"), so a second evaluation of the same
//! text must see fresh template objects.
//!
//! Code is cached the second time its source is compiled (only a hash of
//! the first is kept), so scripts that run once do not keep their code and
//! syntax tree alive. The cache is bounded by the total length of the
//! cached sources; when a new entry would exceed the budget, the cache is
//! emptied.

use std::rc::Rc;

use oxide_js_bytecode::ModuleInfo;
use oxide_js_bytecode::code::{CodeBlock, EvalInfo};
use oxide_js_bytecode::hash::FastHashMap;
use oxide_js_parser::Program;
use oxide_js_parser::ast::ExprKind;

use crate::value::JsStr;

/// Total source length (bytes for scripts, UTF-16 units × 2 for `eval`)
/// the cache may hold.
const MAX_BYTES: usize = 16 << 20;
/// Sources longer than this are not cached.
const MAX_ENTRY_BYTES: usize = 4 << 20;

/// A cached eval: its code and the call site's context (kept so that the
/// address used in the key stays unique).
struct EvalEntry {
    code: Rc<CodeBlock>,
    _info: Option<Rc<EvalInfo>>,
}

/// The cache (see the module docs).
#[derive(Default)]
pub(crate) struct CodeCache {
    /// Classic scripts by source text.
    scripts: FastHashMap<Rc<str>, Rc<CodeBlock>>,
    /// Eval code by (source text, address of the direct eval's
    /// [`EvalInfo`], or 0 for an indirect eval).
    evals: FastHashMap<(JsStr, usize), EvalEntry>,
    /// Dynamic functions by their synthesized source text.
    functions: FastHashMap<Rc<str>, Rc<CodeBlock>>,
    /// Module bodies and their static information, by source text (a
    /// module record is per realm and per load; its code is not).
    modules: FastHashMap<Rc<str>, (Rc<CodeBlock>, ModuleInfo)>,
    /// Scripts decoded from code images, by the image's address (images
    /// are static; see `Vm::eval_script_image`).
    images: FastHashMap<usize, Rc<CodeBlock>>,
    bytes: usize,
    /// Disabled (`OXJS_CODE_CACHE=0`).
    off: bool,
    /// Lookups that found code (for tests and diagnostics).
    hits: std::cell::Cell<u64>,
    /// Hashes of the keys compiled once: code is cached the second time
    /// its source is compiled, so sources that run once (most scripts) do
    /// not keep their code and syntax tree alive.
    seen: oxide_js_bytecode::hash::FastHashSet<u64>,
}

/// Keys remembered by `CodeCache::seen` before it is emptied.
const MAX_SEEN: usize = 1 << 16;

impl std::fmt::Debug for CodeCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodeCache")
            .field("scripts", &self.scripts.len())
            .field("evals", &self.evals.len())
            .field("functions", &self.functions.len())
            .field("bytes", &self.bytes)
            .finish()
    }
}

/// Whether `program` can be cached (it has no tagged template).
pub(crate) fn cacheable(program: &Program) -> bool {
    !program
        .ast
        .exprs
        .iter()
        .any(|e| matches!(e.kind, ExprKind::TaggedTemplate { .. }))
}

/// The key of a direct eval's context: 0 for an indirect eval, else the
/// context's flags (direct evals at different call sites with the same
/// flags compile the same way), or, when private names are visible, the
/// address of the call site's context (the entry keeps it alive).
pub(crate) fn eval_site(info: Option<&Rc<EvalInfo>>) -> usize {
    let Some(i) = info else { return 0 };
    if !i.private_names.is_empty() {
        return Rc::as_ptr(i) as usize;
    }
    1 + (usize::from(i.strict)
        | usize::from(i.new_target) << 1
        | usize::from(i.super_prop) << 2
        | usize::from(i.super_call) << 3
        | usize::from(i.in_field_init) << 4)
}

impl CodeCache {
    /// A cache, disabled when the environment variable `OXJS_CODE_CACHE`
    /// is `0`.
    pub(crate) fn new() -> CodeCache {
        CodeCache {
            off: std::env::var_os("OXJS_CODE_CACHE").is_some_and(|v| v == "0"),
            ..CodeCache::default()
        }
    }

    /// The cached code blocks, with the source length each is keyed by
    /// (for memory reports).
    pub(crate) fn entries(&self) -> impl Iterator<Item = (usize, &Rc<CodeBlock>)> {
        self.scripts
            .iter()
            .map(|(k, c)| (k.len(), c))
            .chain(self.functions.iter().map(|(k, c)| (k.len(), c)))
            .chain(self.modules.iter().map(|(k, (c, _))| (k.len(), c)))
            .chain(self.evals.iter().map(|((k, _), e)| (k.len() * 2, &e.code)))
            .chain(self.images.values().map(|c| (c.source.len(), c)))
    }

    /// Turns the cache on or off (off also empties it).
    pub(crate) fn set_enabled(&mut self, on: bool) {
        self.off = !on;
        if !on {
            self.clear();
        }
    }

    /// Empties the cache (its code is compiled again when needed).
    pub(crate) fn trim(&mut self) {
        self.clear();
        self.seen = Default::default();
    }

    fn clear(&mut self) {
        self.scripts.clear();
        self.evals.clear();
        self.functions.clear();
        self.modules.clear();
        self.images.clear();
        self.bytes = 0;
    }

    /// Makes room for an entry of `cost` bytes with key `key`; false if it
    /// is not cached (disabled, too large, or compiled for the first time).
    fn reserve(&mut self, key: impl std::hash::Hash, cost: usize) -> bool {
        use std::hash::BuildHasher;
        if self.off || cost > MAX_ENTRY_BYTES {
            return false;
        }
        let h = oxide_js_bytecode::hash::FastBuildHasher::default().hash_one(key);
        if self.seen.len() >= MAX_SEEN {
            self.seen.clear();
        }
        if self.seen.insert(h) {
            return false;
        }
        if self.bytes + cost > MAX_BYTES {
            self.clear();
        }
        self.bytes += cost;
        true
    }

    /// Number of lookups that found code.
    pub(crate) fn hits(&self) -> u64 {
        self.hits.get()
    }

    fn hit(&self, code: Option<Rc<CodeBlock>>) -> Option<Rc<CodeBlock>> {
        if code.is_some() {
            self.hits.set(self.hits.get() + 1);
        }
        code
    }

    pub(crate) fn script(&self, source: &str) -> Option<Rc<CodeBlock>> {
        if self.off {
            return None;
        }
        self.hit(self.scripts.get(source).cloned())
    }

    pub(crate) fn insert_script(&mut self, source: Rc<str>, code: &Rc<CodeBlock>) {
        if self.reserve((0u8, &*source), source.len()) {
            self.scripts.insert(source, code.clone());
        }
    }

    pub(crate) fn eval(&self, source: &JsStr, site: usize) -> Option<Rc<CodeBlock>> {
        if self.off {
            return None;
        }
        self.hit(
            self.evals
                .get(&(source.clone(), site))
                .map(|e| e.code.clone()),
        )
    }

    pub(crate) fn insert_eval(
        &mut self,
        source: JsStr,
        info: Option<Rc<EvalInfo>>,
        code: &Rc<CodeBlock>,
    ) {
        let site = eval_site(info.as_ref());
        if self.reserve((1u8, &source, site), source.len() * 2) {
            self.evals.insert(
                (source, site),
                EvalEntry {
                    code: code.clone(),
                    _info: info,
                },
            );
        }
    }

    /// The code decoded from the image at `addr`.
    pub(crate) fn image(&self, addr: usize) -> Option<Rc<CodeBlock>> {
        if self.off {
            return None;
        }
        self.hit(self.images.get(&addr).cloned())
    }

    /// Keeps the code decoded from the image at `addr` (always: decoding
    /// is cheap, but realms of one agent then share code and its JIT
    /// state, as for cached scripts).
    pub(crate) fn insert_image(&mut self, addr: usize, code: &Rc<CodeBlock>) {
        if !self.off {
            self.images.insert(addr, code.clone());
        }
    }

    pub(crate) fn module(&self, source: &str) -> Option<(Rc<CodeBlock>, ModuleInfo)> {
        if self.off {
            return None;
        }
        let entry = self.modules.get(source)?;
        self.hit(Some(entry.0.clone()));
        Some(entry.clone())
    }

    pub(crate) fn insert_module(
        &mut self,
        source: Rc<str>,
        code: &Rc<CodeBlock>,
        info: &ModuleInfo,
    ) {
        if self.reserve((3u8, &*source), source.len()) {
            self.modules.insert(source, (code.clone(), info.clone()));
        }
    }

    pub(crate) fn function(&self, source: &str) -> Option<Rc<CodeBlock>> {
        if self.off {
            return None;
        }
        self.hit(self.functions.get(source).cloned())
    }

    pub(crate) fn insert_function(&mut self, source: Rc<str>, code: &Rc<CodeBlock>) {
        if self.reserve((2u8, &*source), source.len()) {
            self.functions.insert(source, code.clone());
        }
    }
}
