//! V8's mjsunit tests against oxide-js (`cargo xtask mjsunit [filter]`).
//!
//! Mirrors V8's test runner (`test/mjsunit/testcfg.py`, `tools/testrunner`):
//! each test file runs after the `mjsunit.js` harness (unless it says
//! `// NO HARNESS`), with the files of its `// Files:` header in between;
//! `*.mjs` files run as modules. A test passes when it completes without an
//! uncaught exception (the d8 exit code would be 0) and leaves no unhandled
//! promise rejection; with `// Flags: --throws` it passes only if it throws.
//!
//! The d8 shell functions the tests use are provided by [`D8_PRELUDE`] and
//! native functions (`print`, `printErr`, `quit`, `gc` with `--expose-gc`,
//! `version`, `load`, `read`, `readbuffer`, `d8.file.execute`,
//! `setTimeout`, `performance.now`). `gc({execution: 'async'})` collects
//! in a task of its own and returns a promise, as in d8; the cleanup tasks
//! of FinalizationRegistries join the `setTimeout` queue when the collector
//! queues them (after the task that collected). With `--allow-natives-syntax`, V8
//! runtime calls `%Name(...)` are rewritten to `__v8.Name(...)` before
//! parsing: optimisation hints are no-ops ([`NOOP_NATIVES`]) and a few
//! natives have a JavaScript equivalent ([`SHIM_NATIVES`]). Tests that need
//! anything else (V8 introspection such as `%HasFastProperties`, other
//! natives, flags that change semantics, `Realm`, workers, …) are skipped
//! and counted as unimplemented, with the reason in the JSON report.
//! Entries of `mjsunit.status` that skip a test, mark it slow, or expect it
//! to fail or flake in V8 are skipped too.
//!
//! Tests run in worker processes (`cargo xtask mjsunit --worker`), so an
//! engine crash that aborts the process (stack overflow, fault in JIT code)
//! is reported as "crashed" and the run goes on. Each test has a step
//! budget and a wall-clock limit.
//!
//! `--jit`, `--no-jit` and `--jit-threshold <n>` select the engine
//! configuration as for `cargo xtask test262`; the expectations are the
//! same for all (the runner skips tests whose result depends on speed).
//! To debug one test, run a worker by hand: `echo es6/foo.js | MJSUNIT_PANICS=1
//! target/debug/xtask mjsunit --worker` (panic messages go to stderr).

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitCode, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use oxide_js::{Context, FsLoader, JsError, ModuleLoader, Runtime};

use crate::report::{self, Options, Outcome};
use crate::suites::{self, V8};

/// Interpreter steps per test before it counts as a timeout.
const STEP_LIMIT: u64 = 100_000_000;
/// Live heap cells per test.
const HEAP_LIMIT: usize = 4_000_000;
/// Wall-clock limit per test inside a worker (the engine is interrupted).
/// Generous: tests slower than a few seconds are in [`SLOW_TESTS`].
const TIME_LIMIT: Duration = Duration::from_secs(30);
/// Wall-clock limit after which the parent kills an unresponsive worker
/// (the engine did not stop at the interrupt).
const KILL_LIMIT: Duration = Duration::from_secs(90);

// ------------------------------------------------------------------ skip data

/// Subdirectories of `test/mjsunit` that are not run, with the reason.
const EXCLUDED_DIRS: &[(&str, &str)] = &[
    // Tests of V8's tooling (log processors, tick processor); they load
    // files from V8's `tools/` directory, which is not checked out.
    ("tools/", "V8 tooling test"),
];

/// Tests whose result would depend on the machine or the build: those that
/// take more than about 3 s in a debug build (10 s with `--jit-threshold 0`,
/// the slowest configuration) or hang, and a few that depend on the clock or
/// on native stack depth (commented). Each run lists the tests that took a
/// second or more under `slowest` in `target/conformance/<run>.json`.
const SLOW_TESTS: &[&str] = &[
    "array-reduce.js",
    "ascii-regexp-subject.js",
    "compiler/division-by-constant.js",
    "compiler/regress-445907.js",
    "compiler/regress-625966.js",
    "compiler/regress-crbug-1520697.js",
    "es6/big-weakmap.js",
    "es6/block-conflicts.js",
    "es6/instanceof-proxies.js",
    "es6/proxies-json.js",
    "harmony/bigint/div-special-cases.js",
    "harmony/bigint/mod-fold.js",
    "harmony/object-groupby.js",
    "harmony/well-formed-json-stringify-checked.js",
    "harmony/well-formed-json-stringify-unchecked.js",
    "ignition/regress-672027.js",
    "lower_limits_mode/regress/regress-crbug-405910175-map.js",
    "lower_limits_mode/regress/regress-crbug-405910175-set.js",
    "maglev/regress-429656023.js",
    "maglev/regress-432847895.js",
    "maglev/regress-569376794-2.js",
    "maglev/regress-579024243.js",
    "mul-exhaustive-part1.js",
    "mul-exhaustive-part10.js",
    "mul-exhaustive-part2.js",
    "mul-exhaustive-part3.js",
    "mul-exhaustive-part4.js",
    "mul-exhaustive-part5.js",
    "mul-exhaustive-part6.js",
    "mul-exhaustive-part7.js",
    "mul-exhaustive-part8.js",
    "mul-exhaustive-part9.js",
    "numops-fuzz-part4.js",
    "random-bit-correlations.js",
    "regress/regress-10931.js",
    "regress/regress-1132.js",
    "regress/regress-1139782.js",
    "regress/regress-1447343.js",
    "regress/regress-1449567.js",
    "regress/regress-331074427.js",
    "regress/regress-491.js",
    "regress/regress-492.js",
    "regress/regress-506499280.js",
    "regress/regress-522126182.js",
    "regress/regress-524.js",
    "regress/regress-525472602.js",
    "regress/regress-563716534.js",
    "regress/regress-566974791.js",
    "regress/regress-567827593.js",
    "regress/regress-578775.js",
    "regress/regress-599414-array-concat-fast-path.js",
    "regress/regress-689016.js",
    "regress/regress-862433.js",
    "regress/regress-91008.js",
    "regress/regress-923723.js",
    "regress/regress-944945.js",
    "regress/regress-crbug-1191886.js",
    // Recurses until the native stack overflows: in a release build, which
    // uses less stack per frame, the step budget runs out first.
    "regress/regress-crbug-1235182.js",
    // Busy-wait on the clock: the steps they take depend on the speed.
    "maglev/maglev-508811474.js",
    "regress/regress-memory-pool-release-task.js",
    "regress/regress-crbug-503557995-b.js",
    "regress/regress-crbug-503557995.js",
    "regress/regress-crbug-820312.js",
    "regress/regress-crbug-902610-2.js",
    "regress/regress-crbug-902672.js",
    "regress/regress-crbug-979401.js",
    "regress/wasm/regress-325359458.js",
    "regress/wasm/regress-577242075.js",
    "regress/wasm/regress-824681.js",
    "regress/wasm/regress-9017.js",
    "regress/wasm/regress-interpreter-failed-reentry.js",
    "switch.js",
    "ubsan-fuzzerbugs.js",
    "unicode-test.js",
    "wasm/regress-569014241.js",
    "weakrefs/minor-gc-weak-unregistertoken.js",
    "weakrefs/weak-unregistertoken.js",
];

/// V8 runtime functions (`%Name(...)`) that only steer V8's tiering, feedback
/// or garbage collector; behaviour-neutral, so they do nothing here.
const NOOP_NATIVES: &[&str] = &[
    "PrepareFunctionForOptimization",
    "PrepareFunctionForOptimize",
    "OptimizeFunctionOnNextCall",
    "OptimizeMaglevOnNextCall",
    "OptimizeOsr",
    "BaselineOsr",
    "NeverOptimizeFunction",
    "DeoptimizeFunction",
    "DeoptimizeNow",
    "CompileBaseline",
    "ClearFunctionFeedback",
    "EnsureFeedbackVectorForFunction",
    "DisableOptimizationFinalization",
    "FinalizeOptimization",
    "WaitForBackgroundOptimization",
    "DisableEagerInlining",
    "SetAllocationTimeout",
    "SimulateNewspaceFull",
    "PretenureAllocationSite",
    "NotifyContextDisposed",
    // Optimising-compiler assertions: checked only by V8's compilers.
    "TurbofanStaticAssert",
    "AssertPeeled",
    "AssertNotPeeled",
];

/// V8 runtime functions with a JavaScript equivalent: `(name, function)`.
/// `host` is the test262 host object (`$262`), `gc` the collector.
const SHIM_NATIVES: &[(&str, &str)] = &[
    ("ArrayBufferDetach", "(b) => { host.detachArrayBuffer(b); }"),
    ("GetUndetectable", "() => host.IsHTMLDDA"),
    ("DebugPrint", "(x) => { print(x); return x; }"),
    ("HeapObjectVerify", "() => true"),
    ("ToFastProperties", "(o) => o"),
    ("NormalizeElements", "(o) => o"),
    ("OptimizeObjectForAddingMultipleProperties", "(o) => o"),
    ("InternalizeString", "(s) => s"),
    ("FlattenString", "(s) => s"),
    ("ConstructConsString", "(a, b) => a + b"),
    ("CollectGarbage", "() => { gc(); }"),
    ("MajorGCForCompilerTesting", "() => { gc(); }"),
    ("Is64Bit", "() => true"),
    ("ToNumber", "(x) => +x"),
    ("ToString", "(x) => `${x}`"),
    ("ToName", "(x) => Reflect.ownKeys({ [x]: 0 })[0]"),
    (
        "ToLength",
        "(x) => { const n = Math.trunc(+x); return n > 0 ? Math.min(n, 2 ** 53 - 1) : 0; }",
    ),
    ("Call", "(f, recv, ...args) => Reflect.apply(f, recv, args)"),
    ("Equal", "(a, b) => a == b"),
    ("NotEqual", "(a, b) => a != b"),
    ("StrictEqual", "(a, b) => a === b"),
    ("StrictNotEqual", "(a, b) => a !== b"),
    ("LessThan", "(a, b) => a < b"),
    ("LessThanOrEqual", "(a, b) => a <= b"),
    ("GreaterThan", "(a, b) => a > b"),
    ("GreaterThanOrEqual", "(a, b) => a >= b"),
    (
        "EnqueueMicrotask",
        "(f) => { Promise.resolve().then(() => f()); }",
    ),
    (
        "AbortJS",
        "(msg) => { throw new Error('%AbortJS: ' + msg); }",
    ),
];

/// mjsunit.js helpers built on `%GetOptimizationStatus` (V8 introspection);
/// tests calling them are skipped.
const INTROSPECTION_HELPERS: &[&str] = &[
    "assertOptimized",
    "assertUnoptimized",
    "assertMaglevved",
    "assertNotMaglevved",
    "isOptimized",
    "isMaglevved",
    "isTurboFanned",
    "isInterpreted",
    "isBaseline",
    "isUnoptimized",
    "isLazy",
    "isNeverOptimize",
    "isNeverOptimizeLiteMode",
    "willBeMaglevved",
    "willBeTurbofanned",
    "topFrameIsInterpreted",
    "topFrameIsBaseline",
    "topFrameIsMaglevved",
    "topFrameIsTurboFanned",
];

/// d8 host APIs that are not provided: `(pattern, reason)`. A test whose
/// source contains the pattern (as a word) is skipped.
const UNSUPPORTED_HOST_APIS: &[(&str, &str)] = &[
    ("Realm.", "uses Realm"),
    ("Worker", "uses Worker"),
    ("os.", "uses d8 os.*"),
    ("readline(", "uses readline"),
    ("performance.measure", "uses performance.measure*"),
    ("performance.mark", "uses performance.mark"),
    ("testRunner.", "uses testRunner"),
];

/// d8 globals that are not provided: a `ReferenceError` for one of them
/// (from a file loaded at run time) makes the test unimplemented.
const MISSING_D8_GLOBALS: &[&str] = &["Realm", "Worker", "os", "testRunner", "readline"];

/// `d8.*` members that are provided; any other `d8.` use skips the test.
const D8_SUPPORTED: &[&str] = &["d8.file.execute", "d8.file.read"];

/// Flags (`// Flags:`, name without `--`/`--no-`) that change semantics or
/// need host features outside the language: tests using them are skipped.
/// A trailing `*` matches a prefix. Flags not listed are taken to only tune
/// V8 (tiering, GC, tracing) and are ignored.
const SKIP_FLAGS: &[&str] = &[
    "expose-externalize-string",
    "expose-fast-api",
    "expose-async-hooks",
    "expose-memory-corruption-api",
    "expose-statistics",
    "expose-trigger-failure",
    "expose-cputracemark-as",
    "expose-wasm",
    // Unshipped proposals and staging (shipped ones: ALLOWED_FEATURE_FLAGS).
    "harmony*",
    "js-*",
    "es-staging",
    // Turn off shipped semantics oxide-js implements.
    "no-js-nonextensible-applies-to-private",
    "experimental-*",
    "enable-experimental-regexp-engine*",
    "default-to-experimental-regexp-engine",
    "enable-queue-microtask",
    // WebAssembly proposals and limits (tiering flags are in ALLOWED_FEATURE_FLAGS).
    "wasm-*",
    "enable-testing-opcode-in-wasm",
    // Sandbox and memory-corruption testing APIs.
    "sandbox-testing",
    "sandbox-fuzzing",
    "memory-corruption-via-watchpoints",
    "hole-fuzzing",
    // Custom allocators with different limits.
    "mock-arraybuffer-allocator*",
    "multi-mapped-mock-allocator",
    // Shared-memory heap (shared structs and strings).
    "shared-string-table",
    "shared-strings",
    "shared-heap",
    // Change the language or the shell.
    "use-strict",
    "enable-os-system",
    "isolate",
    "parse-only",
    "fail",
    "bundle",
    // d8 code cache (compile-only runs) and fuzzing-only natives.
    "cache",
    "allow-natives-for-differential-fuzzing",
];

/// Exceptions to [`SKIP_FLAGS`]: shipped features oxide-js implements, and
/// WebAssembly tiering flags that do not change semantics.
const ALLOWED_FEATURE_FLAGS: &[&str] = &[
    "js-explicit-resource-management",
    "js-iterator-sequencing",
    "wasm-lazy-compilation",
    "wasm-tier-up",
    "wasm-dynamic-tiering",
    "wasm-inlining*",
    "wasm-tiering-budget",
    "wasm-wrapper-tiering-budget",
    "wasm-deopt",
    "wasm-generic-wrapper*",
    "wasm-loop-unrolling",
    "wasm-loop-peeling",
    "wasm-opt",
    "wasm-sync-tier-up",
    "wasm-native-module-cache",
    "wasm-trap-handler",
    "wasm-num-compilation-tasks",
    "wasm-in-js-inlining*",
    "wasm-revectorize",
    "wasm-assert-types",
    "wasm-tier-mask-for-testing",
    "wasm-debug-mask-for-testing",
    "wasm-eager-tier-up-function",
    "wasm-math-intrinsics",
    "wasm-jitless",
    "wasm-random-rescheduling",
];

fn flag_matches(list: &[&str], name: &str) -> bool {
    list.iter().any(|p| match p.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => name == *p,
    })
}

// --------------------------------------------------------------- test files

/// What a test file asks of the runner (its headers).
#[derive(Debug, Default)]
struct Header {
    flags: Vec<String>,
    /// `// Files:` entries, relative to the V8 root.
    files: Vec<String>,
    no_harness: bool,
    has_env: bool,
}

impl Header {
    fn parse(source: &str) -> Header {
        let mut h = Header::default();
        for line in source.lines() {
            if let Some(rest) = header_value(line, "Flags:") {
                h.flags.extend(rest.split_whitespace().map(str::to_owned));
            }
            if let Some(rest) = header_value(line, "Files:") {
                h.files.extend(rest.split_whitespace().map(str::to_owned));
            }
            if header_value(line, "Environment Variables:").is_some() {
                h.has_env = true;
            }
            if line.trim_end() == "// NO HARNESS" {
                h.no_harness = true;
            }
        }
        h
    }

    /// Flag names without leading dashes and value (`--a-b=1` → `a-b`),
    /// with `_` normalized to `-`.
    fn flag_names(&self) -> impl Iterator<Item = String> + '_ {
        // V8 accepts `-flag` as well as `--flag`.
        self.flags.iter().filter(|f| f.starts_with('-')).map(|f| {
            let f = f.trim_start_matches('-');
            f.split_once('=').map_or(f, |(n, _)| n).replace('_', "-")
        })
    }

    fn has_flag(&self, name: &str) -> bool {
        self.flag_names().any(|f| f == name)
    }

    fn natives(&self) -> bool {
        self.has_flag("allow-natives-syntax")
    }
}

/// V8's `//\s+<key>(.*)` header pattern (anywhere on the line).
fn header_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let i = line.find("//")?;
    let rest = &line[i + 2..];
    let trimmed = rest.trim_start();
    if trimmed.len() == rest.len() {
        return None;
    }
    trimmed.strip_prefix(key)
}

/// Rewrites V8 runtime calls `%Name(` / `%_Name(` to `__v8.Name(`.
fn rewrite_natives(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len() + 64);
    let mut last = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(name) = native_at(source, i)
        {
            out.push_str(&source[last..i]);
            out.push_str("__v8.");
            out.push_str(name);
            // Skip `%`, an optional `_` and the name; keep the `(`.
            i += 1 + usize::from(bytes[i + 1] == b'_') + name.len();
            last = i;
            continue;
        }
        i += 1;
    }
    out.push_str(&source[last..]);
    out
}

/// The native name of a `%Name(` / `%_Name(` call starting at `i`.
fn native_at(source: &str, i: usize) -> Option<&str> {
    let rest = &source[i + 1..];
    let rest = rest.strip_prefix('_').unwrap_or(rest);
    if !rest.starts_with(|c: char| c.is_ascii_uppercase()) {
        return None;
    }
    let end = rest
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .unwrap_or(rest.len());
    rest[end..].starts_with('(').then_some(&rest[..end])
}

/// The distinct natives called by `source`.
fn natives_used(source: &str) -> Vec<&str> {
    let mut names: Vec<&str> = source
        .match_indices('%')
        .filter_map(|(i, _)| native_at(source, i))
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

fn native_supported(name: &str) -> bool {
    NOOP_NATIVES.contains(&name) || SHIM_NATIVES.iter().any(|(n, _)| *n == name)
}

/// Whether `word` occurs in `source` not preceded by an identifier character
/// (or a `.`, so `x.Realm.` does not count).
fn uses_word(source: &str, word: &str) -> bool {
    source.match_indices(word).any(|(i, _)| {
        let before = source[..i].chars().next_back();
        let after = source[i + word.len()..].chars().next();
        let ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
        !before.is_some_and(|c| ident(c) || c == '.')
            && (word.ends_with(['.', '(']) || !after.is_some_and(ident))
    })
}

// -------------------------------------------------------------- status file

/// What `mjsunit.status` says about tests, as `(pattern, reason)`; a
/// pattern is a test path without extension, `*` matching any suffix.
fn load_status(root: &Path) -> Result<Vec<(String, String)>, String> {
    let path = root.join("test/mjsunit/mjsunit.status");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    Ok(parse_status(&text))
}

/// Reads the sections that apply to every configuration (`ALWAYS`) and to
/// release builds. An entry is skipped if its outcomes (at the top level,
/// or under a condition that holds in a release build) include SKIP or
/// SLOW, or FAIL (expected to fail, or flaky, in V8).
fn parse_status(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut in_section = false;
    let mut entry = String::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.ends_with('{') {
            // A section header: `[ALWAYS, {` or `['<condition>', {`.
            in_section = line.starts_with("[ALWAYS") || line.starts_with("['mode == release'");
            entry.clear();
            continue;
        }
        if line.starts_with("}]") {
            in_section = false;
            continue;
        }
        if !in_section {
            continue;
        }
        entry.push_str(line);
        entry.push(' ');
        let open = entry.matches('[').count();
        if open == 0 || open > entry.matches(']').count() {
            continue;
        }
        let e = std::mem::take(&mut entry);
        let Some((key, outcomes)) = e.split_once(':') else {
            continue;
        };
        let key = key.trim().trim_matches('\'').to_owned();
        if let Some(reason) = status_reason(outcomes) {
            out.push((key, reason));
        }
    }
    out
}

fn status_reason(outcomes: &str) -> Option<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for c in outcomes.chars() {
        if matches!(c, '[' | ']' | ',') {
            if !cur.trim().is_empty() {
                tokens.push(cur.trim().to_owned());
            }
            cur.clear();
            if c != ',' {
                tokens.push(c.to_string());
            }
        } else {
            cur.push(c);
        }
    }
    // A list whose first element is a string applies only under that
    // condition; only conditions true for a release build are taken.
    let mut applies: Vec<bool> = Vec::new();
    let mut first = false;
    let mut active = Vec::new();
    for t in &tokens {
        match t.as_str() {
            "[" => {
                applies.push(applies.last().copied().unwrap_or(true));
                first = true;
            }
            "]" => {
                applies.pop();
                first = false;
            }
            t => {
                if first && t.starts_with('\'') {
                    let cond = t.trim_matches('\'');
                    if let Some(top) = applies.last_mut() {
                        *top = *top && matches!(cond, "mode == release" | "mode != debug" | "i18n");
                    }
                } else if applies.last().copied().unwrap_or(false) {
                    active.push(t.to_owned());
                }
                first = false;
            }
        }
    }
    let has = |o: &str| active.iter().any(|a| a == o);
    if has("SKIP") {
        Some("mjsunit.status: SKIP".into())
    } else if has("SLOW") {
        Some("mjsunit.status: SLOW".into())
    } else if has("FAIL") && has("PASS") {
        Some("mjsunit.status: flaky in V8".into())
    } else if has("FAIL") {
        Some("mjsunit.status: FAIL".into())
    } else {
        None
    }
}

fn status_matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => name == pattern,
    }
}

// ------------------------------------------------------------ classification

#[derive(Debug)]
struct Test {
    /// Path relative to `test/mjsunit`, e.g. `es6/foo.js`.
    id: String,
    /// Why the test is not run, if it is not.
    skip: Option<String>,
}

fn collect(dir: &Path, base: &Path, opts: &Options, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect(&path, base, opts, out)?;
            continue;
        }
        let id = rel_id(&path, base);
        let is_test = id.ends_with(".js") || id.ends_with(".mjs");
        if is_test && id != "mjsunit.js" && id != "mjsunit_numfuzz.js" && opts.matches(&id) {
            out.push(path);
        }
    }
    Ok(())
}

fn rel_id(path: &Path, base: &Path) -> String {
    path.strip_prefix(base)
        .expect("walked path is under the suite root")
        .to_string_lossy()
        .replace('\\', "/")
}

/// Why a test cannot run here, or `None` if it can.
fn skip_reason(
    id: &str,
    source: &str,
    v8_root: &Path,
    status: &[(String, String)],
) -> Option<String> {
    let name = id
        .strip_suffix(".mjs")
        .or_else(|| id.strip_suffix(".js"))
        .unwrap_or(id);
    if let Some((_, reason)) = status.iter().find(|(p, _)| status_matches(p, name)) {
        return Some(reason.clone());
    }
    if SLOW_TESTS.contains(&id) {
        return Some("slow in oxide-js (timeout-prone)".into());
    }
    if let Some((_, reason)) = EXCLUDED_DIRS.iter().find(|(d, _)| id.starts_with(d)) {
        return Some((*reason).to_owned());
    }
    let header = Header::parse(source);
    if header.has_env {
        return Some("needs environment variables".into());
    }
    for f in &header.files {
        if !v8_root.join(f).is_file() {
            return Some(format!("needs file {f}"));
        }
    }
    if let Some(flag) = header
        .flag_names()
        .find(|f| flag_matches(SKIP_FLAGS, f) && !flag_matches(ALLOWED_FEATURE_FLAGS, f))
    {
        return Some(format!("flag --{flag}"));
    }
    if header.natives()
        && let Some(n) = natives_used(source)
            .into_iter()
            .find(|n| !native_supported(n))
    {
        return Some(format!("native %{n}"));
    }
    if let Some(h) = INTROSPECTION_HELPERS
        .iter()
        .find(|h| uses_word(source, &format!("{h}(")))
    {
        return Some(format!("introspection helper {h}"));
    }
    if let Some((_, reason)) = UNSUPPORTED_HOST_APIS
        .iter()
        .find(|(p, _)| uses_word(source, p))
    {
        return Some((*reason).to_owned());
    }
    let d8_other = source.match_indices("d8.").any(|(i, _)| {
        let word_start =
            !source[..i].ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '.');
        word_start && !D8_SUPPORTED.iter().any(|s| source[i..].starts_with(s))
    });
    if d8_other {
        return Some("uses d8.* API".into());
    }
    None
}

// ------------------------------------------------------------------ running

/// The d8 shell environment, evaluated before the harness. `host` is
/// `$262` (removed from the global object afterwards).
const D8_PRELUDE: &str = r#"
(function (host) {
  'use strict';
  const g = globalThis;
  const define = (name, value) =>
    Object.defineProperty(g, name, { value, writable: true, configurable: true });
  const hostLoad = g.load, hostRead = g.read, hostPrint = g.print;
  define('printErr', hostPrint);
  const log = (...args) => hostPrint(...args);
  define('console', {
    log, error: log, warn: log, info: log, debug: log, trace: log,
    // d8's console.assert throws.
    assert: (c, ...args) => { if (!c) throw new Error(args.map(String).join(' ')); },
    time() {}, timeEnd() {}, timeLog() {}, count() {}, countReset() {},
    group() {}, groupEnd() {}, profile() {}, profileEnd() {},
  });
  define('version', () => 'oxide-js (mjsunit runner)');
  define('arguments', []);  // d8's script arguments
  define('performance', { now: () => Date.now() });
  const file = { execute: (p) => hostLoad(p), read: (p) => hostRead(p) };
  define('d8', { file });
  define('readbuffer', (p) => new Uint8Array(__v8_readbytes(p)).buffer);

  // setTimeout: a queue run after the script, in virtual time order.
  let queue = [], now = 0, seq = 0, nextId = 1;
  define('setTimeout', function setTimeout(fn, delay, ...args) {
    const id = nextId++;
    queue.push({ id, fn, at: now + (Math.max(+delay, 0) || 0), seq: seq++, args });
    return id;
  });
  define('clearTimeout', function clearTimeout(id) {
    queue = queue.filter((t) => t.id !== id);
  });
  // A FinalizationRegistry cleanup task (run by the host).
  const cleanup = {};
  define('__v8_queueCleanup', function () {
    queue.push({ id: 0, fn: cleanup, at: now, seq: seq++, args: [] });
  });
  // 0: no task left; 1: ran a task; 2: the host must run a cleanup task.
  define('__v8_runTimeout', function () {
    if (queue.length === 0) return 0;
    let best = 0;
    for (let i = 1; i < queue.length; i++) {
      const a = queue[i], b = queue[best];
      if (a.at < b.at || (a.at === b.at && a.seq < b.seq)) best = i;
    }
    const t = queue.splice(best, 1)[0];
    now = t.at;
    if (t.fn === cleanup) return 2;
    if (typeof t.fn === 'function') t.fn(...t.args);
    else (0, eval)(String(t.fn));
    return 1;
  });
  delete g.$262;
})($262);
"#;

/// Thrown by `__v8.Name()` for natives without a shim (reached only through
/// files loaded at run time); reported as unimplemented.
const UNSUPPORTED_NATIVE_ERROR: &str = "V8NativeUnsupported";

fn natives_prelude() -> String {
    let mut s = String::from("(function (host, gc) {\n  const natives = {\n");
    for name in NOOP_NATIVES {
        s.push_str(&format!("    {name}() {{}},\n"));
    }
    for (name, body) in SHIM_NATIVES {
        s.push_str(&format!("    {name}: {body},\n"));
    }
    s.push_str(&format!(
        "  }};\n  class {UNSUPPORTED_NATIVE_ERROR} extends Error {{}}\n\
         const v8 = new Proxy(natives, {{ get(t, k) {{\n    \
         if (k in t) return t[k];\n    \
         return () => {{ throw new {UNSUPPORTED_NATIVE_ERROR}('%' + String(k)); }};\n  }} }});\n  \
         Object.defineProperty(globalThis, '__v8', {{ value: v8 }});\n\
         }})($262, $262.gc);\n"
    ));
    s
}

/// Engine settings for a run.
#[derive(Debug, Clone, Copy, Default)]
struct JitOpts {
    on: Option<bool>,
    threshold: Option<u32>,
}

impl JitOpts {
    fn args(self) -> Vec<String> {
        let mut a = Vec::new();
        match self.on {
            Some(true) => a.push("--jit".to_owned()),
            Some(false) => a.push("--no-jit".to_owned()),
            None => {}
        }
        if let Some(t) = self.threshold {
            a.extend(["--jit-threshold".to_owned(), t.to_string()]);
        }
        a
    }
}

/// A module loader that rewrites natives in imported files when the test
/// allows natives syntax.
struct TestLoader {
    fs: FsLoader,
    natives: bool,
}

impl ModuleLoader for TestLoader {
    fn resolve(&mut self, referrer: &str, specifier: &str) -> Result<String, String> {
        self.fs.resolve(referrer, specifier)
    }

    fn load(&mut self, name: &str) -> Result<String, String> {
        let src = self.fs.load(name)?;
        Ok(if self.natives {
            rewrite_natives(&src)
        } else {
            src
        })
    }
}

/// Outcome of one test in a worker.
#[derive(Debug)]
enum TestResult {
    Pass,
    Fail(String),
    Unimplemented(String),
    Crash(String),
}

fn run_test(v8_root: &Path, id: &str, jit: JitOpts) -> TestResult {
    let mjsunit = v8_root.join("test/mjsunit");
    let path = mjsunit.join(id);
    let source = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => return TestResult::Fail(format!("cannot read {}: {e}", path.display())),
    };
    let header = Header::parse(&source);
    let natives = header.natives();
    let prep = |s: &str| {
        if natives {
            rewrite_natives(s)
        } else {
            s.to_owned()
        }
    };

    let mut builder = Runtime::builder()
        .test262_host(true)
        .module_loader(TestLoader {
            fs: FsLoader::new(v8_root),
            natives,
        });
    if let Some(on) = jit.on {
        builder = builder.jit(on);
    }
    if let Some(t) = jit.threshold {
        builder = builder.jit_threshold(t);
    }
    let mut rt = builder.build();
    rt.set_stack_limit(40 * 1024 * 1024);
    rt.set_step_limit(Some(STEP_LIMIT));
    rt.set_heap_limit(Some(HEAP_LIMIT));
    rt.set_print_handler(|_| {});
    rt.vm_mut().track_rejections = true;

    let interrupt = rt.interrupt_handle();
    let quit_code: Rc<Cell<Option<i32>>> = Rc::new(Cell::new(None));
    let installed = install_host(&mut rt, v8_root, natives, &header, &interrupt, &quit_code);
    if let Err(e) = installed {
        return TestResult::Fail(format!("host setup failed: {e}"));
    }

    // Wall-clock watchdog: interrupts the engine after TIME_LIMIT.
    let timed_out = Arc::new(AtomicBool::new(false));
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let watchdog = {
        let interrupt = interrupt.clone();
        let timed_out = timed_out.clone();
        std::thread::spawn(move || {
            if done_rx.recv_timeout(TIME_LIMIT) == Err(mpsc::RecvTimeoutError::Timeout) {
                timed_out.store(true, Ordering::SeqCst);
                interrupt.store(true, Ordering::SeqCst);
            }
        })
    };

    let file = path.to_string_lossy().into_owned();
    let mut result = Ok(());
    if !header.no_harness {
        let harness = mjsunit.join("mjsunit.js");
        result = std::fs::read_to_string(&harness)
            .map_err(|e| JsError::error(format!("cannot read mjsunit.js: {e}")))
            .and_then(|src| rt.eval_script(&src, &harness.to_string_lossy()));
    }
    for f in &header.files {
        if result.is_err() || quit_code.get().is_some() {
            break;
        }
        let p = v8_root.join(f);
        result = std::fs::read_to_string(&p)
            .map_err(|e| JsError::error(format!("cannot read {f}: {e}")))
            .and_then(|src| rt.eval_script(&prep(&src), &p.to_string_lossy()));
    }
    if result.is_ok() && quit_code.get().is_none() {
        let src = prep(&source);
        result = if id.ends_with(".mjs") {
            rt.eval_module(&path, &src)
        } else {
            rt.eval_script(&src, &file)
        };
    }
    // Then the event loop: promise jobs, then timers (and the cleanup
    // tasks of FinalizationRegistries, queued with them once the task that
    // collected their targets is done) one at a time.
    let mut cleanups_queued = 0;
    // A collection in the task that just ran (or in its promise jobs)
    // queues its cleanup tasks before anything those jobs queue.
    let queue_cleanups = |rt: &mut Runtime, queued: &mut usize| -> Result<(), JsError> {
        // Registries that died before their cleanup ran left the queue.
        *queued = (*queued).min(rt.pending_finalization_cleanups());
        while *queued < rt.pending_finalization_cleanups() {
            *queued += 1;
            rt.eval_script("__v8_queueCleanup()", "event-loop")?;
        }
        Ok(())
    };
    while result.is_ok() && quit_code.get().is_none() {
        result = queue_cleanups(&mut rt, &mut cleanups_queued)
            .and_then(|()| rt.run_jobs())
            .and_then(|()| queue_cleanups(&mut rt, &mut cleanups_queued));
        if result.is_err() || quit_code.get().is_some() {
            break;
        }
        match rt.eval_as::<i32>("__v8_runTimeout()") {
            Ok(0) => break,
            Ok(2) => {
                cleanups_queued = cleanups_queued.saturating_sub(1);
                if let Err(e) = rt.run_finalization_cleanup() {
                    result = Err(e);
                }
            }
            Ok(_) => {}
            Err(e) => result = Err(e),
        }
    }
    let unhandled = if result.is_ok() && quit_code.get().is_none() {
        rt.vm_mut().take_unhandled_rejections()
    } else {
        Vec::new()
    };
    let unhandled = unhandled.into_iter().next().map(|(_, reason, _)| {
        let err = rt.describe_throw(oxide_js::vm::Throw::Value(reason));
        format!("unhandled promise rejection: {err}")
    });
    drop(done_tx);
    let _ = watchdog.join();

    let expect_throw = header.has_flag("throws");
    if let Some(code) = quit_code.get() {
        // quit(n) ends the test with exit code n.
        return match (code == 0, expect_throw) {
            (true, false) => TestResult::Pass,
            (false, true) => TestResult::Pass,
            (_, false) => TestResult::Fail(format!("quit({code})")),
            (_, true) => TestResult::Fail("expected an exception, but quit(0)".into()),
        };
    }
    match result {
        Err(JsError::Unimplemented(what)) => TestResult::Unimplemented(format!("engine: {what}")),
        Err(JsError::Thrown {
            ref name,
            ref message,
            ..
        }) if name == UNSUPPORTED_NATIVE_ERROR => {
            TestResult::Unimplemented(format!("native {message}"))
        }
        // mjsunit.js reports this when its `%GetOptimizationStatus` helper
        // is used (from a file loaded at run time).
        Err(JsError::Thrown { ref message, .. }) if message == "natives syntax not allowed" => {
            TestResult::Unimplemented("native %GetOptimizationStatus (in a loaded file)".into())
        }
        // d8 globals that are not provided, used from a loaded file.
        Err(JsError::Thrown {
            ref name,
            ref message,
            ..
        }) if name == "ReferenceError"
            && let Some(global) = message.strip_suffix(" is not defined")
            && MISSING_D8_GLOBALS.contains(&global) =>
        {
            TestResult::Unimplemented(format!("uses {global} (in a loaded file)"))
        }
        Err(JsError::Halted(msg)) => {
            if timed_out.load(Ordering::SeqCst) {
                TestResult::Fail(format!("timeout ({}s)", TIME_LIMIT.as_secs()))
            } else {
                TestResult::Fail(format!("halted: {msg}"))
            }
        }
        Err(e) if expect_throw => {
            let _ = e;
            TestResult::Pass
        }
        Err(e) => TestResult::Fail(one_line(&e, v8_root)),
        Ok(()) => match unhandled {
            Some(u) if u.contains(UNSUPPORTED_NATIVE_ERROR) => {
                let native = u
                    .split_whitespace()
                    .find(|w| w.starts_with('%'))
                    .unwrap_or("%?");
                TestResult::Unimplemented(format!("native {native} (in a loaded file)"))
            }
            Some(u) if !header.has_flag("ignore-unhandled-promises") => {
                if expect_throw {
                    TestResult::Pass
                } else {
                    TestResult::Fail(u)
                }
            }
            _ if expect_throw => TestResult::Fail("expected an exception, but completed".into()),
            _ => TestResult::Pass,
        },
    }
}

/// `error` as one line: name, message (lines joined with ` | `) and the
/// innermost stack frame outside the harness, with paths relative to the
/// V8 checkout.
fn one_line(error: &JsError, v8_root: &Path) -> String {
    let mut msg = format!("{}: ", error.name());
    let text: Vec<&str> = error
        .message()
        .lines()
        .filter(|l| !l.trim_start().starts_with("at "))
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    msg.push_str(&text.join(" | "));
    if let Some(frame) = error
        .stack()
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("at ") && !l.contains("mjsunit.js"))
    {
        msg.push_str(" [");
        msg.push_str(frame);
        msg.push(']');
    }
    let root = v8_root.to_string_lossy();
    msg.replace(
        &format!(
            "{root}{}test/mjsunit{}",
            std::path::MAIN_SEPARATOR,
            std::path::MAIN_SEPARATOR
        ),
        "test/mjsunit/",
    )
    .replace(&format!("{root}{}", std::path::MAIN_SEPARATOR), "")
}

/// Installs the d8 functions implemented in Rust and the JavaScript preludes.
fn install_host(
    rt: &mut Runtime,
    v8_root: &Path,
    natives: bool,
    header: &Header,
    interrupt: &Arc<AtomicBool>,
    quit_code: &Rc<Cell<Option<i32>>>,
) -> Result<(), JsError> {
    let resolve = {
        let root = v8_root.to_path_buf();
        move |p: &str| -> PathBuf {
            let p = Path::new(p);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                root.join(p)
            }
        }
    };
    let r = resolve.clone();
    rt.register_function("read", move |cx| {
        let p: String = cx.arg(0)?;
        std::fs::read_to_string(r(&p))
            .map_err(|e| JsError::error(format!("Error loading file {p}: {e}")))
    })?;
    let r = resolve.clone();
    rt.register_function("__v8_readbytes", move |cx| {
        let p: String = cx.arg(0)?;
        let bytes = std::fs::read(r(&p))
            .map_err(|e| JsError::error(format!("Error reading file {p}: {e}")))?;
        Ok(bytes.into_iter().map(f64::from).collect::<Vec<f64>>())
    })?;
    let r = resolve;
    rt.register_function("load", move |cx| {
        let p: String = cx.arg(0)?;
        let src = std::fs::read_to_string(r(&p))
            .map_err(|e| JsError::error(format!("Error loading file {p}: {e}")))?;
        let src = if natives { rewrite_natives(&src) } else { src };
        cx.eval(&src)?;
        Ok(())
    })?;
    {
        let interrupt = interrupt.clone();
        let quit_code = quit_code.clone();
        rt.register_function("quit", move |cx| {
            let code: Option<f64> = cx.arg(0)?;
            quit_code.set(Some(code.unwrap_or(0.0) as i32));
            // Stops the script at the next safepoint.
            interrupt.store(true, Ordering::SeqCst);
            Ok(())
        })?;
    }
    rt.eval_script(&natives_prelude(), "natives-prelude")?;
    if header.has_flag("expose-gc") {
        // d8's `gc(options)`: `{execution: 'async'}` collects in a task of
        // its own (no script on the stack) and returns a promise. Every
        // collection is full: V8's minor collections keep a survivor young
        // once, ours promote it at once, and the `minor-gc-*` tests expect
        // V8's ages.
        rt.eval_script(
            "(function (host) {\
               const collect = host.gc;\
               Object.defineProperty(globalThis, 'gc', { value: function gc(options) {\
                 if (options && options.execution === 'async') {\
                   return new Promise(function (resolve) {\
                     setTimeout(function () { collect.call(host); resolve(); }, 0);\
                   });\
                 }\
                 collect.call(host);\
               }, writable: true, configurable: true });\
             })($262);",
            "gc-prelude",
        )?;
    }
    rt.eval_script(D8_PRELUDE, "d8-prelude")
}

// ------------------------------------------------------------------ workers

/// `cargo xtask mjsunit --worker`: reads test ids from stdin, one per line,
/// and writes one JSON outcome line per test to stdout.
fn worker(jit: JitOpts) -> ExitCode {
    let root = suites::checkout_dir(&V8);
    let handle = std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            if std::env::var_os("MJSUNIT_PANICS").is_none() {
                std::panic::set_hook(Box::new(|_| {}));
            }
            let stdin = std::io::stdin();
            let mut stdout = std::io::stdout();
            for line in stdin.lock().lines() {
                let Ok(id) = line else { break };
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_test(&root, &id, jit)
                }))
                .unwrap_or_else(|p| {
                    TestResult::Crash(
                        p.downcast_ref::<&str>()
                            .map(|s| (*s).to_owned())
                            .or_else(|| p.downcast_ref::<String>().cloned())
                            .unwrap_or_else(|| "panic with non-string payload".into()),
                    )
                });
                let (kind, msg) = match r {
                    TestResult::Pass => ("pass", String::new()),
                    TestResult::Fail(m) => ("fail", m),
                    TestResult::Unimplemented(m) => ("unimplemented", m),
                    TestResult::Crash(m) => ("crash", m),
                };
                let line = serde_json::json!({ "kind": kind, "msg": msg });
                if writeln!(stdout, "{line}")
                    .and_then(|()| stdout.flush())
                    .is_err()
                {
                    break;
                }
            }
        })
        .expect("cannot spawn the worker thread");
    match handle.join() {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

struct Worker {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
}

impl Worker {
    fn spawn(jit: JitOpts) -> Result<Worker, String> {
        let exe = std::env::current_exe().map_err(|e| format!("cannot find xtask: {e}"))?;
        let mut child = Command::new(exe)
            .arg("mjsunit")
            .arg("--worker")
            .args(jit.args())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot start a worker: {e}"))?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Worker {
            child,
            stdin,
            lines,
        })
    }

    fn kill(mut self) -> String {
        let _ = self.child.kill();
        match self.child.wait() {
            Ok(status) => format!("worker process died ({status})"),
            Err(e) => format!("worker process died ({e})"),
        }
    }
}

/// The result of a test run by a worker.
struct Ran {
    outcome: Outcome,
    /// Why it is unimplemented (found at run time).
    reason: Option<String>,
    /// Wall-clock time, including the runtime's set-up.
    time: Duration,
}

/// Runs `ids` in worker processes, one per core.
fn run_in_workers(ids: &[&str], jit: JitOpts) -> Vec<Ran> {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let next = AtomicUsize::new(0);
    let finished = AtomicUsize::new(0);
    let mut results: Vec<(usize, Ran)> = Vec::with_capacity(ids.len());
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut out = Vec::new();
                    let mut worker: Option<Worker> = None;
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(id) = ids.get(i) else { break };
                        let started = Instant::now();
                        let (outcome, reason) = run_one(&mut worker, id, jit);
                        let time = started.elapsed();
                        out.push((
                            i,
                            Ran {
                                outcome,
                                reason,
                                time,
                            },
                        ));
                        let n = finished.fetch_add(1, Ordering::Relaxed) + 1;
                        if n.is_multiple_of(1000) {
                            eprintln!("xtask: {n}/{} tests run", ids.len());
                        }
                    }
                    if let Some(w) = worker {
                        drop(w.stdin);
                        let mut child = w.child;
                        let _ = child.wait();
                    }
                    out
                })
            })
            .collect();
        for h in handles {
            results.extend(h.join().expect("runner thread panicked"));
        }
    });
    results.sort_by_key(|(i, ..)| *i);
    results.into_iter().map(|(_, r)| r).collect()
}

fn run_one(worker: &mut Option<Worker>, id: &str, jit: JitOpts) -> (Outcome, Option<String>) {
    if worker.is_none() {
        match Worker::spawn(jit) {
            Ok(w) => *worker = Some(w),
            Err(e) => return (Outcome::Fail(e), None),
        }
    }
    let w = worker.as_mut().expect("worker was just spawned");
    if writeln!(w.stdin, "{id}")
        .and_then(|()| w.stdin.flush())
        .is_err()
    {
        let msg = worker.take().expect("worker exists").kill();
        return (Outcome::Crash(msg), None);
    }
    let started = Instant::now();
    match w.lines.recv_timeout(KILL_LIMIT) {
        Ok(line) => {
            let v: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
            let msg = v["msg"].as_str().unwrap_or_default().to_owned();
            match v["kind"].as_str() {
                Some("pass") => (Outcome::Pass, None),
                Some("fail") => (Outcome::Fail(msg), None),
                Some("unimplemented") => (Outcome::Unimplemented, Some(msg)),
                Some("crash") => (Outcome::Crash(format!("panic: {msg}")), None),
                _ => (Outcome::Fail(format!("bad worker output: {line}")), None),
            }
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            worker.take().expect("worker exists").kill();
            (
                Outcome::Fail(format!(
                    "timeout (worker killed after {:.0?})",
                    started.elapsed()
                )),
                None,
            )
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let msg = worker.take().expect("worker exists").kill();
            (Outcome::Crash(msg), None)
        }
    }
}

// --------------------------------------------------------------------- main

/// Top-level directory of a test id (`(top)` for files directly in mjsunit).
fn directory(id: &str) -> &str {
    id.split_once('/').map_or("(top)", |(d, _)| d)
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    let mut jit = JitOpts::default();
    let mut is_worker = false;
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--worker" => is_worker = true,
            "--jit" => jit.on = Some(true),
            "--no-jit" => jit.on = Some(false),
            "--jit-threshold" => match it.next().and_then(|v| v.parse().ok()) {
                Some(t) => jit.threshold = Some(t),
                None => {
                    eprintln!("xtask: --jit-threshold needs a number");
                    return ExitCode::FAILURE;
                }
            },
            _ => rest.push(a.clone()),
        }
    }
    // Deterministic local time zone (the engine otherwise uses the host's).
    oxide_js::set_default_time_zone(Some("UTC"));
    if is_worker {
        return worker(jit);
    }
    if jit.on == Some(true) && !oxide_js::jit_available() {
        eprintln!("xtask: the baseline JIT is not available on this host");
        return ExitCode::FAILURE;
    }
    let opts = match Options::parse(&rest) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("xtask: {e}");
            return ExitCode::FAILURE;
        }
    };
    let started = Instant::now();
    let prepared = suites::require(&V8).and_then(|root| {
        let status = load_status(&root)?;
        let base = root.join("test/mjsunit");
        let mut paths = Vec::new();
        collect(&base, &base, &opts, &mut paths)?;
        let tests = paths
            .iter()
            .map(|p| {
                let id = rel_id(p, &base);
                let skip = match std::fs::read_to_string(p) {
                    Ok(src) => skip_reason(&id, &src, &root, &status),
                    Err(e) => Some(format!("unreadable: {e}")),
                };
                Test { id, skip }
            })
            .collect::<Vec<_>>();
        Ok(tests)
    });
    let tests = match prepared {
        Ok(t) => t,
        Err(e) => {
            eprintln!("xtask: {e}");
            return ExitCode::FAILURE;
        }
    };
    let runnable: Vec<&str> = tests
        .iter()
        .filter(|t| t.skip.is_none())
        .map(|t| t.id.as_str())
        .collect();
    eprintln!(
        "xtask: collected {} mjsunit tests ({} to run, {} skipped) in {:.1?}",
        tests.len(),
        runnable.len(),
        tests.len() - runnable.len(),
        started.elapsed()
    );
    let started = Instant::now();
    let mut ran = run_in_workers(&runnable, jit).into_iter();
    eprintln!("xtask: ran in {:.1?}", started.elapsed());

    let mut ids = Vec::with_capacity(tests.len());
    let mut outcomes = Vec::with_capacity(tests.len());
    let mut reasons: BTreeMap<String, String> = BTreeMap::new();
    let mut times = Vec::new();
    for t in &tests {
        let (outcome, reason) = match &t.skip {
            Some(r) => (Outcome::Unimplemented, Some(r.clone())),
            None => {
                let r = ran.next().expect("one result per runnable test");
                times.push((r.time, t.id.as_str()));
                (r.outcome, r.reason)
            }
        };
        if let Some(r) = reason {
            reasons.insert(t.id.clone(), r);
        }
        ids.push(t.id.clone());
        outcomes.push(outcome);
    }

    // Per-directory results and skip reasons for the report.
    let mut dirs: BTreeMap<&str, [usize; 5]> = BTreeMap::new();
    for (id, o) in ids.iter().zip(&outcomes) {
        let d = dirs.entry(directory(id)).or_default();
        d[0] += 1;
        d[match o {
            Outcome::Pass => 1,
            Outcome::Fail(_) => 2,
            Outcome::Unimplemented => 3,
            Outcome::Crash(_) => 4,
        }] += 1;
    }
    let mut reason_counts: HashMap<String, usize> = HashMap::new();
    for r in reasons.values() {
        // Group "native %Foo", "flag --bar" etc. by their kind and name.
        *reason_counts.entry(r.clone()).or_default() += 1;
    }
    let mut reason_counts: Vec<_> = reason_counts.into_iter().collect();
    reason_counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    println!(
        "{:<22} {:>6} {:>6} {:>6} {:>6} {:>6} {:>8}",
        "directory", "total", "pass", "fail", "unimpl", "crash", "pass %"
    );
    for (d, [total, pass, fail, unimpl, crash]) in &dirs {
        let run = total - unimpl;
        let rate = if run == 0 {
            0.0
        } else {
            *pass as f64 * 100.0 / run as f64
        };
        println!("{d:<22} {total:>6} {pass:>6} {fail:>6} {unimpl:>6} {crash:>6} {rate:>7.1}%");
    }
    println!("(pass % is of the tests that ran, i.e. excluding unimplemented)");
    // Tests that took a second or more, slowest first (to keep
    // [`SLOW_TESTS`] up to date).
    times.retain(|(t, _)| *t >= Duration::from_secs(1));
    times.sort_by(|a, b| b.cmp(a));

    let extra = serde_json::json!({
        "directories": dirs.iter().map(|(d, [total, pass, fail, unimpl, crash])| {
            (d.to_string(), serde_json::json!({
                "total": total, "passed": pass, "failed": fail,
                "unimplemented": unimpl, "crashed": crash,
            }))
        }).collect::<serde_json::Map<_, _>>(),
        "skip_reasons": reason_counts.iter()
            .map(|(r, n)| serde_json::json!([r, n]))
            .collect::<Vec<_>>(),
        "skipped_tests": reasons,
        "slowest": times.iter()
            .map(|(t, id)| serde_json::json!([id, t.as_millis()]))
            .collect::<Vec<_>>(),
    });
    let run = report::Run {
        name: "mjsunit",
        command: "cargo xtask mjsunit",
        sources: &[&V8],
    };
    report::finish_with(&run, &ids, &outcomes, &opts, extra)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headers() {
        let h = Header::parse(
            "// Copyright\n// Flags: --allow-natives-syntax --stack-size=100\n\
             //Flags: --not-a-header\n// Files: test/mjsunit/a.js\n// NO HARNESS\nx();",
        );
        assert_eq!(h.flags, ["--allow-natives-syntax", "--stack-size=100"]);
        assert_eq!(h.files, ["test/mjsunit/a.js"]);
        assert!(h.no_harness && h.natives() && h.has_flag("stack-size"));
    }

    #[test]
    fn rewrites_natives() {
        assert_eq!(
            rewrite_natives("%OptimizeFunctionOnNextCall(f); a % B; x%_DeoptimizeNow();"),
            "__v8.OptimizeFunctionOnNextCall(f); a % B; x__v8.DeoptimizeNow();"
        );
        assert_eq!(natives_used("%A(1); %_B(); %A(2); 5 % C;"), ["A", "B"]);
    }

    #[test]
    fn parses_status_entries() {
        let text = "[\n[ALWAYS, {\n  'a/*': [FAIL],\n  'b': [PASS, SLOW],\n  'c': [PASS, ['arch == arm', SKIP]],\n  'd': [PASS,\n    ['mode == release', SKIP]],\n  'e': [PASS, FAIL],\n}],  # ALWAYS\n['mode == debug', {\n  'f': [SKIP],\n}],\n]";
        let s = parse_status(text);
        let keys: Vec<_> = s.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["a/*", "b", "d", "e"]);
        assert!(status_matches("a/*", "a/x") && !status_matches("b", "bc"));
    }

    #[test]
    fn classifies_flags_and_apis() {
        assert!(flag_matches(SKIP_FLAGS, "harmony-shadow-realm"));
        assert!(flag_matches(SKIP_FLAGS, "js-iterator-sequencing"));
        assert!(flag_matches(
            ALLOWED_FEATURE_FLAGS,
            "js-iterator-sequencing"
        ));
        assert!(!flag_matches(SKIP_FLAGS, "turbofan"));
        assert!(uses_word("var r = Realm.create();", "Realm."));
        assert!(!uses_word("x.Realm.y", "Realm."));
        assert!(!uses_word("SharedWorkerFoo", "Worker"));
    }
}
