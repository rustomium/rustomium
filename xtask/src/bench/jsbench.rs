//! JavaScript speed for the test bench (`cargo xtask bench jsspeed`, part
//! of `cargo xtask testbench`): suites that complete on an interpreter,
//! run test by test in three configurations:
//!
//! - **oxjs**: the engine alone (`target/release/oxjs`, one process per
//!   test, everything concatenated into one script);
//! - **rustOmium**: the browser engine (`rustomium-webview` in a child
//!   process, `xtask bench __jspage`), the test page served by the
//!   loopback server;
//! - **Chrome**: the same page over the DevTools Protocol (V8).
//!
//! Every test goes through the same harness (`jsharness.js`): timed
//! iterations of one `run()` function, the median per-iteration time is
//! reported, plus a geometric mean per suite. The suites are downloaded
//! at pinned commits into `target/bench/suites/` (never vendored):
//!
//! - SunSpider 1.0.2 (all 26 tests) from WebKit's `PerformanceTests`;
//! - JetStream 2.2's individual non-WebAssembly subtests (including the
//!   Octane 2.0 benchmarks, the Kraken-derived SeaMonster tests, ARES-6,
//!   RexBench, CDjs and the "simple" tests) from WebKit/JetStream;
//! - our own microbenchmarks (`micro.js`), for hot interpreter paths.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use super::chrome::Browser;
use super::{proc, stats};

/// Where a suite comes from.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Source {
    pub(crate) id: &'static str,
    pub(crate) name: &'static str,
    pub(crate) url: &'static str,
    pub(crate) commit: &'static str,
    pub(crate) license: &'static str,
}

pub(crate) const SUNSPIDER: Source = Source {
    id: "sunspider",
    name: "SunSpider 1.0.2",
    url: "https://github.com/WebKit/WebKit/tree/main/PerformanceTests/SunSpider/tests/sunspider-1.0.2",
    commit: "138b7cceac1666bad280084efc76a57ad8e8465b",
    license: "BSD-style (WebKit); some tests carry their own BSD/MIT-style or public-domain notices in their headers",
};

pub(crate) const JETSTREAM: Source = Source {
    id: "jetstream",
    name: "JetStream 2.2 subtests",
    url: "https://github.com/WebKit/JetStream (branch JetStream2.2)",
    commit: "332d8ee1e4d5c40d9492c56f6865e64a9525ee9f",
    license: "BSD-2-Clause (harness); per-benchmark licences in the checkout (Octane: BSD-3-Clause)",
};

pub(crate) const MICRO: Source = Source {
    id: "micro",
    name: "rustOmium microbenchmarks",
    url: "xtask/src/bench/micro.js (this repository)",
    commit: "",
    license: "MIT OR Apache-2.0",
};

pub(crate) const WASM: Source = Source {
    id: "wasm",
    name: "rustOmium WebAssembly kernels",
    url: "xtask/src/bench/wasm/*.wat (this repository)",
    commit: "",
    license: "MIT OR Apache-2.0",
};

pub(crate) const SOURCES: &[Source] = &[MICRO, SUNSPIDER, JETSTREAM, WASM];

const SUNSPIDER_RAW: &str = "https://raw.githubusercontent.com/WebKit/WebKit";
const SUNSPIDER_PATH: &str = "PerformanceTests/SunSpider/tests/sunspider-1.0.2";
const JETSTREAM_GIT: &str = "https://github.com/WebKit/JetStream.git";

/// The 26 SunSpider 1.0.2 tests.
pub(crate) const SUNSPIDER_TESTS: &[&str] = &[
    "3d-cube",
    "3d-morph",
    "3d-raytrace",
    "access-binary-trees",
    "access-fannkuch",
    "access-nbody",
    "access-nsieve",
    "bitops-3bit-bits-in-byte",
    "bitops-bits-in-byte",
    "bitops-bitwise-and",
    "bitops-nsieve-bits",
    "controlflow-recursive",
    "crypto-aes",
    "crypto-md5",
    "crypto-sha1",
    "date-format-tofte",
    "date-format-xparb",
    "math-cordic",
    "math-partial-sums",
    "math-spectral-norm",
    "regexp-dna",
    "string-base64",
    "string-fasta",
    "string-tagcloud",
    "string-unpack-code",
    "string-validate-input",
];

/// A JetStream 2.2 subtest: name, files (relative to the checkout) and
/// whether it is heavy on an interpreter (skipped by `--quick`).
pub(crate) struct JetStreamTest {
    pub(crate) name: &'static str,
    pub(crate) group: &'static str,
    pub(crate) files: &'static [&'static str],
    pub(crate) heavy: bool,
}

const fn jt(
    name: &'static str,
    group: &'static str,
    files: &'static [&'static str],
    heavy: bool,
) -> JetStreamTest {
    JetStreamTest {
        name,
        group,
        files,
        heavy,
    }
}

/// The synchronous, non-WebAssembly, worker-free JetStream 2.2 subtests
/// (the plans in `JetStreamDriver.js` that use its `DefaultBenchmark`).
/// SunSpider's copies are left out (SunSpider 1.0.2 runs in full).
pub(crate) const JETSTREAM_TESTS: &[JetStreamTest] = &[
    jt("richards", "Octane", &["Octane/richards.js"], false),
    jt("delta-blue", "Octane", &["Octane/deltablue.js"], false),
    jt("crypto", "Octane", &["Octane/crypto.js"], false),
    jt("raytrace", "Octane", &["Octane/raytrace.js"], false),
    jt(
        "navier-stokes",
        "Octane",
        &["Octane/navier-stokes.js"],
        false,
    ),
    jt("splay", "Octane", &["Octane/splay.js"], false),
    jt("regexp", "Octane", &["Octane/regexp.js"], false),
    jt("earley-boyer", "Octane", &["Octane/earley-boyer.js"], true),
    jt("box2d", "Octane", &["Octane/box2d.js"], true),
    jt(
        "gbemu",
        "Octane",
        &["Octane/gbemu-part1.js", "Octane/gbemu-part2.js"],
        true,
    ),
    jt("pdfjs", "Octane", &["Octane/pdfjs.js"], true),
    jt("hash-map", "Simple", &["simple/hash-map.js"], false),
    jt("float-mm.c", "Simple", &["simple/float-mm.c.js"], true),
    jt("ai-astar", "SeaMonster", &["SeaMonster/ai-astar.js"], false),
    jt(
        "gaussian-blur",
        "SeaMonster",
        &["SeaMonster/gaussian-blur.js"],
        false,
    ),
    jt(
        "stanford-crypto-aes",
        "SeaMonster",
        &["SeaMonster/sjlc.js", "SeaMonster/stanford-crypto-aes.js"],
        false,
    ),
    jt(
        "stanford-crypto-sha256",
        "SeaMonster",
        &["SeaMonster/sjlc.js", "SeaMonster/stanford-crypto-sha256.js"],
        false,
    ),
    jt(
        "stanford-crypto-pbkdf2",
        "SeaMonster",
        &["SeaMonster/sjlc.js", "SeaMonster/stanford-crypto-pbkdf2.js"],
        true,
    ),
    jt(
        "json-stringify-inspector",
        "SeaMonster",
        &[
            "SeaMonster/inspector-json-payload.js",
            "SeaMonster/json-stringify-inspector.js",
        ],
        false,
    ),
    jt(
        "json-parse-inspector",
        "SeaMonster",
        &[
            "SeaMonster/inspector-json-payload.js",
            "SeaMonster/json-parse-inspector.js",
        ],
        false,
    ),
    jt(
        "UniPoker",
        "RexBench",
        &[
            "RexBench/UniPoker/poker.js",
            "RexBench/UniPoker/expected.js",
            "RexBench/UniPoker/benchmark.js",
        ],
        false,
    ),
    jt(
        "FlightPlanner",
        "RexBench",
        &[
            "RexBench/FlightPlanner/airways.js",
            "RexBench/FlightPlanner/waypoints.js",
            "RexBench/FlightPlanner/flight_planner.js",
            "RexBench/FlightPlanner/expectations.js",
            "RexBench/FlightPlanner/benchmark.js",
        ],
        true,
    ),
    jt(
        "Basic",
        "ARES-6",
        &[
            "ARES-6/Basic/ast.js",
            "ARES-6/Basic/basic.js",
            "ARES-6/Basic/caseless_map.js",
            "ARES-6/Basic/lexer.js",
            "ARES-6/Basic/number.js",
            "ARES-6/Basic/parser.js",
            "ARES-6/Basic/random.js",
            "ARES-6/Basic/state.js",
            "ARES-6/Basic/util.js",
            "ARES-6/Basic/benchmark.js",
        ],
        true,
    ),
    jt(
        "Air",
        "ARES-6",
        &[
            "ARES-6/Air/symbols.js",
            "ARES-6/Air/tmp_base.js",
            "ARES-6/Air/arg.js",
            "ARES-6/Air/basic_block.js",
            "ARES-6/Air/code.js",
            "ARES-6/Air/frequented_block.js",
            "ARES-6/Air/inst.js",
            "ARES-6/Air/opcode.js",
            "ARES-6/Air/reg.js",
            "ARES-6/Air/stack_slot.js",
            "ARES-6/Air/tmp.js",
            "ARES-6/Air/util.js",
            "ARES-6/Air/custom.js",
            "ARES-6/Air/liveness.js",
            "ARES-6/Air/insertion_set.js",
            "ARES-6/Air/allocate_stack.js",
            "ARES-6/Air/payload-gbemu-executeIteration.js",
            "ARES-6/Air/payload-imaging-gaussian-blur-gaussianBlur.js",
            "ARES-6/Air/payload-airjs-ACLj8C.js",
            "ARES-6/Air/payload-typescript-scanIdentifier.js",
            "ARES-6/Air/benchmark.js",
        ],
        true,
    ),
    jt(
        "cdjs",
        "CDJS",
        &[
            "cdjs/constants.js",
            "cdjs/util.js",
            "cdjs/red_black_tree.js",
            "cdjs/call_sign.js",
            "cdjs/vector_2d.js",
            "cdjs/vector_3d.js",
            "cdjs/motion.js",
            "cdjs/reduce_collision_set.js",
            "cdjs/simulator.js",
            "cdjs/collision.js",
            "cdjs/collision_detector.js",
            "cdjs/benchmark.js",
        ],
        true,
    ),
    jt("lists-LJF", "LuaJSFight", &["LuaJSFight/lists.js"], false),
    jt(
        "string_lists-LJF",
        "LuaJSFight",
        &["LuaJSFight/string_lists.js"],
        false,
    ),
];

/// Our microbenchmarks (keys of `__tbMicro` in `micro.js`).
pub(crate) const MICRO_TESTS: &[&str] = &[
    "prop-access",
    "calls",
    "closures",
    "string-build",
    "array-ops",
    "regex",
    "json",
    "map-set",
];

/// Our WebAssembly kernels: (name, text format source, scale). Each
/// exports `run(scale)` returning a checksum; see `wasm/`.
pub(crate) const WASM_TESTS: &[(&str, &str, u32)] = &[
    ("fib", include_str!("wasm/fib.wat"), 40),
    ("sieve", include_str!("wasm/sieve.wat"), 4),
    ("matmul", include_str!("wasm/matmul.wat"), 5),
    ("crc32", include_str!("wasm/crc32.wat"), 20),
    ("mandelbrot", include_str!("wasm/mandelbrot.wat"), 10),
    ("js-calls", include_str!("wasm/js-calls.wat"), 20),
];

/// `jsbench/wasm.js`: the kernels as bytes (encoded from their text format
/// here) and `__tbWasm(name, scale)`, which instantiates a kernel once and
/// runs it.
pub(crate) fn wasm_js() -> Result<String, String> {
    let mut s = String::from(
        "// rustOmium WebAssembly benchmark kernels (our own code; MIT OR Apache-2.0),
\n         // encoded from xtask/src/bench/wasm/*.wat.
var __tbWasm = (function () {
  var bytes = {
",
    );
    for (name, wat, _) in WASM_TESTS {
        let buf = wast::parser::ParseBuffer::new(wat).map_err(|e| format!("{name}: {e}"))?;
        let mut w: wast::Wat<'_> = wast::parser::parse(&buf).map_err(|e| format!("{name}: {e}"))?;
        let b = w.encode().map_err(|e| format!("{name}: {e}"))?;
        let list: Vec<String> = b.iter().map(u8::to_string).collect();
        s.push_str(&format!(
            "    {name:?}: [{}],
",
            list.join(",")
        ));
    }
    s.push_str(
        "  };
  var imports = { env: {
    f: function (i, x) { return (i + x * 2) | 0; },
    \n         g: function (b) { return b + 1n; } } };
  var cache = {};
  \n         return function (name, scale) {
    var e = cache[name];
    if (!e) {
      \n         e = cache[name] = new WebAssembly.Instance(new WebAssembly.Module(new Uint8Array(bytes[name])), \n         imports).exports;
    }
    return e.run(scale);
  };
})();
",
    );
    Ok(s)
}

/// The microbenchmark sources.
pub(crate) const MICRO_JS: &str = include_str!("micro.js");
/// The harness shared by every engine.
pub(crate) const HARNESS_JS: &str = include_str!("jsharness.js");

/// Scale passed to the microbenchmarks in benchmark runs (`cargo test`
/// uses 1).
pub(crate) const MICRO_SCALE: u32 = 10;

/// Prelude of every test: quiet `console` where the shell has none, a
/// deterministic `Math.random` (as JetStream's driver installs for its
/// Octane tests), and `isInBrowser` as JetStream's tests expect it.
const PRELUDE_JS: &str = r#"// rustOmium testbench prelude (our own code; MIT OR Apache-2.0).
var isInBrowser = false;
if (globalThis.performance === undefined) {
    // Shells without a high-resolution clock (oxjs): as JetStream's driver does.
    globalThis.performance = { now: function () { return Date.now(); }, __tbShim: true };
}
if (globalThis.console === undefined) {
    globalThis.console = { log: function () {}, warn: function () {}, error: function () {}, info: function () {} };
}
Math.random = (function () {
    var seed = 49734321;
    return function () {
        // Robert Jenkins' 32 bit integer hash function (as in JetStream).
        seed = ((seed + 0x7ed55d16) + (seed << 12)) & 0xffffffff;
        seed = ((seed ^ 0xc761c23c) ^ (seed >>> 19)) & 0xffffffff;
        seed = ((seed + 0x165667b1) + (seed << 5)) & 0xffffffff;
        seed = ((seed + 0xd3a2646c) ^ (seed << 9)) & 0xffffffff;
        seed = ((seed + 0xfd7046c5) + (seed << 3)) & 0xffffffff;
        seed = ((seed ^ 0xb55a4f09) ^ (seed >>> 16)) & 0xffffffff;
        return (seed & 0xfffffff) / 0x10000000;
    };
})();
"#;

/// Reads `__tbConfig` from the page's query string.
const PAGE_CONFIG_JS: &str = r#"var __tbConfig = (function () {
    var q = {};
    location.search.slice(1).split("&").forEach(function (kv) {
        var p = kv.split("=");
        if (p[0]) q[p[0]] = Number(p[1]);
    });
    return { minIters: q.min || 1, maxIters: q.max || 1, minTimeMs: q.mintime || 0, maxTimeMs: q.maxtime || 1e9 };
})();
"#;

/// One test of a suite.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Test {
    pub(crate) suite: &'static str,
    pub(crate) name: String,
    pub(crate) group: String,
    pub(crate) heavy: bool,
    /// Scripts loaded before the setup, relative to the server root.
    pub(crate) files: Vec<String>,
    /// Defines `__tbSetup()`.
    pub(crate) setup: String,
}

impl Test {
    pub(crate) fn id(&self) -> String {
        format!("{}/{}", self.suite, self.name)
    }
}

/// Iteration policy for one engine.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Iters {
    pub(crate) min: u32,
    pub(crate) max: u32,
    pub(crate) min_time_ms: u32,
    pub(crate) max_time_ms: u32,
}

impl Iters {
    /// Interpreter engines: few iterations, bounded time.
    pub(crate) fn interpreter(quick: bool) -> Iters {
        if quick {
            Iters {
                min: 1,
                max: 3,
                min_time_ms: 0,
                max_time_ms: 4_000,
            }
        } else {
            Iters {
                min: 3,
                max: 7,
                min_time_ms: 3_000,
                max_time_ms: 12_000,
            }
        }
    }

    /// JIT engines: enough iterations for a stable median.
    pub(crate) fn jit(quick: bool) -> Iters {
        Iters {
            min: if quick { 3 } else { 7 },
            max: 500,
            min_time_ms: if quick { 200 } else { 500 },
            max_time_ms: if quick { 3_000 } else { 6_000 },
        }
    }

    fn js(&self) -> String {
        format!(
            "var __tbConfig = {{ minIters: {}, maxIters: {}, minTimeMs: {}, maxTimeMs: {} }};\n",
            self.min, self.max, self.min_time_ms, self.max_time_ms
        )
    }

    pub(crate) fn query(&self) -> String {
        format!(
            "min={}&max={}&mintime={}&maxtime={}",
            self.min, self.max, self.min_time_ms, self.max_time_ms
        )
    }
}

/// `__tbSetup` for a microbenchmark.
pub(crate) fn micro_setup(name: &str, scale: u32) -> String {
    format!(
        "function __tbSetup() {{ var f = __tbMicro[{name:?}]; return {{ run: function () {{ return f({scale}); }} }}; }}\n"
    )
}

/// `__tbSetup` wrapping a SunSpider test (a script that runs once at top
/// level) into a function, so every iteration runs it afresh.
pub(crate) fn sunspider_setup(source: &str) -> String {
    format!("function __tbSetup() {{ return {{ run: function () {{\n{source}\n}} }}; }}\n")
}

/// `__tbSetup` for a JetStream test (its files define `class Benchmark`).
pub(crate) fn jetstream_setup() -> String {
    "function __tbSetup() { var b = new Benchmark(); return { run: function () { \
     if (b.prepareForNextIteration) b.prepareForNextIteration(); b.runIteration(); }, \
     validate: b.validate ? function () { b.validate(); } : null }; }\n"
        .to_owned()
}

/// The tests, given where the suites are checked out (`None`: suite not
/// available). SunSpider tests need their source (wrapped in the setup).
pub(crate) fn tests(
    sunspider: Option<&Path>,
    jetstream: Option<(&Path, &str)>,
    quick: bool,
) -> Vec<Test> {
    let mut out = Vec::new();
    for name in MICRO_TESTS {
        out.push(Test {
            suite: MICRO.id,
            name: (*name).to_owned(),
            group: "micro".into(),
            heavy: false,
            files: vec!["jsbench/micro.js".into()],
            setup: micro_setup(name, MICRO_SCALE),
        });
    }
    for (name, _, scale) in WASM_TESTS {
        out.push(Test {
            suite: WASM.id,
            name: (*name).to_owned(),
            group: "wasm".into(),
            heavy: false,
            files: vec!["jsbench/wasm.js".into()],
            setup: format!(
                "function __tbSetup() {{ return {{ run: function () {{ return __tbWasm({name:?}, {scale}); }} }}; }}
"
            ),
        });
    }
    if let Some(dir) = sunspider {
        for name in SUNSPIDER_TESTS {
            let source = std::fs::read_to_string(dir.join(format!("{name}.js")))
                .unwrap_or_else(|e| format!("throw new Error({:?});", e.to_string()));
            out.push(Test {
                suite: SUNSPIDER.id,
                name: (*name).to_owned(),
                group: name.split('-').next().unwrap_or("").to_owned(),
                heavy: false,
                files: Vec::new(),
                setup: sunspider_setup(&source),
            });
        }
    }
    if let Some((dir, served)) = jetstream {
        for t in JETSTREAM_TESTS {
            if quick && t.heavy {
                continue;
            }
            // LuaJSFight tests are plain scripts (no `Benchmark` class): each
            // iteration runs the script, as for SunSpider.
            let (files, setup) = if t.group == "LuaJSFight" {
                let source: String = t
                    .files
                    .iter()
                    .map(|f| {
                        std::fs::read_to_string(dir.join(f))
                            .unwrap_or_else(|e| format!("throw new Error({:?});", e.to_string()))
                    })
                    .collect();
                (Vec::new(), sunspider_setup(&source))
            } else {
                (
                    t.files.iter().map(|f| format!("{served}/{f}")).collect(),
                    jetstream_setup(),
                )
            };
            out.push(Test {
                suite: JETSTREAM.id,
                name: t.name.to_owned(),
                group: t.group.to_owned(),
                heavy: t.heavy,
                files,
                setup,
            });
        }
    }
    out
}

// ---------------------------------------------------------------- fetching

/// Downloads SunSpider 1.0.2 (26 files) at the pinned commit into
/// `dir/sunspider-1.0.2`. Returns the directory.
pub(crate) fn fetch_sunspider(dir: &Path) -> Result<PathBuf, String> {
    let target = dir.join("sunspider-1.0.2");
    let marker = target.join("SOURCE.txt");
    if marker.is_file()
        && std::fs::read_to_string(&marker).is_ok_and(|t| t.contains(SUNSPIDER.commit))
    {
        return Ok(target);
    }
    std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
    eprintln!(
        "xtask bench: downloading SunSpider 1.0.2 (WebKit @ {})",
        &SUNSPIDER.commit[..12]
    );
    for name in SUNSPIDER_TESTS {
        let url = format!(
            "{SUNSPIDER_RAW}/{}/{SUNSPIDER_PATH}/{name}.js",
            SUNSPIDER.commit
        );
        let out = target.join(format!("{name}.js"));
        let ok = Command::new("curl")
            .args(["-fsSL", "--retry", "2", "-m", "60", "-o"])
            .arg(&out)
            .arg(&url)
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            return Err(format!("download failed: {url}"));
        }
    }
    std::fs::write(
        &marker,
        format!(
            "SunSpider 1.0.2 test files, downloaded by `cargo xtask bench jsspeed`.\nsource: {SUNSPIDER_RAW}/{}/{SUNSPIDER_PATH}/\ncommit: {}\nlicense: {}\n",
            SUNSPIDER.commit, SUNSPIDER.commit, SUNSPIDER.license
        ),
    )
    .map_err(|e| e.to_string())?;
    Ok(target)
}

fn git_head(dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// JetStream 2.2 at the pinned commit: reuses `dir/jetstream2` (the
/// `bench js` checkout) when it is at that commit, otherwise fetches the
/// commit into `dir/jetstream2.2-<commit>`. Returns the directory name
/// under `dir`.
pub(crate) fn fetch_jetstream(dir: &Path) -> Result<String, String> {
    if git_head(&dir.join("jetstream2")).as_deref() == Some(JETSTREAM.commit) {
        return Ok("jetstream2".into());
    }
    let name = format!("jetstream2.2-{}", &JETSTREAM.commit[..12]);
    let target = dir.join(&name);
    if git_head(&target).as_deref() == Some(JETSTREAM.commit) {
        return Ok(name);
    }
    eprintln!(
        "xtask bench: downloading JetStream 2.2 @ {} from {JETSTREAM_GIT}",
        &JETSTREAM.commit[..12]
    );
    let _ = std::fs::remove_dir_all(&target);
    std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
    let git = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(&target)
            .args(args)
            .status()
            .is_ok_and(|s| s.success())
    };
    let ok = git(&["init", "--quiet"])
        && git(&[
            "fetch",
            "--quiet",
            "--depth",
            "1",
            JETSTREAM_GIT,
            JETSTREAM.commit,
        ])
        && git(&["checkout", "--quiet", "FETCH_HEAD"]);
    if ok {
        Ok(name)
    } else {
        Err(format!(
            "cannot fetch {JETSTREAM_GIT} @ {}",
            JETSTREAM.commit
        ))
    }
}

// ---------------------------------------------------------------- files

/// Writes the shared scripts and one page per test under `root/jsbench`.
/// Returns the page path (under the server root) per test.
pub(crate) fn write_pages(root: &Path, tests: &[Test]) -> Result<Vec<String>, String> {
    let dir = root.join("jsbench");
    let w = |p: PathBuf, s: &str| {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(&p, s).map_err(|e| format!("cannot write {}: {e}", p.display()))
    };
    w(dir.join("prelude.js"), PRELUDE_JS)?;
    w(dir.join("config.js"), PAGE_CONFIG_JS)?;
    w(dir.join("harness.js"), HARNESS_JS)?;
    w(dir.join("micro.js"), MICRO_JS)?;
    w(dir.join("wasm.js"), &wasm_js()?)?;
    let mut pages = Vec::new();
    for t in tests {
        let base = format!("jsbench/{}/{}", t.suite, t.name);
        w(root.join(format!("{base}.setup.js")), &t.setup)?;
        let mut html = String::from(
            "<!doctype html><meta charset=utf-8><title>testbench</title>\n\
             <script src=\"/jsbench/config.js\"></script>\n<script src=\"/jsbench/prelude.js\"></script>\n",
        );
        for f in &t.files {
            html.push_str(&format!("<script src=\"/{f}\"></script>\n"));
        }
        html.push_str(&format!(
            "<script src=\"/{base}.setup.js\"></script>\n<script src=\"/jsbench/harness.js\"></script>\n"
        ));
        w(root.join(format!("{base}.html")), &html)?;
        pages.push(format!("{base}.html"));
    }
    Ok(pages)
}

/// The single script oxjs runs for a test.
pub(crate) fn shell_script(root: &Path, t: &Test, iters: Iters) -> Result<String, String> {
    let mut s = iters.js();
    s.push_str(PRELUDE_JS);
    for f in &t.files {
        let text = if f == "jsbench/micro.js" {
            MICRO_JS.to_owned()
        } else if f == "jsbench/wasm.js" {
            wasm_js()?
        } else {
            std::fs::read_to_string(root.join(f)).map_err(|e| format!("cannot read {f}: {e}"))?
        };
        s.push_str(&text);
        s.push('\n');
    }
    s.push_str(&t.setup);
    s.push_str(HARNESS_JS);
    Ok(s)
}

/// Parses the harness result (`__tbResult` JSON) into a summary row.
pub(crate) fn summarize_result(raw: &Value) -> Value {
    let times: Vec<f64> = raw["times"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_f64)
        .collect();
    let error = raw["error"].as_str().filter(|s| !s.is_empty());
    let median = stats::median(&times).map(|m| (m * 1000.0).round() / 1000.0);
    json!({
        "ok": error.is_none() && median.is_some(),
        "median_ms": median,
        "first_ms": times.first().map(|t| (t * 1000.0).round() / 1000.0),
        "iterations": times.len(),
        "checksum": raw["checksum"],
        "error": error,
        "warning": raw["warning"],
        "timer": raw["timer"],
    })
}

fn failed(msg: impl Into<String>) -> Value {
    json!({ "ok": false, "error": msg.into() })
}

/// Runs a test in oxjs (one process; killed after `timeout`).
pub(crate) fn run_oxjs(oxjs: &Path, script: &Path, timeout: Duration) -> Value {
    run_oxjs_env(oxjs, script, timeout, &[])
}

/// [`run_oxjs`] with extra environment variables.
pub(crate) fn run_oxjs_env(
    oxjs: &Path,
    script: &Path,
    timeout: Duration,
    env: &[(&str, String)],
) -> Value {
    let mut cmd = Command::new(oxjs);
    cmd.arg(script);
    for (k, v) in env {
        cmd.env(k, v);
    }
    match proc::run(&mut cmd, timeout) {
        Err(e) => failed(e),
        Ok(r) if r.timed_out => failed(format!("timed out ({} s)", timeout.as_secs())),
        Ok(r) => match r
            .stdout
            .lines()
            .rev()
            .find_map(|l| l.strip_prefix("__TB__"))
            .and_then(|l| serde_json::from_str::<Value>(l).ok())
        {
            Some(v) => summarize_result(&v),
            None => failed(format!(
                "no result (exit {:?}): {}",
                r.code,
                super::tail(&r.stderr, 3).replace('\n', " | ")
            )),
        },
    }
}

/// Runs a test page in rustOmium (`xtask bench __jspage` child).
pub(crate) fn run_webview(xtask: &Path, url: &str, timeout: Duration) -> Value {
    let mut cmd = Command::new(xtask);
    cmd.args(["bench", "__jspage", url, &timeout.as_secs().to_string()])
        .env(
            "RUSTOMIUM_SCRIPT_TIMEOUT_MS",
            (timeout.as_millis()).to_string(),
        );
    match proc::run(&mut cmd, timeout + Duration::from_secs(30)) {
        Err(e) => failed(e),
        Ok(r) if r.timed_out => failed("the engine process hung (killed)"),
        Ok(r) => match r
            .stdout
            .lines()
            .rev()
            .find_map(|l| serde_json::from_str::<Value>(l).ok())
        {
            Some(v) if v["result"].is_object() => summarize_result(&v["result"]),
            Some(v) => failed(
                v["error"]
                    .as_str()
                    .unwrap_or("no result from the page")
                    .to_owned(),
            ),
            None => failed(format!(
                "the engine process exited ({:?}) without a result: {}",
                r.code,
                super::tail(&r.stderr, 3).replace('\n', " | ")
            )),
        },
    }
}

/// Runs a test page in Chrome (a new tab of `b`).
pub(crate) fn run_chrome(b: &mut Browser, url: &str, timeout: Duration) -> Result<Value, String> {
    let page = b.new_page(false, 1280, 800)?;
    let r = (|| {
        b.navigate(&page.session, url, Duration::from_secs(60))?;
        let deadline = Instant::now() + timeout;
        loop {
            let v = b.eval(&page.session, "globalThis.__tbResult", timeout)?;
            if let Some(s) = v.as_str() {
                let raw = serde_json::from_str::<Value>(s).map_err(|e| e.to_string())?;
                return Ok(summarize_result(&raw));
            }
            if Instant::now() > deadline {
                return Err(format!("timed out ({} s)", timeout.as_secs()));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    })();
    b.close_page(page);
    r
}

/// Geometric mean of the positive values.
pub(crate) fn geomean(values: &[f64]) -> Option<f64> {
    let v: Vec<f64> = values
        .iter()
        .copied()
        .filter(|x| x.is_finite() && *x > 0.0)
        .collect();
    (!v.is_empty()).then(|| (v.iter().map(|x| x.ln()).sum::<f64>() / v.len() as f64).exp())
}

/// Per-suite summary over test rows `{suite, oxjs, rustomium, chrome}`:
/// tests completed per engine, geometric means of the median times, and
/// the geometric mean of the per-test ratios (over tests both completed).
pub(crate) fn suite_summary(rows: &[Value]) -> Value {
    let engines = ["oxjs", "rustomium", "chrome"];
    let mut out = Map::new();
    for src in SOURCES {
        let sel: Vec<&Value> = rows.iter().filter(|r| r["suite"] == src.id).collect();
        if sel.is_empty() {
            continue;
        }
        let mut s = json!({ "name": src.name, "tests": sel.len() });
        for e in engines {
            let times: Vec<f64> = sel
                .iter()
                .filter(|r| r[e]["ok"] == true)
                .filter_map(|r| r[e]["median_ms"].as_f64())
                .collect();
            s[e] = json!({
                "completed": times.len(),
                "geomean_ms": geomean(&times).map(|g| (g * 1000.0).round() / 1000.0),
            });
        }
        for (a, key) in [
            ("oxjs", "oxjs_vs_chrome"),
            ("rustomium", "rustomium_vs_chrome"),
        ] {
            let ratios: Vec<f64> = sel
                .iter()
                .filter(|r| r[a]["ok"] == true && r["chrome"]["ok"] == true)
                .filter_map(|r| {
                    Some(r[a]["median_ms"].as_f64()? / r["chrome"]["median_ms"].as_f64()?)
                })
                .collect();
            s[key] = json!({ "tests": ratios.len(), "geomean_ratio": geomean(&ratios).map(|g| (g * 10.0).round() / 10.0) });
        }
        // Wrong results: checksums that differ from Chrome's.
        let mismatches: Vec<String> = sel
            .iter()
            .filter(|r| {
                let c = &r["chrome"]["checksum"];
                !c.is_null()
                    && ["oxjs", "rustomium"]
                        .iter()
                        .any(|e| !r[*e]["checksum"].is_null() && r[*e]["checksum"] != *c)
            })
            .filter_map(|r| r["name"].as_str().map(str::to_owned))
            .collect();
        s["checksum_mismatches"] = json!(mismatches);
        out.insert(src.id.into(), s);
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geomean_and_summary() {
        assert!((geomean(&[1.0, 4.0]).unwrap() - 2.0).abs() < 1e-9);
        assert_eq!(geomean(&[]), None);
        assert_eq!(geomean(&[0.0, f64::NAN]), None);
        let rows = vec![
            json!({ "suite": "micro", "name": "a",
                    "oxjs": { "ok": true, "median_ms": 100.0, "checksum": 1 },
                    "rustomium": { "ok": false, "error": "x" },
                    "chrome": { "ok": true, "median_ms": 1.0, "checksum": 1 } }),
            json!({ "suite": "micro", "name": "b",
                    "oxjs": { "ok": true, "median_ms": 400.0, "checksum": 2 },
                    "rustomium": { "ok": true, "median_ms": 50.0, "checksum": 2 },
                    "chrome": { "ok": true, "median_ms": 4.0, "checksum": 3 } }),
        ];
        let s = suite_summary(&rows);
        assert_eq!(s["micro"]["oxjs"]["completed"], 2);
        assert_eq!(s["micro"]["oxjs"]["geomean_ms"], 200.0);
        assert_eq!(s["micro"]["rustomium"]["completed"], 1);
        assert_eq!(s["micro"]["oxjs_vs_chrome"]["geomean_ratio"], 100.0);
        assert_eq!(s["micro"]["rustomium_vs_chrome"]["tests"], 1);
        assert_eq!(s["micro"]["checksum_mismatches"], json!(["b"]));
        assert!(s.get("sunspider").is_none());
    }

    #[test]
    fn summarizes_harness_results() {
        let v =
            summarize_result(&json!({ "times": [3.0, 1.0, 2.0], "checksum": 7, "error": null }));
        assert_eq!(
            (v["ok"].clone(), v["median_ms"].clone()),
            (json!(true), json!(2.0))
        );
        assert_eq!(v["first_ms"], 3.0);
        let v = summarize_result(&json!({ "times": [], "error": "TypeError: x" }));
        assert_eq!(v["ok"], false);
        assert_eq!(v["error"], "TypeError: x");
    }

    #[test]
    fn builds_tests_and_scripts() {
        let all = tests(None, Some((Path::new("unused"), "suites/js")), false);
        let quick = tests(None, Some((Path::new("unused"), "suites/js")), true);
        assert_eq!(
            all.len(),
            MICRO_TESTS.len() + WASM_TESTS.len() + JETSTREAM_TESTS.len()
        );
        assert!(quick.len() < all.len() && quick.iter().all(|t| !t.heavy));
        let rich = all.iter().find(|t| t.name == "richards").unwrap();
        assert_eq!(rich.files, ["suites/js/Octane/richards.js"]);
        assert_eq!(rich.id(), "jetstream/richards");
        let micro = &all[0];
        let script = shell_script(Path::new("unused"), micro, Iters::interpreter(true)).unwrap();
        assert!(script.starts_with("var __tbConfig = { minIters: 1,"));
        assert!(script.contains("__tbMicro") && script.contains("__TB__"));
        assert!(sunspider_setup("var x = 1;").contains("run: function () {\nvar x = 1;\n}"));
        assert!(Iters::jit(false).query().starts_with("min=7&max=500"));
    }

    /// Smoke test: every microbenchmark runs through the harness on
    /// oxide-js with a tiny scale and produces a checksum.
    #[test]
    fn microbenchmarks_run_on_oxide_js() {
        let mut script = Iters {
            min: 1,
            max: 1,
            min_time_ms: 0,
            max_time_ms: 0,
        }
        .js();
        script.push_str(PRELUDE_JS);
        script.push_str(MICRO_JS);
        // One setup per test: run them all from a single `__tbSetup`.
        script.push_str(
            "function __tbSetup() { return { run: function () { var out = {}; \
             for (var k in __tbMicro) out[k] = __tbMicro[k](1); return JSON.stringify(out); } }; }\n",
        );
        script.push_str(HARNESS_JS);
        let handle = std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(move || {
                let mut rt = oxide_js::Runtime::builder()
                    .stack_limit(32 * 1024 * 1024)
                    .build();
                rt.eval_script(&script, "micro-smoke.js")
                    .map_err(|e| e.to_string())?;
                Ok::<_, String>(rt.take_printed())
            })
            .unwrap();
        let printed = handle.join().unwrap().unwrap();
        let line = printed
            .iter()
            .find_map(|l| l.strip_prefix("__TB__"))
            .expect("harness printed a result");
        let v: Value = serde_json::from_str(line).unwrap();
        assert!(v["error"].is_null(), "{v}");
        let sums: Value = serde_json::from_str(v["checksum"].as_str().unwrap()).unwrap();
        for name in MICRO_TESTS {
            assert!(sums[*name].is_number(), "{name}: {sums}");
        }
        assert_eq!(sums.as_object().unwrap().len(), MICRO_TESTS.len());
        // Values checked against Chrome (V8) with the same scale.
        assert_eq!(sums, expected_micro_checksums(), "{sums}");
    }

    /// The WebAssembly kernels give the same checksums in both tiers.
    #[test]
    fn wasm_kernels_run_on_both_tiers() {
        let mut sums = Vec::new();
        for jit in [false, true] {
            let js = wasm_js().unwrap();
            let handle = std::thread::Builder::new()
                .stack_size(64 * 1024 * 1024)
                .spawn(move || {
                    let mut rt = oxide_js::Runtime::builder().jit(jit).build();
                    rt.set_wasm_compiled(jit);
                    rt.eval_script(&js, "wasm.js").map_err(|e| e.to_string())?;
                    let mut out = Vec::new();
                    for (name, _, _) in WASM_TESTS {
                        let v = rt
                            .eval(&format!("String(__tbWasm({name:?}, 1))"))
                            .map_err(|e| format!("{name}: {e}"))?;
                        out.push(v.as_string().map(|s| s.to_string()).unwrap_or_default());
                    }
                    Ok::<_, String>(out)
                })
                .unwrap();
            sums.push(handle.join().unwrap().unwrap());
        }
        assert_eq!(sums[0], sums[1]);
        // Values checked by hand: fib(24) = 46368, 78498 primes below 10^6.
        assert_eq!(sums[0][0], "46368");
        assert_eq!(sums[0][1], "78498");
    }

    /// Every kernel function compiles to machine code where the JIT runs.
    #[test]
    fn wasm_kernels_compile() {
        if !oxide_js::jit_available() {
            return;
        }
        let rt = oxide_js::Runtime::builder().jit(true).build();
        for (name, wat, _) in WASM_TESTS {
            let buf = wast::parser::ParseBuffer::new(wat).unwrap();
            let mut w: wast::Wat<'_> = wast::parser::parse(&buf).unwrap();
            let b = w.encode().unwrap();
            let m = oxide_js::raw::wasm::jsapi::compile_module(rt.vm(), &b).unwrap();
            assert!(
                m.compiled_mask.iter().all(|c| *c),
                "{name}: {:?}",
                m.compiled_mask
            );
        }
    }

    fn expected_micro_checksums() -> Value {
        json!({
            "prop-access": 11500800, "calls": 200000, "closures": 1009900,
            "string-build": 134840, "array-ops": 3294512, "regex": 30910,
            "json": 115620, "map-set": 843600,
        })
    }
}
