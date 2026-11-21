//! oxjs: command-line shell for the oxide-js JavaScript engine.
//!
//! `oxjs file.js` runs a script (or `--module file.mjs` a module) and prints
//! `print(...)` output to stdout; without arguments it starts a REPL.

#![forbid(unsafe_code)]

use std::io::{BufRead, Write};
use std::path::Path;
use std::process::ExitCode;

use oxide_js::{FsLoader, Runtime};

/// Stack of the interpreter thread; the engine's native stack budget is
/// set well below it.
const STACK_SIZE: usize = 256 * 1024 * 1024;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let handle = std::thread::Builder::new()
        .stack_size(STACK_SIZE)
        .spawn(move || run(&args));
    match handle.map(|h| h.join()) {
        Ok(Ok(code)) => code,
        _ => {
            eprintln!("oxjs: internal error");
            ExitCode::FAILURE
        }
    }
}

fn new_runtime() -> Runtime {
    // `print` writes to stdout (see `flush`); imports load files relative to
    // the importing file (or the working directory).
    Runtime::builder()
        .stack_limit(STACK_SIZE / 2)
        .module_loader(FsLoader::new("."))
        .build()
}

fn run(args: &[String]) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("oxjs {}", oxide_js::VERSION);
            ExitCode::SUCCESS
        }
        Some("--help" | "-h") => {
            println!("usage: oxjs [--version] [--module] [<script.js>]");
            ExitCode::SUCCESS
        }
        Some("--module" | "-m") => match args.get(1) {
            Some(path) => run_file(path, true),
            None => {
                eprintln!("usage: oxjs --module <file>");
                ExitCode::FAILURE
            }
        },
        Some(path) => run_file(path, false),
        None => repl(),
    }
}

fn flush(rt: &mut Runtime) {
    for line in rt.take_printed() {
        println!("{line}");
    }
}

fn run_file(path: &str, module: bool) -> ExitCode {
    let source = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("oxjs: cannot read {path}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut rt = new_runtime();
    let abs = std::fs::canonicalize(path)
        .map_or_else(|_| path.to_owned(), |p| p.to_string_lossy().into_owned());
    let result = if module {
        rt.eval_module(Path::new(&abs), &source)
    } else {
        rt.eval_script(&source, &abs)
    }
    .and_then(|()| rt.run_jobs());
    flush(&mut rt);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("oxjs: {e}");
            ExitCode::FAILURE
        }
    }
}

fn repl() -> ExitCode {
    let mut rt = new_runtime();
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
