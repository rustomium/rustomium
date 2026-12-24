//! Developer automation for rustOmium. Run with `cargo xtask <command>`.

#![forbid(unsafe_code)]

mod acid3;
mod bench;
mod browse;
mod css;
mod deps;
mod html5lib;
mod icons;
mod mjsunit;
mod notices;
mod pool;
mod reftest;
mod release;
mod report;
mod sitecompat;
mod stylecheck;
mod suites;
mod test262;
mod testbench;
mod url;
mod wasm_spec;
mod webgl_cts;
mod wpt;
mod wpt_input;
mod wpt_media;
mod wpt_py;
mod wpt_security;
mod wpt_serve;
mod wpt_socket;
mod wpt_sub;
mod wpt_timing;

use std::process::{Command, ExitCode};

#[cfg(feature = "custom-alloc")]
#[global_allocator]
static GLOBAL: rustomium_alloc::RustomiumAlloc = rustomium_alloc::RustomiumAlloc;

const HELP: &str = "\
usage: cargo xtask <command> [args]

commands:
  ci                         run the same checks as CI (fmt, clippy, test, doc)
  check-deps                 check that no JS crate depends on a rustomium-* crate (D-17)
  release <cmd>              publish the library crates to crates.io (plan/bump/check/publish; see release.rs)
  icons                      render resources/icons/rustomium.svg to PNGs and rustomium.ico
  notices [--target <triple>] [--out <file>]
                             write THIRD-PARTY-NOTICES.txt for the rustomium binary (bundled
                             data licences + every linked crate with its licence texts)
  fetch [suite]              download pinned conformance suites (test262, html5lib-tests, wpt,
                             css-parsing-tests, wasm-testsuite, v8)
  test262 [filter] [opts]    run test262 against oxide-js
  html5lib [filter] [opts]   run html5lib-tests against the HTML parser
  css [filter] [opts]        run css-parsing-tests against the CSS parser and colour parser
  url [filter] [opts]        run WPT URL, IDNA and data: URL tests (url, net crates)
  wpt [filter] [opts]        run WPT testharness tests headlessly (css/, svg/, dom/, html/dom,
                             Interop areas, forms, workers, storage, ...; pass rates per area)
  wasm-spec [filter] [opts]  run the WebAssembly spec test suite (.wast) against oxide-js,
                             interpreter and compiled tier (`--tier interp|jit|both`)
  mjsunit [filter] [opts]    run V8's mjsunit tests against oxide-js (d8 shell shims, natives
                             rewritten to no-ops; skipped tests count as unimplemented)
  reftest [filter] [opts]    run WPT css/ and svg/ reftests through layout and paint (800x600, Ahem);
                             with -v, failing test/ref/diff PNGs go to target/reftest-failures/
  acid3 [--live]             run Acid3 from tests/acid3/ on a loopback server: score, failing
                             subtests, screenshot vs reference rendering in target/acid3/
  bench <cmd> [opts]         compare rustOmium with Chrome (startup, pageload, js, memory,
                             render, jsspeed, all); release build; results in target/bench/
  browse [opts]              real-window smoke test on live sites: tab switches must repaint,
                             no renderer crash, idle CPU and memory limits (release build;
                             Windows; results in target/browse/)
  testbench [opts]           short report: compliance, page display and JS speed vs Chrome,
                             site compatibility; target/testbench/report.{md,html,json}
  sitecompat [opts]          capture the sites of tests/sitecompat/sites.txt in rustOmium and
                             Chrome; gallery and status in target/sitecompat/<date>/

runner options:
  --update-expectations      record currently passing tests in tests/expectations/
  --verbose, -v              print every failure
  XTASK_JOBS=<n>             wpt and reftest: number of worker processes (default: cores)
  --parse-only               test262 only: parse each test file (no harness) and check
                             early errors; results go to the test262-parse expectations
  --jit, --no-jit            test262 and mjsunit: run with the baseline JIT on / off (default:
                             the OXJS_JIT environment variable, else off)
  --jit-threshold <n>        test262 and mjsunit: JIT tier-up threshold (0 = compile on first call)

A filter is a substring of test ids, e.g. `test/built-ins/Array` or `tests1.dat`.
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or_default();
    match args.first().map(String::as_str) {
        Some("ci") => ci(),
        Some("check-deps") => deps::run(),
        Some("release") => release::run(rest),
        Some("icons") => icons::run(rest),
        Some("notices") => notices::run(rest),
        Some("fetch") => fetch(rest),
        Some("test262") => test262::run(rest),
        Some("html5lib") => html5lib::run(rest),
        Some("css") => css::run(rest),
        Some("url") => url::run(rest),
        Some("wpt") => wpt::run(rest),
        Some("webgl-cts") => webgl_cts::run(rest),
        Some("wasm-spec") => wasm_spec::run(rest),
        Some("mjsunit") => mjsunit::run(rest),
        Some("reftest") => reftest::run(rest),
        Some("acid3") => acid3::run(rest),
        Some("bench") => bench::run(rest),
        Some("browse") => browse::run(rest),
        Some("testbench") => testbench::run(rest),
        Some("sitecompat") => sitecompat::run(rest),
        _ => {
            eprint!("{HELP}");
            ExitCode::FAILURE
        }
    }
}

fn fetch(args: &[String]) -> ExitCode {
    let wanted = args.first().map(String::as_str);
    let selected: Vec<_> = suites::ALL
        .iter()
        .filter(|s| {
            wanted.is_none_or(|w| w == s.name || (w == "html5lib" && s.name == "html5lib-tests"))
        })
        .collect();
    if selected.is_empty() {
        eprintln!("xtask: unknown suite {:?}", wanted.unwrap_or_default());
        return ExitCode::FAILURE;
    }
    for suite in selected {
        if let Err(e) = suites::fetch(suite) {
            eprintln!("xtask: {e}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

fn ci() -> ExitCode {
    let steps: &[&[&str]] = &[
        &["fmt", "--all", "--check"],
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ],
        &["test", "--workspace"],
        &["doc", "--workspace", "--no-deps"],
    ];
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    for step in steps {
        eprintln!("xtask: cargo {}", step.join(" "));
        let ok = Command::new(&cargo)
            .args(*step)
            // Same as CI: broken intra-doc links and other rustdoc warnings fail.
            .env("RUSTDOCFLAGS", "-D warnings")
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            eprintln!("xtask: step failed: cargo {}", step.join(" "));
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}
