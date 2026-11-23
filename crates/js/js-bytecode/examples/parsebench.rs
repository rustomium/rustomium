//! Front-end throughput on real scripts: parsing, parsing + scope
//! analysis, and parsing + scope analysis + (lazy) top-level compilation,
//! in MB/s (best of `--runs`, default 15: the least disturbed by other
//! activity on the machine).
//!
//! ```text
//! cargo run --release -p oxide-js-bytecode --example parsebench -- [--runs N] FILE...
//! ```

use std::rc::Rc;
use std::time::Instant;

use oxide_js_bytecode::scope::{TopLevel, resolve};
use oxide_js_parser::{Goal, ParseOptions, parse};

fn best(v: &[f64]) -> f64 {
    v.iter().copied().fold(f64::INFINITY, f64::min)
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut runs = 15usize;
    if let Some(i) = args.iter().position(|a| a == "--runs") {
        runs = args
            .get(i + 1)
            .and_then(|v| v.parse().ok())
            .unwrap_or(runs)
            .max(1);
        args.drain(i..(i + 2).min(args.len()));
    }
    // Run on a thread with a large stack (deeply nested bundles).
    let h = std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(move || run(&args, runs))
        .expect("spawn");
    h.join().expect("join");
}

fn run(files: &[String], runs: usize) {
    let opts = ParseOptions {
        max_stack_bytes: 32 << 20,
        ..ParseOptions::default()
    };
    println!(
        "{:<48} {:>8} {:>10} {:>12} {:>12}",
        "file", "KB", "parse MB/s", "+scope MB/s", "+compile MB/s"
    );
    let (mut tot_bytes, mut tot_parse, mut tot_scope, mut tot_compile) = (0.0, 0.0, 0.0, 0.0);
    for f in files {
        let Ok(src) = std::fs::read_to_string(f) else {
            eprintln!("{f}: unreadable (not UTF-8?)");
            continue;
        };
        // Scripts, or modules when the script goal fails (ES module bundles).
        let goal = if parse(&src, Goal::Script, &opts).is_ok() {
            Goal::Script
        } else if let Err(e) = parse(&src, Goal::Module, &opts) {
            eprintln!("{f}: {}", e.describe(&src));
            continue;
        } else {
            Goal::Module
        };
        let top = match goal {
            Goal::Script => TopLevel::Script,
            Goal::Module => TopLevel::Module,
        };
        let rc: Rc<str> = Rc::from(src.as_str());
        let (mut p, mut s, mut c) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..runs {
            let t = Instant::now();
            let prog = parse(&src, goal, &opts).expect("parse");
            p.push(t.elapsed().as_secs_f64());
            drop(prog);

            let t = Instant::now();
            let prog = parse(&src, goal, &opts).expect("parse");
            let res = resolve(&prog.ast, &prog.body, top, prog.strict, &[]);
            s.push(t.elapsed().as_secs_f64());
            drop(res);
            drop(prog);

            let t = Instant::now();
            let prog = parse(&src, goal, &opts).expect("parse");
            let ok = match goal {
                Goal::Script => oxide_js_bytecode::compile_script_lazy(prog, rc.clone()).is_ok(),
                Goal::Module => oxide_js_bytecode::compile_module_lazy(prog, rc.clone()).is_ok(),
            };
            c.push(t.elapsed().as_secs_f64());
            assert!(ok, "{f}: compile error");
        }
        let mb = src.len() as f64 / 1e6;
        let (mp, ms, mc) = (best(&p), best(&s), best(&c));
        tot_bytes += mb;
        tot_parse += mp;
        tot_scope += ms;
        tot_compile += mc;
        let name = f.rsplit(['/', '\\']).take(3).collect::<Vec<_>>();
        let name = name.into_iter().rev().collect::<Vec<_>>().join("/");
        println!(
            "{:<48} {:>8.0} {:>10.1} {:>12.1} {:>12.1}",
            name,
            mb * 1e3,
            mb / mp,
            mb / ms,
            mb / mc
        );
    }
    if tot_parse > 0.0 {
        println!(
            "{:<48} {:>8.0} {:>10.1} {:>12.1} {:>12.1}",
            "TOTAL",
            tot_bytes * 1e3,
            tot_bytes / tot_parse,
            tot_bytes / tot_scope,
            tot_bytes / tot_compile
        );
    }
}
