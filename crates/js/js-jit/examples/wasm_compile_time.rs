//! Times the creation of a WebAssembly module (decode, validate, compile)
//! with the compiled tier: `cargo run --release -p oxide-js-jit --features
//! wasm --example wasm_compile_time -- <file.wasm> [runs]`.
//!
//! `OXJS_WASM_JIT_STATS=1` adds the tier's own breakdown (translation,
//! Cranelift, installation).

use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: wasm_compile_time <file.wasm> [runs]");
        std::process::exit(2);
    };
    let runs: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(1);
    let bytes = std::fs::read(&path).expect("read the module");
    let Some(backend) = oxide_js_jit::wasm::backend() else {
        eprintln!("the compiled tier is not supported on this host");
        std::process::exit(1);
    };
    for run in 0..runs {
        let t0 = Instant::now();
        let mut module = oxide_js_wasm::decode::decode(&bytes).expect("decode");
        let t1 = Instant::now();
        let code = oxide_js_wasm::validate::validate(&mut module).expect("validate");
        let t2 = Instant::now();
        drop((module, code));
        let mut m = oxide_js_wasm::ModuleRt::new(&bytes).expect("valid");
        let t3 = Instant::now();
        m.compile_with(&*backend);
        let t4 = Instant::now();
        let compiled = m.compiled_mask.iter().filter(|&&b| b).count();
        println!(
            "run {run}: {} bytes, {} functions ({compiled} compiled): decode {:.1} ms, \
             validate {:.1} ms, ModuleRt::new {:.1} ms, compile {:.1} ms",
            bytes.len(),
            m.code.len(),
            (t1 - t0).as_secs_f64() * 1e3,
            (t2 - t1).as_secs_f64() * 1e3,
            (t3 - t2).as_secs_f64() * 1e3,
            (t4 - t3).as_secs_f64() * 1e3,
        );
        let t5 = Instant::now();
        drop(m);
        println!("  drop {:.1} ms", t5.elapsed().as_secs_f64() * 1e3);
    }
}
