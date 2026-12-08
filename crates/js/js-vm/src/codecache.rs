//! Per-agent cache of compiled code, keyed by source text.
//!
//! Pages evaluate the same source text again and again: every realm (each
//! iframe) runs the embedder's preludes, ad frames load the same scripts
//! and modules, a reloaded frame loads its scripts again, and libraries
//! rebuild code with `eval` or `new Function` from the same strings.
//! Parsing and compiling are pure functions of the source (and, for a
//! direct eval, of the call site's [`EvalInfo`]), so the compiled
//! [`CodeBlock`] can be reused: it is immutable apart from its inline
//! caches, feedback and JIT state, which are valid for any execution
//! (inline caches check shapes and realms). Reusing it keeps that state:
//! a reloaded frame's functions start with the baseline JIT's machine
//! code and the feedback of the previous load instead of being
//! interpreted, counted and compiled again.
//!
//! Code that contains tagged templates is never cached: their template
//! objects are per parse node ("site"), so a second evaluation of the same
//! text must see fresh template objects.
//!
//! **When code is cached.** Scripts and modules of at least
//! [`FIRST_COMPILE_MIN_BYTES`] are cached the first time they are compiled:
//! they are the application and library code that a reloaded or repeated
//! frame loads again, and its second load is the one that needs the first
//! load's JIT state. Shorter sources (inline snippets, most of which run
//! once), `eval` code and dynamic functions are cached the second time
//! their source is compiled (only a hash of the first is kept), so code
//! that runs once does not stay alive.
//!
//! **Bounds.** The cache is bounded by the total length of the cached
//! sources ([`MAX_BYTES`]; the code, constants and inline caches cost
//! about as much again, see `Vm::memory_report`'s `code_cache`); entries
//! cached on their first compilation that were not reused yet may take at
//! most [`UNUSED_MAX_BYTES`] of it. When an entry does not fit, entries are
//! evicted least recently used first, those never reused before the
//! others. The embedder's full memory trim empties the cache (the browser's
//! only for a hidden page); its periodic trim drops the entries cached on their first compilation that were not
//! reused for a whole trim interval ([`CodeCache::trim_unused`]).
//!
//! `OXJS_CODE_CACHE=0` turns the cache off; `OXJS_CODE_CACHE_STATS=<file>`
//! appends one line per decision (`{pid}` in the name becomes the process
//! id; see [`stats`]).

use std::cell::Cell;
use std::rc::Rc;

use oxide_js_bytecode::ModuleInfo;
use oxide_js_bytecode::code::{CodeBlock, EvalInfo};
use oxide_js_bytecode::hash::FastHashMap;
use oxide_js_parser::Program;
use oxide_js_parser::ast::ExprKind;

use crate::value::JsStr;

/// Total source length (bytes for scripts, UTF-16 units × 2 for `eval`)
/// the cache may hold: [`UNUSED_MAX_BYTES`] for entries not reused yet
/// and 16 MiB more, so reused entries keep at least what they had when
/// the whole cache was 16 MiB.
const MAX_BYTES: usize = 48 << 20;
/// Of [`MAX_BYTES`], what entries cached on their first compilation and
/// not reused since may hold. Large enough for a page that cycles through
/// a set of applications in frames (Speedometer: ~20 subtests, ~7 MiB of
/// scripts and modules cached per round) to find each one's code when it
/// comes round again, instead of evicting it first (see
/// docs/design-jsir.md §14.27, §14.33).
const UNUSED_MAX_BYTES: usize = 32 << 20;
/// Sources longer than this are not cached.
const MAX_ENTRY_BYTES: usize = 4 << 20;
/// Scripts and modules at least this long are cached on their first
/// compilation (shorter ones on their second).
pub(crate) const FIRST_COMPILE_MIN_BYTES: usize = 2 << 10;

/// A cached item with its cost and use (for eviction).
struct Entry<T> {
    value: T,
    /// Bytes charged against [`MAX_BYTES`].
    cost: usize,
    /// Cached on its first compilation and not looked up since.
    unused: Cell<bool>,
    /// Tick of the last lookup (or of the insertion).
    last: Cell<u64>,
    /// Identity (for eviction).
    id: u64,
    /// `CodeCache::generation` when it was inserted.
    generation: u64,
}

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
    scripts: FastHashMap<Rc<str>, Entry<Rc<CodeBlock>>>,
    /// Eval code by (source text, address of the direct eval's
    /// [`EvalInfo`], or 0 for an indirect eval).
    evals: FastHashMap<(JsStr, usize), Entry<EvalEntry>>,
    /// Dynamic functions by their synthesized source text.
    functions: FastHashMap<Rc<str>, Entry<Rc<CodeBlock>>>,
    /// Module bodies and their static information, by source text (a
    /// module record is per realm and per load; its code is not).
    modules: FastHashMap<Rc<str>, Entry<(Rc<CodeBlock>, ModuleInfo)>>,
    /// Scripts decoded from code images, by the image's address (images
    /// are static; see `Vm::eval_script_image`; not counted in `bytes`).
    images: FastHashMap<usize, Rc<CodeBlock>>,
    /// Sum of the entries' costs.
    bytes: usize,
    /// Sum of the costs of entries that are `unused`.
    unused_bytes: Cell<usize>,
    /// Lookup clock (for least-recently-used eviction).
    tick: Cell<u64>,
    /// Next entry identity.
    next_id: u64,
    /// Number of [`CodeCache::trim_unused`] calls.
    generation: u64,
    /// Disabled (`OXJS_CODE_CACHE=0`).
    off: bool,
    /// Lookups that found code (for tests and diagnostics).
    hits: Cell<u64>,
    /// Entries evicted to make room (for tests and diagnostics).
    evicted: u64,
    /// Hashes of the keys compiled once: such code is cached the second
    /// time its source is compiled, so sources that run once do not keep
    /// their code alive.
    seen: oxide_js_bytecode::hash::FastHashSet<u64>,
}

/// Keys remembered by `CodeCache::seen` before it is emptied.
const MAX_SEEN: usize = 1 << 16;

impl std::fmt::Debug for CodeCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodeCache")
            .field("scripts", &self.scripts.len())
            .field("modules", &self.modules.len())
            .field("evals", &self.evals.len())
            .field("functions", &self.functions.len())
            .field("bytes", &self.bytes)
            .field("unused_bytes", &self.unused_bytes.get())
            .field("evicted", &self.evicted)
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

/// What a cache decision is about (statistics lines).
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Script,
    Eval,
    Function,
    Module,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Script => "script",
            Kind::Eval => "eval",
            Kind::Function => "function",
            Kind::Module => "module",
        }
    }
}

/// `OXJS_CODE_CACHE_STATS=<file>`: one tab-separated line per decision,
/// `oxjs-code-cache`, Unix time in ms, event (`first`: cached on its first
/// compilation, `second`: on its second, `seen`: first compilation, not
/// cached, `template`: not cacheable, `large`: too long, `hit`, `evict`,
/// `trim`: the periodic trim, `trim-all`: the full trim),
/// kind, source bytes, then the cache's entries, source bytes and
/// (after insertions) the estimated bytes of the code it holds.
pub(crate) mod stats {
    use std::io::Write as _;
    use std::sync::{Mutex, OnceLock};

    fn target() -> Option<&'static Mutex<std::fs::File>> {
        static T: OnceLock<Option<Mutex<std::fs::File>>> = OnceLock::new();
        T.get_or_init(|| {
            let v = std::env::var("OXJS_CODE_CACHE_STATS").ok()?;
            let path = v.replace("{pid}", &std::process::id().to_string());
            let f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()?;
            Some(Mutex::new(f))
        })
        .as_ref()
    }

    /// Whether statistics are written.
    pub(crate) fn on() -> bool {
        target().is_some()
    }

    pub(crate) fn line(event: &str, kind: &str, bytes: usize, rest: &str) {
        let Some(t) = target() else { return };
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        if let Ok(mut f) = t.lock() {
            let _ = writeln!(f, "oxjs-code-cache\t{ms}\t{event}\t{kind}\t{bytes}\t{rest}");
        }
    }
}

/// Whether to evict `e` before `f` (never reused first, then least
/// recently used).
fn evict_key<T>(e: &Entry<T>) -> (bool, u64) {
    (!e.unused.get(), e.last.get())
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
            .map(|(k, e)| (k.len(), &e.value))
            .chain(self.functions.iter().map(|(k, e)| (k.len(), &e.value)))
            .chain(self.modules.iter().map(|(k, e)| (k.len(), &e.value.0)))
            .chain(
                self.evals
                    .iter()
                    .map(|((k, _), e)| (k.len() * 2, &e.value.code)),
            )
            .chain(self.images.values().map(|c| (c.source.len(), c)))
    }

    /// Number of entries (images included).
    pub(crate) fn len(&self) -> usize {
        self.scripts.len()
            + self.functions.len()
            + self.modules.len()
            + self.evals.len()
            + self.images.len()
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
        if stats::on() && self.len() > 0 {
            stats::line("trim-all", "-", self.bytes, &self.len().to_string());
        }
        self.clear();
        self.seen = Default::default();
    }

    /// Drops the entries cached on their first compilation that were not
    /// reused since before the previous call (the embedder's periodic
    /// trim: a script that a page loaded once and did not load again
    /// within a trim interval does not keep its code).
    pub(crate) fn trim_unused(&mut self) {
        let generation = self.generation;
        let mut freed = 0;
        let mut removed = 0;
        let mut keep = |cost: usize, unused: bool, g: u64| {
            if unused && g < generation {
                freed += cost;
                removed += 1;
                false
            } else {
                true
            }
        };
        self.scripts
            .retain(|_, e| keep(e.cost, e.unused.get(), e.generation));
        self.modules
            .retain(|_, e| keep(e.cost, e.unused.get(), e.generation));
        self.bytes -= freed;
        self.unused_bytes.set(self.unused_bytes.get() - freed);
        self.generation += 1;
        if removed > 0 && stats::on() {
            stats::line("trim", "-", freed, &format!("{removed}	{}", self.bytes));
        }
    }

    fn clear(&mut self) {
        self.scripts.clear();
        self.evals.clear();
        self.functions.clear();
        self.modules.clear();
        self.images.clear();
        self.bytes = 0;
        self.unused_bytes.set(0);
    }

    fn now(&self) -> u64 {
        let t = self.tick.get() + 1;
        self.tick.set(t);
        t
    }

    /// Notes a lookup of `e` (a hit).
    fn touch<T>(&self, e: &Entry<T>) {
        e.last.set(self.now());
        if e.unused.replace(false) {
            self.unused_bytes.set(self.unused_bytes.get() - e.cost);
        }
        self.hits.set(self.hits.get() + 1);
    }

    /// Evicts entries until `need` more bytes fit in [`MAX_BYTES`] and, if
    /// `unused_need` is not 0, that many more fit in
    /// [`UNUSED_MAX_BYTES`] (then only never-reused entries are evicted).
    fn evict(&mut self, need: usize, unused_need: usize) {
        let over = (self.bytes + need).saturating_sub(MAX_BYTES);
        let unused_over = if unused_need == 0 {
            0
        } else {
            (self.unused_bytes.get() + unused_need).saturating_sub(UNUSED_MAX_BYTES)
        };
        if over == 0 && unused_over == 0 {
            return;
        }
        // Candidates in eviction order; free an eighth of the budget
        // exceeded more than needed so that a full cache does not sort on
        // every insertion.
        let mut all: Vec<((bool, u64), usize, u64, bool)> = Vec::new();
        fn collect<K, T>(
            m: &FastHashMap<K, Entry<T>>,
            out: &mut Vec<((bool, u64), usize, u64, bool)>,
        ) {
            out.extend(
                m.values()
                    .map(|e| (evict_key(e), e.cost, e.id, e.unused.get())),
            );
        }
        collect(&self.scripts, &mut all);
        collect(&self.modules, &mut all);
        collect(&self.evals, &mut all);
        collect(&self.functions, &mut all);
        all.sort_unstable_by_key(|c| c.0);
        let (slack, unused_slack) = (MAX_BYTES / 8, UNUSED_MAX_BYTES / 8);
        let mut freed = 0;
        let mut unused_freed = 0;
        let mut victims = oxide_js_bytecode::hash::FastHashSet::default();
        for (_, cost, id, unused) in all {
            let need_total = over > 0 && freed < over + slack;
            let need_unused = unused_over > 0 && unused_freed < unused_over + unused_slack;
            if !need_total && !need_unused {
                break;
            }
            if !need_total && !unused {
                // Only never-reused entries count against the unused share.
                break;
            }
            freed += cost;
            if unused {
                unused_freed += cost;
            }
            victims.insert(id);
        }
        let mut removed = 0;
        let mut keep = |e_id: u64| {
            if victims.contains(&e_id) {
                removed += 1;
                false
            } else {
                true
            }
        };
        self.scripts.retain(|_, e| keep(e.id));
        self.modules.retain(|_, e| keep(e.id));
        self.evals.retain(|_, e| keep(e.id));
        self.functions.retain(|_, e| keep(e.id));
        self.bytes -= freed;
        self.unused_bytes
            .set(self.unused_bytes.get() - unused_freed);
        self.evicted += removed;
        if stats::on() {
            stats::line("evict", "-", freed, &format!("{removed}\t{}", self.bytes));
        }
    }

    /// Decides whether to cache an entry of `cost` bytes with key `key`
    /// (`first`: cacheable on its first compilation), making room for it;
    /// `None` if it is not cached (disabled, too large, or compiled for
    /// the first time), else whether it is cached on its first compilation.
    fn reserve(
        &mut self,
        kind: Kind,
        key: impl std::hash::Hash,
        cost: usize,
        first: bool,
    ) -> Option<bool> {
        use std::hash::BuildHasher;
        if self.off {
            return None;
        }
        if cost > MAX_ENTRY_BYTES {
            stats::line("large", kind.name(), cost, "");
            return None;
        }
        let first = first && cost >= FIRST_COMPILE_MIN_BYTES;
        if !first {
            let h = oxide_js_bytecode::hash::FastBuildHasher::default().hash_one(key);
            if self.seen.len() >= MAX_SEEN {
                self.seen.clear();
            }
            if self.seen.insert(h) {
                stats::line("seen", kind.name(), cost, "");
                return None;
            }
        }
        self.evict(cost, if first { cost } else { 0 });
        self.bytes += cost;
        if first {
            self.unused_bytes.set(self.unused_bytes.get() + cost);
        }
        Some(first)
    }

    fn entry<T>(&mut self, value: T, cost: usize, first: bool) -> Entry<T> {
        self.next_id += 1;
        Entry {
            value,
            cost,
            unused: Cell::new(first),
            last: Cell::new(self.now()),
            id: self.next_id,
            generation: self.generation,
        }
    }

    /// Writes the statistics line of an insertion.
    fn inserted(&self, kind: Kind, cost: usize, first: bool) {
        if stats::on() {
            let (code, trees, sources) = crate::memreport::code_bytes(self.entries().map(|e| e.1));
            stats::line(
                if first { "first" } else { "second" },
                kind.name(),
                cost,
                &format!(
                    "{}\t{}\t{}\t{code}\t{trees}\t{sources}",
                    self.len(),
                    self.bytes,
                    self.unused_bytes.get()
                ),
            );
        }
    }

    /// Notes that code of `kind` with a source of `bytes` was not cached
    /// because it is not [`cacheable`] (statistics only).
    pub(crate) fn not_cacheable(&self, kind: Kind, bytes: usize) {
        stats::line("template", kind.name(), bytes, "");
    }

    /// Number of lookups that found code.
    pub(crate) fn hits(&self) -> u64 {
        self.hits.get()
    }

    /// Number of entries evicted to make room.
    #[cfg(test)]
    pub(crate) fn evicted(&self) -> u64 {
        self.evicted
    }

    pub(crate) fn script(&self, source: &str) -> Option<Rc<CodeBlock>> {
        if self.off {
            return None;
        }
        let e = self.scripts.get(source)?;
        self.touch(e);
        stats::line("hit", "script", source.len(), "");
        Some(e.value.clone())
    }

    pub(crate) fn insert_script(&mut self, source: Rc<str>, code: &Rc<CodeBlock>) {
        let cost = source.len();
        if let Some(first) = self.reserve(Kind::Script, (0u8, &*source), cost, true) {
            let e = self.entry(code.clone(), cost, first);
            if let Some(old) = self.scripts.insert(source, e) {
                self.forget(&old);
            }
            self.inserted(Kind::Script, cost, first);
        }
    }

    /// Takes back the cost of `old`, replaced by a new entry.
    fn forget<T>(&mut self, old: &Entry<T>) {
        self.bytes -= old.cost;
        if old.unused.get() {
            self.unused_bytes.set(self.unused_bytes.get() - old.cost);
        }
    }

    pub(crate) fn eval(&self, source: &JsStr, site: usize) -> Option<Rc<CodeBlock>> {
        if self.off {
            return None;
        }
        let e = self.evals.get(&(source.clone(), site))?;
        self.touch(e);
        Some(e.value.code.clone())
    }

    pub(crate) fn insert_eval(
        &mut self,
        source: JsStr,
        info: Option<Rc<EvalInfo>>,
        code: &Rc<CodeBlock>,
    ) {
        let site = eval_site(info.as_ref());
        let cost = source.len() * 2;
        if let Some(first) = self.reserve(Kind::Eval, (1u8, &source, site), cost, false) {
            let e = self.entry(
                EvalEntry {
                    code: code.clone(),
                    _info: info,
                },
                cost,
                first,
            );
            if let Some(old) = self.evals.insert((source, site), e) {
                self.forget(&old);
            }
            self.inserted(Kind::Eval, cost, first);
        }
    }

    /// The code decoded from the image at `addr`.
    pub(crate) fn image(&self, addr: usize) -> Option<Rc<CodeBlock>> {
        if self.off {
            return None;
        }
        let c = self.images.get(&addr).cloned();
        if c.is_some() {
            self.hits.set(self.hits.get() + 1);
        }
        c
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
        let e = self.modules.get(source)?;
        self.touch(e);
        stats::line("hit", "module", source.len(), "");
        Some(e.value.clone())
    }

    pub(crate) fn insert_module(
        &mut self,
        source: Rc<str>,
        code: &Rc<CodeBlock>,
        info: &ModuleInfo,
    ) {
        let cost = source.len();
        if let Some(first) = self.reserve(Kind::Module, (3u8, &*source), cost, true) {
            let e = self.entry((code.clone(), info.clone()), cost, first);
            if let Some(old) = self.modules.insert(source, e) {
                self.forget(&old);
            }
            self.inserted(Kind::Module, cost, first);
        }
    }

    pub(crate) fn function(&self, source: &str) -> Option<Rc<CodeBlock>> {
        if self.off {
            return None;
        }
        let e = self.functions.get(source)?;
        self.touch(e);
        Some(e.value.clone())
    }

    pub(crate) fn insert_function(&mut self, source: Rc<str>, code: &Rc<CodeBlock>) {
        let cost = source.len();
        if let Some(first) = self.reserve(Kind::Function, (2u8, &*source), cost, false) {
            let e = self.entry(code.clone(), cost, first);
            if let Some(old) = self.functions.insert(source, e) {
                self.forget(&old);
            }
            self.inserted(Kind::Function, cost, first);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code() -> Rc<CodeBlock> {
        let p = oxide_js_parser::parse_script("1").unwrap();
        oxide_js_bytecode::compile_script_lazy(p, Rc::from("1")).unwrap()
    }

    fn src(tag: usize, len: usize) -> Rc<str> {
        let mut s = format!("/*{tag}*/");
        s.extend(std::iter::repeat_n(' ', len - s.len()));
        Rc::from(s)
    }

    #[test]
    fn long_scripts_are_cached_on_first_compilation_short_ones_on_second() {
        let mut c = CodeCache::default();
        let k = code();
        let long = src(1, FIRST_COMPILE_MIN_BYTES);
        c.insert_script(long.clone(), &k);
        assert!(
            c.script(&long).is_some(),
            "long: cached when first compiled"
        );
        let short = src(2, 100);
        c.insert_script(short.clone(), &k);
        assert!(c.script(&short).is_none(), "short: only remembered");
        c.insert_script(short.clone(), &k);
        assert!(
            c.script(&short).is_some(),
            "short: cached when compiled again"
        );
        // Modules follow scripts; eval code and dynamic functions are
        // cached from their second compilation whatever their length.
        let m = src(3, FIRST_COMPILE_MIN_BYTES);
        let p = oxide_js_parser::parse_module("export {}").unwrap();
        let (mk, info) = oxide_js_bytecode::compile_module_lazy(p, Rc::from("export {}")).unwrap();
        c.insert_module(m.clone(), &mk, &info);
        assert!(c.module(&m).is_some());
        let f = src(4, FIRST_COMPILE_MIN_BYTES);
        c.insert_function(f.clone(), &k);
        assert!(c.function(&f).is_none());
        c.insert_function(f.clone(), &k);
        assert!(c.function(&f).is_some());
    }

    #[test]
    fn periodic_trims_drop_entries_not_reused_for_an_interval() {
        let mut c = CodeCache::default();
        let k = code();
        let (a, b, d) = (
            src(1, FIRST_COMPILE_MIN_BYTES),
            src(2, FIRST_COMPILE_MIN_BYTES),
            src(3, FIRST_COMPILE_MIN_BYTES),
        );
        c.insert_script(a.clone(), &k);
        c.insert_script(b.clone(), &k);
        c.trim_unused();
        assert!(c.scripts.contains_key(&a), "kept for a whole interval");
        assert!(c.script(&b).is_some());
        c.insert_script(d.clone(), &k);
        c.trim_unused();
        assert!(!c.scripts.contains_key(&a), "not reused: dropped");
        assert!(c.scripts.contains_key(&b) && c.scripts.contains_key(&d));
        assert_eq!(c.bytes, 2 * FIRST_COMPILE_MIN_BYTES);
        assert_eq!(c.unused_bytes.get(), FIRST_COMPILE_MIN_BYTES);
    }

    #[test]
    fn eviction_is_least_recently_used_never_reused_first() {
        let mut c = CodeCache::default();
        let k = code();
        let n = MAX_ENTRY_BYTES;
        let fit = UNUSED_MAX_BYTES / n;
        // The first two entries are reused (the first one last), the
        // others are not.
        let s: Vec<Rc<str>> = (0..fit + 3).map(|i| src(i, n)).collect();
        c.insert_script(s[0].clone(), &k);
        c.insert_script(s[1].clone(), &k);
        assert!(c.script(&s[1]).is_some());
        assert!(c.script(&s[0]).is_some());
        // The unused share is full of never-reused entries: one more
        // evicts the oldest of them, not the reused ones.
        for x in &s[2..2 + fit] {
            c.insert_script(x.clone(), &k);
        }
        assert_eq!(c.evicted(), 0);
        let newest = &s[2 + fit];
        c.insert_script(newest.clone(), &k);
        assert!(c.evicted() >= 1);
        assert!(c.scripts.contains_key(newest));
        assert!(c.scripts.contains_key(&s[0]) && c.scripts.contains_key(&s[1]));
        assert!(!c.scripts.contains_key(&s[2]));
        assert!(c.bytes <= MAX_BYTES && c.unused_bytes.get() <= UNUSED_MAX_BYTES);
        // Reused entries are evicted least recently used first once the
        // never-reused ones are gone.
        for x in &s[2..] {
            if c.scripts.contains_key(x) {
                assert!(c.script(x).is_some());
            }
        }
        // Reused entries up to the total budget.
        let t: Vec<Rc<str>> = (100..100 + MAX_BYTES / n - 2).map(|i| src(i, n)).collect();
        for x in &t {
            c.insert_script(x.clone(), &k);
            assert!(c.script(x).is_some());
        }
        assert!(c.bytes <= MAX_BYTES);
        assert!(!c.scripts.contains_key(&s[1]), "least recently used goes");
        assert!(c.scripts.contains_key(t.last().unwrap()));
        let total: usize = c.scripts.values().map(|e| e.cost).sum();
        assert_eq!(total, c.bytes);
    }

    #[test]
    fn frames_cycled_through_find_their_code_the_next_round() {
        // Speedometer-like: 20 applications loaded in turn, each with
        // scripts and modules cached on their first compilation, then the
        // same 20 again: every source of the second round hits.
        let mut c = CodeCache::default();
        let k = code();
        let apps: Vec<Vec<Rc<str>>> = (0..20)
            .map(|a| (0..6).map(|i| src(a * 100 + i, 200 << 10)).collect())
            .collect();
        for app in &apps {
            for x in app {
                if c.script(x).is_none() {
                    c.insert_script(x.clone(), &k);
                }
            }
        }
        assert_eq!(c.hits(), 0);
        for app in &apps {
            for x in app {
                assert!(c.script(x).is_some());
            }
        }
        assert_eq!(c.hits(), 120);
        assert_eq!(c.evicted(), 0);
        assert_eq!(c.unused_bytes.get(), 0);
    }
}
