//! oxjs: command-line shell for the oxide-js JavaScript engine.
//!
//! `oxjs file.js` runs a script (or `--module file.mjs` a module) and prints
//! `print(...)` output to stdout; without arguments it starts a REPL.
//!
//! `--jit` / `--no-jit` turn the baseline JIT on or off (default: on,
//! unless the `OXJS_JIT` environment variable is `0`); `--jit-threshold <n>` sets
//! the calls plus loop iterations before a function is compiled (0: on
//! first execution; default `OXJS_JIT_THRESHOLD`, else 500). `--host-262`
//! installs the test262 host object `$262` (`$262.gc()` runs a full
//! garbage collection, for memory measurements).
//!
//! The shell defines `performance.now()` (milliseconds since the shell
//! started, with the resolution of the system's monotonic clock), so that
//! scripts can time phases shorter than `Date.now()` resolves.

#![forbid(unsafe_code)]

use std::io::{BufRead, Write};
use std::path::Path;
use std::process::ExitCode;

use oxide_js::{FsLoader, Runtime};

#[cfg(feature = "custom-alloc")]
#[global_allocator]
static GLOBAL: rustomium_alloc::RustomiumAlloc = rustomium_alloc::RustomiumAlloc;

/// Stack of the interpreter thread; the engine's native stack budget is
/// set well below it.
const STACK_SIZE: usize = 256 * 1024 * 1024;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let handle = std::thread::Builder::new()
        .stack_size(STACK_SIZE)
        .spawn(move || run(&args));
    let result = handle.map(|h| h.join());
    // With `RUSTOMIUM_ALLOC_STATS` set, the allocator's statistics at exit.
    #[cfg(feature = "custom-alloc")]
    if std::env::var_os("RUSTOMIUM_ALLOC_STATS").is_some() {
        eprintln!("rustomium-alloc-stats {:?}", rustomium_alloc::stats());
    }
    match result {
        Ok(Ok(code)) => code,
        _ => {
            eprintln!("oxjs: internal error");
            ExitCode::FAILURE
        }
    }
}

/// Engine options from the command line.
#[derive(Debug, Default, Clone, Copy)]
struct Opts {
    jit: Option<bool>,
    jit_threshold: Option<u32>,
    host_262: bool,
}

fn new_runtime(opts: Opts) -> Runtime {
    // `print` writes to stdout (see `flush`); imports load files relative to
    // the importing file (or the working directory).
    let mut b = Runtime::builder()
        .stack_limit(STACK_SIZE / 2)
        .module_loader(FsLoader::new("."))
        .test262_host(opts.host_262);
    if let Some(on) = opts.jit {
        b = b.jit(on);
    }
    if let Some(t) = opts.jit_threshold {
        b = b.jit_threshold(t);
    }
    let mut rt = b.build();
    // `performance.now()` for timing scripts (see the module docs).
    let start = std::time::Instant::now();
    let defined = rt
        .register_function("__oxjsNow", move |_| {
            Ok(start.elapsed().as_secs_f64() * 1000.0)
        })
        .and_then(|()| {
            rt.eval_script(
                "globalThis.performance = { now: __oxjsNow }; delete globalThis.__oxjsNow;",
                "oxjs:performance",
            )
        });
    if defined.is_err() {
        eprintln!("oxjs: performance.now() is not available");
    }
    rt
}

const USAGE: &str = "usage: oxjs [--version] [--jit | --no-jit] [--jit-threshold <n>] [--host-262] [--module] [<script.js>]";

fn run(args: &[String]) -> ExitCode {
    let mut opts = Opts::default();
    let mut rest = args;
    while let Some(a) = rest.first() {
        match a.as_str() {
            "--jit" => opts.jit = Some(true),
            "--no-jit" => opts.jit = Some(false),
            "--host-262" => opts.host_262 = true,
            "--jit-threshold" => match rest.get(1).and_then(|v| v.parse().ok()) {
                Some(t) => {
                    opts.jit_threshold = Some(t);
                    rest = &rest[1..];
                }
                None => {
                    eprintln!("{USAGE}");
                    return ExitCode::FAILURE;
                }
            },
            _ => break,
        }
        rest = &rest[1..];
    }
    match rest.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("oxjs {}", oxide_js::VERSION);
            ExitCode::SUCCESS
        }
        Some("--help" | "-h") => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some("--module" | "-m") => match rest.get(1) {
            Some(path) => run_file(path, true, opts),
            None => {
                eprintln!("usage: oxjs --module <file>");
                ExitCode::FAILURE
            }
        },
        Some(path) => run_file(path, false, opts),
        None => repl(opts),
    }
}

fn flush(rt: &mut Runtime) {
    for line in rt.take_printed() {
        println!("{line}");
    }
}

fn run_file(path: &str, module: bool, opts: Opts) -> ExitCode {
    let source = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("oxjs: cannot read {path}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut rt = new_runtime(opts);
    let abs = std::fs::canonicalize(path)
        .map_or_else(|_| path.to_owned(), |p| p.to_string_lossy().into_owned());
    let result = if module {
        rt.eval_module(Path::new(&abs), &source)
    } else {
        rt.eval_script(&source, &abs)
    }
    .and_then(|()| rt.run_jobs())
    .and_then(|()| {
        // FinalizationRegistry cleanup tasks, once the script and its
        // promise jobs are done (each runs its own promise jobs).
        while rt.run_finalization_cleanup()? {}
        Ok(())
    });
    flush(&mut rt);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("oxjs: {e}");
            ExitCode::FAILURE
        }
    }
}

fn repl(opts: Opts) -> ExitCode {
    let mut rt = new_runtime(opts);
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    println!("oxjs {} (Ctrl+D to exit)", oxide_js::VERSION);
    loop {
        print!("> ");
        let _ = out.flush();
        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let r = rt
            .eval_to_string(&line, "repl")
            .and_then(|v| rt.run_jobs().map(|()| v));
        flush(&mut rt);
        match r {
            Ok(v) => println!("{v}"),
            Err(e) => println!("{e}"),
        }
    }
    ExitCode::SUCCESS
}
