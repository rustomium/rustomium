//! `OXJS_IC_STATS=1`: what the inline caches of named property access do.
//!
//! Counts, per thread, how every `GetNamed` / `SetNamed` the VM executes
//! out of line was answered (by which kind of cache entry, by the
//! megamorphic cache, or by the generic lookup), why a generic lookup could
//! not be cached, which property names took the generic lookup most, and
//! how calls reached their callee. The interpreter's inline own-data hits
//! are counted too; compiled code's inline hits are not (it does not call
//! the VM for them), so complete numbers need `OXJS_JIT=0`.
//!
//! The report is one line, `oxjs-ic-stats {json}`, written to stderr when a
//! VM is dropped, or appended to the file `OXJS_IC_STATS_FILE` names. With
//! `OXJS_IC_STATS_EVERY=<n>` it is also written after every `n`-th garbage
//! collection (for VMs that are never dropped): each line holds everything
//! the thread counted so far.
//!
//! Off (the default), each counting site costs one load and one predicted
//! branch.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

static ON: AtomicBool = AtomicBool::new(false);
static VERIFY: AtomicBool = AtomicBool::new(false);
static INIT: AtomicU8 = AtomicU8::new(0);

/// Whether `OXJS_IC_VERIFY=1`: every load or store the VM answers from a
/// cache entry out of line is checked against a lookup along the
/// receiver's prototype chain, and a difference panics (a stale or wrong
/// entry would otherwise be a silent wrong answer). For test runs.
#[inline(always)]
pub(crate) fn verify() -> bool {
    VERIFY.load(Ordering::Relaxed)
}

/// Whether the counters are on.
#[inline(always)]
pub(crate) fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Switches the cross-check of `OXJS_IC_VERIFY` on or off for the process
/// (for tests; the environment variable is read when the first VM is
/// created).
pub fn set_verify(on: bool) {
    VERIFY.store(on, Ordering::Relaxed);
}

/// Reads `OXJS_IC_STATS` and `OXJS_IC_VERIFY` (once per process; called
/// when a VM is created).
pub(crate) fn init() {
    if INIT.swap(1, Ordering::Relaxed) == 0 {
        let set = |name: &str| std::env::var(name).is_ok_and(|v| v.trim() == "1");
        if set("OXJS_IC_STATS") {
            ON.store(true, Ordering::Relaxed);
        }
        if set("OXJS_IC_VERIFY") {
            VERIFY.store(true, Ordering::Relaxed);
        }
    }
}

macro_rules! counters {
    ($($name:ident => $text:literal,)*) => {
        /// What is counted.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[repr(u8)]
        #[allow(dead_code)]
        pub(crate) enum C { $($name,)* }
        const NAMES: &[&str] = &[$($text,)*];
    };
}

counters! {
    // Loads (`GetNamed`).
    LoadOwn => "load_own",
    LoadPic => "load_pic",
    LoadOwnAccessor => "load_own_accessor",
    LoadProtoData => "load_proto_data",
    LoadProtoAccessor => "load_proto_accessor",
    LoadMissing => "load_missing",
    LoadArrayLength => "load_array_length",
    LoadPrim => "load_prim",
    LoadXOwn => "load_x_own",
    LoadXOwnAccessor => "load_x_own_accessor",
    LoadXProtoData => "load_x_proto_data",
    LoadXProtoAccessor => "load_x_proto_accessor",
    LoadXMissing => "load_x_missing",
    LoadMega => "load_mega",
    // Megamorphic data hits answered by compiled code's fast helper.
    LoadMegaFast => "load_mega_fast",
    LoadSlowFilled => "load_slow_filled",
    LoadSlowUncacheable => "load_slow_uncacheable",
    // Why a generic load was not cacheable.
    LoadWhyHostExotic => "load_why_recv_host_exotic",
    LoadWhyProxy => "load_why_recv_proxy",
    LoadWhyRecvKind => "load_why_recv_kind",
    LoadWhyRecvDict => "load_why_recv_dict",
    LoadWhyProtoDict => "load_why_proto_dict",
    LoadWhyProtoKind => "load_why_proto_kind",
    LoadWhyDepth => "load_why_depth",
    LoadWhyDynamicKey => "load_why_dynamic_key",
    LoadWhyPrim => "load_why_primitive",
    LoadWhyOther => "load_why_other",
    // Stores (`SetNamed`).
    StoreOwn => "store_own",
    StorePic => "store_pic",
    StoreAdd => "store_add",
    StoreSetter => "store_setter",
    StoreXOwn => "store_x_own",
    StoreXAdd => "store_x_add",
    StoreXSetter => "store_x_setter",
    StoreMega => "store_mega",
    StoreSlowFilled => "store_slow_filled",
    StoreSlowUncacheable => "store_slow_uncacheable",
    // Why a generic store was not cacheable.
    StoreWhyAccessor => "store_why_accessor",
    StoreWhyHostExotic => "store_why_recv_host_exotic",
    StoreWhyRecvKind => "store_why_recv_kind",
    StoreWhyRecvDict => "store_why_recv_dict",
    StoreWhyProtoDict => "store_why_proto_dict",
    StoreWhyProtoKind => "store_why_proto_kind",
    StoreWhyDepth => "store_why_depth",
    StoreWhyReadOnly => "store_why_read_only",
    StoreWhyPrim => "store_why_primitive",
    StoreWhyOther => "store_why_other",
    // Getter and setter calls from a cache entry.
    GetterBytecode => "getter_bytecode",
    GetterNative => "getter_native",
    GetterNativeFast => "getter_native_fast",
    GetterNativeDirect => "getter_native_direct",
    // Getters compiled code called after checking the site's guards
    // itself (`Vm::jit_call_getter`), and bytecode getters the accessor
    // helper called directly (`Vm::jit_get_accessor`).
    GetterJitInline => "getter_jit_inline",
    GetterJitBytecode => "getter_jit_bytecode",
    GetterOther => "getter_other",
    SetterBytecode => "setter_bytecode",
    SetterNative => "setter_native",
    SetterNativeFast => "setter_native_fast",
    SetterOther => "setter_other",
    // Calls (`Call`).
    CallBytecode => "call_bytecode",
    // Built-ins compiled code identified at a call and ran through
    // `Vm::jit_call_intrinsic`.
    CallIntrinsic => "call_intrinsic",
    CallNative => "call_native",
    CallNativeFast => "call_native_fast",
    CallSpecial => "call_special",
    CallOther => "call_other",
    // Bytecode functions called back through `Vm::call` (from a built-in
    // such as `Array.prototype.map`, a promise job or the embedder); by
    // caller in `slow_names` (design-js-perf-plan.md V5).
    Callback => "callback",
    // Of those, the calls a built-in made through a prepared callback
    // (`Vm::call_callback`, V5 step 2).
    CallbackFast => "callback_fast",
    // Calls of plain bytecode functions through `Vm::call` on the same
    // path (one call each: proxy traps, accessors, jobs).
    CallbackOnce => "callback_once",
    // Of `callback_fast` and `callback_once`, those answered by compiled
    // code without the interpreter loop.
    CallbackJit => "callback_jit",
    // `hasOwnProperty` answered without running the built-in.
    CallHasOwnFast => "call_has_own_fast",
    // Of those with a string key on an ordinary object: answered by the
    // keyed megamorphic table (own / not own), and absent entries added
    // after a miss (`OXJS_HAS_OWN_ABSENT`).
    HasOwnTableTrue => "has_own_table_true",
    HasOwnTableFalse => "has_own_table_false",
    HasOwnAbsentAdd => "has_own_absent_add",
    // `f.apply(x, arguments)` with the arguments object elided, answered
    // without it.
    CallApplyArgs => "call_apply_args",
    // Proxy traps found by the keyed megamorphic cache, and proxy `get`s
    // whose invariant check was skipped (ordinary target, configurable or
    // absent property; `OXJS_PROXY_FAST`).
    ProxyTrapTable => "proxy_trap_table",
    ProxyGetNoCheck => "proxy_get_no_check",
    // Keyed access out of the element fast paths.
    KeyedGetIndex => "keyed_get_index_slow",
    KeyedGetIndexArguments => "keyed_get_index_arguments",
    KeyedGetIndexHost => "keyed_get_index_host",
    KeyedGetIndexString => "keyed_get_index_string",
    KeyedGetStringFast => "keyed_get_string_fast",
    // String-key data hits answered by compiled code's fast helper.
    KeyedGetStringJit => "keyed_get_string_jit",
    KeyedGetSite => "keyed_get_site",
    KeyedGetMega => "keyed_get_mega",
    KeyedGetString => "keyed_get_string",
    KeyedGetOther => "keyed_get_other",
    KeyedSetIndex => "keyed_set_index_slow",
    KeyedSetString => "keyed_set_string",
    // String-key stores answered by the megamorphic cache's store entries.
    KeyedSetMega => "keyed_set_mega",
    // Of those, answered by compiled code's fast helper.
    KeyedSetMegaJit => "keyed_set_mega_jit",
    KeyedSetOther => "keyed_set_other",
    // Compiled code's keyed accesses, strict equalities and lazy accessor
    // sites that reached the VM, by kind (details in `slow_names`).
    JitKeyedGet => "jit_keyed_get",
    JitKeyedSet => "jit_keyed_set",
    JitKeyedStrMiss => "jit_keyed_str_miss",
    JitStrictEq => "jit_strict_eq",
    JitLazyAccessor => "jit_lazy_accessor",
}

/// The counter of a load answered by a site of kind `kind`.
pub(crate) fn load_counter(kind: u8) -> C {
    use crate::ic::kind as k;
    match kind {
        k::OWN_DATA => C::LoadOwn,
        k::OWN_ACCESSOR => C::LoadOwnAccessor,
        k::PROTO_DATA => C::LoadProtoData,
        k::PROTO_ACCESSOR => C::LoadProtoAccessor,
        k::MISSING => C::LoadMissing,
        k::ARRAY_LENGTH => C::LoadArrayLength,
        k::X_OWN_DATA => C::LoadXOwn,
        k::X_OWN_ACCESSOR => C::LoadXOwnAccessor,
        k::X_PROTO_DATA => C::LoadXProtoData,
        k::X_PROTO_ACCESSOR => C::LoadXProtoAccessor,
        k::X_MISSING => C::LoadXMissing,
        _ => C::LoadWhyOther,
    }
}

/// The counter of a store answered by a site of kind `kind`.
pub(crate) fn store_counter(kind: u8) -> C {
    use crate::ic::kind as k;
    match kind {
        k::OWN_DATA => C::StoreOwn,
        k::ADD => C::StoreAdd,
        k::SETTER => C::StoreSetter,
        k::X_OWN_DATA => C::StoreXOwn,
        k::X_ADD => C::StoreXAdd,
        k::X_SETTER => C::StoreXSetter,
        _ => C::StoreWhyOther,
    }
}

#[derive(Default)]
struct Stats {
    counts: Vec<u64>,
    /// Generic lookups by (reason, property name).
    slow_names: HashMap<(u8, String), u64>,
}

thread_local! {
    static STATS: RefCell<Stats> = RefCell::new(Stats::default());
}

/// Counts one `c`.
#[cold]
#[inline(never)]
pub(crate) fn count(c: C) {
    STATS.with(|s| {
        let mut s = s.borrow_mut();
        if s.counts.is_empty() {
            s.counts.resize(NAMES.len(), 0);
        }
        s.counts[c as usize] += 1;
    });
}

/// Counts a generic lookup of `name` that was not cacheable for `why`.
#[cold]
#[inline(never)]
pub(crate) fn slow(why: C, name: &crate::value::PropertyKey) {
    count(why);
    STATS.with(|s| {
        let mut s = s.borrow_mut();
        // Bounded: a page with generated names must not grow it for ever.
        if s.slow_names.len() < 20_000 {
            let n = match name {
                crate::value::PropertyKey::String(n) => {
                    let mut t = n.to_rust_string();
                    t.truncate(48);
                    t
                }
                crate::value::PropertyKey::Symbol(_) => "<symbol>".to_owned(),
                crate::value::PropertyKey::Index(_) => "<index>".to_owned(),
            };
            *s.slow_names.entry((why as u8, n)).or_insert(0) += 1;
        }
    });
}

thread_local! {
    /// The handle of the native function running innermost (counters on).
    static NATIVE: std::cell::Cell<Option<oxide_js_gc::Handle>> = const { std::cell::Cell::new(None) };
}

/// Notes that native function `f` starts running (`None`: back to the
/// caller); returns the previous one.
pub(crate) fn set_native(f: Option<oxide_js_gc::Handle>) -> Option<oxide_js_gc::Handle> {
    NATIVE.with(|n| n.replace(f))
}

/// The handle of the native function running innermost, if any.
pub(crate) fn native() -> Option<oxide_js_gc::Handle> {
    NATIVE.with(std::cell::Cell::get)
}

/// Counts `why` under name `name` (in `slow_names`).
#[cold]
#[inline(never)]
pub(crate) fn named(why: C, name: &str) {
    count(why);
    STATS.with(|s| {
        let mut s = s.borrow_mut();
        if s.slow_names.len() < 20_000 {
            let mut t = name.to_owned();
            t.truncate(48);
            *s.slow_names.entry((why as u8, t)).or_insert(0) += 1;
        }
    });
}

/// The report (see the module docs), or `None` when nothing was counted.
pub(crate) fn json() -> Option<String> {
    STATS.with(|s| {
        let s = s.borrow();
        if s.counts.iter().all(|&c| c == 0) {
            return None;
        }
        let mut out = String::from("{");
        let _ = write!(out, "\"pid\":{}", std::process::id());
        for (i, n) in NAMES.iter().enumerate() {
            if s.counts[i] != 0 {
                let _ = write!(out, ",\"{n}\":{}", s.counts[i]);
            }
        }
        let mut top: Vec<_> = s.slow_names.iter().collect();
        top.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        out.push_str(",\"slow_names\":[");
        for (i, ((why, name), n)) in top.into_iter().take(80).enumerate() {
            if i > 0 {
                out.push(',');
            }
            let name: String = name
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || "_$-.<> ".contains(c) {
                        c
                    } else {
                        '?'
                    }
                })
                .collect();
            let _ = write!(out, "[\"{name}\",\"{}\",{n}]", NAMES[*why as usize]);
        }
        out.push_str("]}");
        Some(out)
    })
}

/// Collections between reports (`OXJS_IC_STATS_EVERY`; 0: only when a VM is
/// dropped).
pub(crate) fn every() -> usize {
    static EVERY: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *EVERY.get_or_init(|| {
        std::env::var("OXJS_IC_STATS_EVERY")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
    })
}

/// Writes the report: to stderr, or appended to the file
/// `OXJS_IC_STATS_FILE` names.
pub(crate) fn emit() {
    use std::io::Write as _;
    if !on() {
        return;
    }
    let Some(json) = json() else {
        return;
    };
    let line = format!("oxjs-ic-stats {json}");
    if let Some(path) = std::env::var_os("OXJS_IC_STATS_FILE")
        && let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let _ = writeln!(f, "{line}");
        return;
    }
    eprintln!("{line}");
}

/// Environment switches that disable one kind of inline cache each (for
/// bisecting; all caches are on by default). Read once per process.
#[derive(Debug, Clone, Copy)]
pub struct IcKnobs {
    /// `OXJS_IC_DICT=0`: no entries for dictionary-mode receivers or
    /// through dictionary-mode prototypes.
    pub dict: bool,
    /// `OXJS_IC_DEEP=0`: no entries deeper than four prototype levels.
    pub deep: bool,
    /// `OXJS_IC_SETTER=0`: no setter entries (`SetNamed` reaching an
    /// accessor).
    pub setter: bool,
    /// `OXJS_IC_HOST=0`: no entries for host object receivers.
    pub host: bool,
    /// `OXJS_IC_NATIVE_ACCESSOR=0`: native getters and setters are called
    /// through the generic call path instead of directly from the entry.
    pub native_accessor: bool,
    /// `OXJS_NATIVE_CALL_FAST=0`: `Call` of a native function takes the
    /// generic path.
    pub native_call: bool,
    /// `OXJS_IC_KEYED=0`: keyed access with a string key takes the generic
    /// path.
    pub keyed: bool,
    /// `OXJS_IC_ARGUMENTS=0`: arguments objects and typed arrays are not
    /// receivers (or prototype-chain members) of any site.
    pub arguments: bool,
    /// `OXJS_IC_PRIM_MISSING=0`: no entries for properties missing from a
    /// primitive's prototype chain.
    pub prim_missing: bool,
    /// `OXJS_HAS_OWN_ABSENT=0`: `hasOwnProperty` misses add no absent
    /// entries to the keyed megamorphic table (and string keys are answered
    /// as before them).
    pub has_own_absent: bool,
}

/// The switches (see [`IcKnobs`]).
#[inline]
pub fn knobs() -> &'static IcKnobs {
    static KNOBS: std::sync::OnceLock<IcKnobs> = std::sync::OnceLock::new();
    KNOBS.get_or_init(|| {
        let on = |name: &str| !std::env::var(name).is_ok_and(|v| v.trim() == "0");
        IcKnobs {
            dict: on("OXJS_IC_DICT"),
            deep: on("OXJS_IC_DEEP"),
            setter: on("OXJS_IC_SETTER"),
            host: on("OXJS_IC_HOST"),
            native_accessor: on("OXJS_IC_NATIVE_ACCESSOR"),
            native_call: on("OXJS_NATIVE_CALL_FAST"),
            keyed: on("OXJS_IC_KEYED"),
            arguments: on("OXJS_IC_ARGUMENTS"),
            prim_missing: on("OXJS_IC_PRIM_MISSING"),
            has_own_absent: on("OXJS_HAS_OWN_ABSENT"),
        }
    })
}
