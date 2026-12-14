//! `cargo xtask wasm-spec`: the WebAssembly specification test suite
//! (`.wast` scripts of github.com/WebAssembly/testsuite, top directory)
//! against oxide-js's WebAssembly engine, with the interpreter and with the
//! Cranelift compiled tier.
//!
//! Scripts are parsed and their text-format modules encoded with the `wast`
//! crate; every command (module, `assert_*`, `invoke`, `register`) is one
//! test, with id `<file>:<line>` (interpreter) or `<file>:<line> (jit)`
//! (compiled tier). Malformed-module assertions written in the text format
//! test the text parser, not the engine, and are not counted.
//!
//! Options: the common runner options plus `--tier interp|jit|both`
//! (default: both).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use oxide_js::Runtime;
use oxide_js::raw::vm::{Value, Vm};
use oxide_js::raw::wasm::decode::ExternKind;
use oxide_js::raw::wasm::runtime::{
    self as wrt, Exit, ExternVal, InstanceRt, ModuleRt, Trap, call_func,
};
use wast::core::{NanPattern, V128Pattern, WastArgCore, WastRetCore};
use wast::parser::{self, ParseBuffer};
use wast::{QuoteWat, Wast, WastArg, WastDirective, WastExecute, WastInvoke, WastRet, Wat};

use crate::report::{self, Options, Outcome};
use crate::suites::{self, WASM_TESTSUITE};

const SPECTEST: &str = r#"(module
  (global (export "global_i32") i32 (i32.const 666))
  (global (export "global_i64") i64 (i64.const 666))
  (global (export "global_f32") f32 (f32.const 666.6))
  (global (export "global_f64") f64 (f64.const 666.6))
  (table (export "table") 10 20 funcref)
  (table (export "table64") i64 10 20 funcref)
  (memory (export "memory") 1 2)
  (func (export "print"))
  (func (export "print_i32") (param i32))
  (func (export "print_i64") (param i64))
  (func (export "print_f32") (param f32))
  (func (export "print_f64") (param f64))
  (func (export "print_i32_f32") (param i32 f32))
  (func (export "print_f64_f64") (param f64 f64))
)"#;

/// Statistics: functions compiled by the compiled tier, and all functions.
static COMPILED: AtomicUsize = AtomicUsize::new(0);
static FUNCS: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tier {
    Interp,
    Jit,
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    let mut tiers = vec![Tier::Interp, Tier::Jit];
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--tier" {
            tiers = match it.next().map(String::as_str) {
                Some("interp") => vec![Tier::Interp],
                Some("jit") => vec![Tier::Jit],
                Some("both") => vec![Tier::Interp, Tier::Jit],
                other => {
                    eprintln!("xtask: --tier expects interp, jit or both, got {other:?}");
                    return ExitCode::FAILURE;
                }
            };
        } else {
            rest.push(a.clone());
        }
    }
    let opts = match Options::parse(&rest) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("xtask: {e}");
            return ExitCode::FAILURE;
        }
    };
    let dir = match suites::require(&WASM_TESTSUITE) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("xtask: {e}");
            return ExitCode::FAILURE;
        }
    };
    if tiers.contains(&Tier::Jit) && !oxide_js::jit_available() {
        eprintln!(
            "xtask: the compiled tier is not available on this host; running the interpreter"
        );
        tiers.retain(|t| *t == Tier::Interp);
    }
    let mut files: Vec<PathBuf> = match std::fs::read_dir(&dir) {
        Ok(rd) => rd
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "wast"))
            .collect(),
        Err(e) => {
            eprintln!("xtask: cannot read {}: {e}", dir.display());
            return ExitCode::FAILURE;
        }
    };
    files.sort();
    let jobs: Vec<(PathBuf, Tier)> = files
        .iter()
        .flat_map(|f| tiers.iter().map(move |t| (f.clone(), *t)))
        .collect();
    let started = std::time::Instant::now();
    let results = run_jobs(&jobs, &opts);
    eprintln!("xtask: ran in {:.1?}", started.elapsed());
    eprintln!(
        "xtask: {} of {} functions compiled to machine code",
        COMPILED.load(Ordering::Relaxed),
        FUNCS.load(Ordering::Relaxed)
    );
    let (ids, outcomes): (Vec<String>, Vec<Outcome>) = results.into_iter().unzip();
    let run = report::Run {
        name: "wasm-spec",
        command: "cargo xtask wasm-spec",
        sources: &[&WASM_TESTSUITE],
    };
    report::finish(&run, &ids, &outcomes, &opts)
}

fn run_jobs(jobs: &[(PathBuf, Tier)], opts: &Options) -> Vec<(String, Outcome)> {
    // `XTASK_JOBS=n` caps the worker threads (default: all cores).
    let threads = std::env::var("XTASK_JOBS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
    let next = AtomicUsize::new(0);
    let out = Mutex::new(Vec::new());
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    std::thread::scope(|s| {
        for _ in 0..threads {
            std::thread::Builder::new()
                .stack_size(64 * 1024 * 1024)
                .spawn_scoped(s, || {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some((path, tier)) = jobs.get(i) else {
                            break;
                        };
                        let r = std::panic::catch_unwind(|| run_file(path, *tier, opts));
                        let r = r.unwrap_or_else(|p| {
                            let msg = p
                                .downcast_ref::<&str>()
                                .map(|s| (*s).to_owned())
                                .or_else(|| p.downcast_ref::<String>().cloned())
                                .unwrap_or_default();
                            vec![(file_id(path, 0, *tier), Outcome::Crash(msg))]
                        });
                        out.lock().expect("results").extend(r);
                    }
                })
                .expect("spawn test thread");
        }
    });
    std::panic::set_hook(previous_hook);
    out.into_inner().expect("results")
}

fn file_id(path: &Path, line: usize, tier: Tier) -> String {
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    match tier {
        Tier::Interp => format!("{name}:{line}"),
        Tier::Jit => format!("{name}:{line} (jit)"),
    }
}

/// The state of one script.
struct Script {
    rt: Runtime,
    /// Registered instances' exports, by registered name.
    registered: HashMap<String, HashMap<String, ExternVal>>,
    /// Named instances.
    instances: HashMap<String, Rc<InstanceRt>>,
    /// Named module definitions.
    definitions: HashMap<String, Rc<ModuleRt>>,
    /// The most recent instance.
    current: Option<Rc<InstanceRt>>,
    /// The JS objects standing for `ref.host N` / `ref.extern N`.
    hosts: HashMap<u32, oxide_js::raw::vm::ObjRef>,
}

fn run_file(path: &Path, tier: Tier, opts: &Options) -> Vec<(String, Outcome)> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => return vec![(file_id(path, 0, tier), Outcome::Fail(e.to_string()))],
    };
    let mut lexer = wast::lexer::Lexer::new(&text);
    lexer.allow_confusing_unicode(true);
    let buf = match ParseBuffer::new_with_lexer(lexer) {
        Ok(b) => b,
        Err(e) => return vec![(file_id(path, 0, tier), Outcome::Fail(e.to_string()))],
    };
    let wast: Wast<'_> = match parser::parse(&buf) {
        Ok(w) => w,
        Err(e) => {
            let id = file_id(path, 0, tier);
            return if opts.matches(&id) {
                vec![(id, Outcome::Fail(format!("parse: {e}")))]
            } else {
                Vec::new()
            };
        }
    };
    let mut rt = Runtime::builder()
        .print(false)
        .jit(tier == Tier::Jit)
        .build();
    rt.set_wasm_compiled(tier == Tier::Jit);
    let mut s = Script {
        rt,
        registered: HashMap::new(),
        instances: HashMap::new(),
        definitions: HashMap::new(),
        current: None,
        hosts: HashMap::new(),
    };
    if let Err(e) = s.register_spectest() {
        return vec![(file_id(path, 0, tier), Outcome::Fail(e))];
    }
    let mut out = Vec::new();
    for mut d in wast.directives {
        let (line, _) = d.span().linecol_in(&text);
        let id = file_id(path, line + 1, tier);
        if !opts.matches(&id)
            && !matches!(
                d,
                WastDirective::Module(_)
                    | WastDirective::Register { .. }
                    | WastDirective::ModuleDefinition(_)
                    | WastDirective::ModuleInstance { .. }
            )
        {
            continue;
        }
        s.rt.set_step_limit(Some(2_000_000_000));
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.directive(&mut d)));
        let outcome = match r {
            Ok(Ok(true)) => Some(Outcome::Pass),
            Ok(Ok(false)) => None,
            Ok(Err(e)) => Some(Outcome::Fail(e)),
            Err(p) => Some(Outcome::Crash(
                p.downcast_ref::<&str>()
                    .map(|s| (*s).to_owned())
                    .or_else(|| p.downcast_ref::<String>().cloned())
                    .unwrap_or_default(),
            )),
        };
        if let Some(o) = outcome
            && opts.matches(&id)
        {
            out.push((id, o));
        }
    }
    out
}

fn describe_exit(vm: &mut Vm, e: &Exit) -> String {
    match e {
        Exit::Trap(t) => format!("trap: {}", t.message()),
        Exit::Throw(oxide_js::raw::vm::Throw::Value(v)) => {
            let v = v.clone();
            format!("exception: {}", vm.describe_value(&v))
        }
        Exit::Throw(oxide_js::raw::vm::Throw::Halt(h)) => format!("halt: {h:?}"),
    }
}

impl Script {
    fn vm(&mut self) -> &mut Vm {
        self.rt.vm_mut()
    }

    fn register_spectest(&mut self) -> Result<(), String> {
        let buf = ParseBuffer::new(SPECTEST).map_err(|e| e.to_string())?;
        let mut wat: Wat<'_> = parser::parse(&buf).map_err(|e| e.to_string())?;
        let bytes = wat.encode().map_err(|e| e.to_string())?;
        let m = self.compile(&bytes)?;
        let inst = self.instantiate(&m)?;
        let exports = self.exports_of(&inst);
        self.registered.insert("spectest".into(), exports);
        Ok(())
    }

    fn compile(&mut self, bytes: &[u8]) -> Result<Rc<ModuleRt>, String> {
        let m = oxide_js::raw::wasm::jsapi::compile_module(self.vm(), bytes)
            .map_err(|e| format!("compile error: {e}"))?;
        COMPILED.fetch_add(
            m.compiled_mask.iter().filter(|c| **c).count(),
            Ordering::Relaxed,
        );
        FUNCS.fetch_add(m.compiled_mask.len(), Ordering::Relaxed);
        Ok(m)
    }

    fn resolve_imports(&mut self, m: &ModuleRt) -> Result<Vec<ExternVal>, String> {
        let mut out = Vec::new();
        for imp in &m.module.imports {
            let Some(v) = self
                .registered
                .get(&imp.module)
                .and_then(|e| e.get(&imp.name))
                .cloned()
            else {
                return Err(format!("unknown import {}.{}", imp.module, imp.name));
            };
            wrt::extern_matches(self.rt.vm(), &m.module, &imp.desc, &v)
                .map_err(|e| format!("incompatible import {}.{}: {e}", imp.module, imp.name))?;
            out.push(v);
        }
        Ok(out)
    }

    fn instantiate(&mut self, m: &Rc<ModuleRt>) -> Result<Rc<InstanceRt>, String> {
        let imports = self.resolve_imports(m)?;
        match wrt::instantiate(self.vm(), m, imports) {
            Ok(i) => Ok(i),
            Err(wrt::InstantiateError::Resource(e)) => Err(format!("resource: {e}")),
            Err(wrt::InstantiateError::Exit(e)) => {
                let d = describe_exit(self.vm(), &e);
                Err(format!("instantiation: {d}"))
            }
        }
    }

    fn exports_of(&mut self, inst: &Rc<InstanceRt>) -> HashMap<String, ExternVal> {
        let mut out = HashMap::new();
        let exports = inst.module.module.exports.clone();
        for e in exports {
            let v = match e.kind {
                ExternKind::Func => ExternVal::Func(inst.func(self.vm(), e.index)),
                ExternKind::Table => ExternVal::Table(inst.tables[e.index as usize].clone()),
                ExternKind::Memory => ExternVal::Memory(inst.mems[e.index as usize].clone()),
                ExternKind::Global => ExternVal::Global(inst.globals[e.index as usize].clone()),
                ExternKind::Tag => ExternVal::Tag(inst.tags[e.index as usize].clone()),
            };
            out.insert(e.name, v);
        }
        out
    }

    fn instance(&self, id: Option<wast::token::Id<'_>>) -> Result<Rc<InstanceRt>, String> {
        match id {
            Some(id) => self
                .instances
                .get(id.name())
                .cloned()
                .ok_or_else(|| format!("unknown instance ${}", id.name())),
            None => self
                .current
                .clone()
                .ok_or_else(|| "no current instance".into()),
        }
    }

    fn export(
        &mut self,
        module: Option<wast::token::Id<'_>>,
        name: &str,
    ) -> Result<ExternVal, String> {
        let inst = self.instance(module)?;
        self.exports_of(&inst)
            .remove(name)
            .ok_or_else(|| format!("unknown export {name:?}"))
    }

    /// Runs a directive: `Ok(true)` passed, `Ok(false)` not counted.
    fn directive(&mut self, d: &mut WastDirective<'_>) -> Result<bool, String> {
        match d {
            WastDirective::Module(q) => {
                let name = q.name().map(|n| n.name().to_owned());
                let bytes = q.encode().map_err(|e| format!("encode: {e}"))?;
                let m = self.compile(&bytes)?;
                let inst = self.instantiate(&m)?;
                if let Some(n) = name {
                    self.instances.insert(n, inst.clone());
                }
                self.current = Some(inst);
                Ok(true)
            }
            WastDirective::ModuleDefinition(q) => {
                let name = q.name().map(|n| n.name().to_owned());
                let bytes = q.encode().map_err(|e| format!("encode: {e}"))?;
                let m = self.compile(&bytes)?;
                if let Some(n) = name {
                    self.definitions.insert(n, m);
                }
                Ok(true)
            }
            WastDirective::ModuleInstance {
                instance, module, ..
            } => {
                let m = match module {
                    Some(id) => self
                        .definitions
                        .get(id.name())
                        .cloned()
                        .ok_or_else(|| format!("unknown module ${}", id.name()))?,
                    None => return Err("module instance without a module".into()),
                };
                let inst = self.instantiate(&m)?;
                if let Some(i) = instance {
                    self.instances.insert(i.name().to_owned(), inst.clone());
                }
                self.current = Some(inst);
                Ok(true)
            }
            WastDirective::Register { name, module, .. } => {
                let inst = self.instance(*module)?;
                let exports = self.exports_of(&inst);
                self.registered.insert((*name).to_owned(), exports);
                Ok(true)
            }
            WastDirective::Invoke(inv) => {
                self.invoke(inv).map_err(|e| e.1)?;
                Ok(true)
            }
            WastDirective::AssertReturn { exec, results, .. } => {
                let got = match exec {
                    WastExecute::Invoke(inv) => self.invoke(inv).map_err(|e| e.1)?,
                    WastExecute::Get { module, global, .. } => {
                        match self.export(*module, global)? {
                            ExternVal::Global(g) => (vec![g.ty.ty], vec![g.lo.get(), g.hi.get()]),
                            _ => return Err("not a global".into()),
                        }
                    }
                    WastExecute::Wat(_) => return Ok(false),
                };
                self.check_results(&got.0, &got.1, results)?;
                Ok(true)
            }
            WastDirective::AssertTrap { exec, message, .. } => match exec {
                WastExecute::Invoke(inv) => match self.invoke(inv) {
                    Ok(_) => Err(format!("expected trap {message:?}, got a result")),
                    Err((Some(Exit::Trap(_)), _)) => Ok(true),
                    Err((_, e)) => Err(format!("expected trap {message:?}, got {e}")),
                },
                WastExecute::Wat(w) => {
                    let bytes = w.encode().map_err(|e| format!("encode: {e}"))?;
                    let m = self.compile(&bytes)?;
                    let imports = self.resolve_imports(&m)?;
                    match wrt::instantiate(self.vm(), &m, imports) {
                        Ok(_) => Err(format!("expected trap {message:?} at instantiation")),
                        Err(wrt::InstantiateError::Exit(Exit::Trap(_))) => Ok(true),
                        Err(e) => Err(format!("expected trap, got {e:?}")),
                    }
                }
                WastExecute::Get { .. } => Ok(false),
            },
            WastDirective::AssertExhaustion { call, .. } => match self.invoke(call) {
                Ok(_) => Err("expected stack exhaustion".into()),
                Err((Some(Exit::Trap(Trap::StackExhausted)), _)) => Ok(true),
                Err((Some(Exit::Throw(oxide_js::raw::vm::Throw::Value(_))), _)) => Ok(true),
                Err((_, e)) => Err(format!("expected stack exhaustion, got {e}")),
            },
            WastDirective::AssertInvalid {
                module, message, ..
            } => {
                let Ok(bytes) = module.encode() else {
                    return Ok(false);
                };
                match ModuleRt::new(&bytes) {
                    Ok(_) => Err(format!("expected invalid module ({message})")),
                    Err(_) => Ok(true),
                }
            }
            WastDirective::AssertMalformed {
                module, message, ..
            } => {
                if !matches!(module, QuoteWat::Wat(_)) {
                    return Ok(false);
                }
                let Ok(bytes) = module.encode() else {
                    return Ok(false);
                };
                match ModuleRt::new(&bytes) {
                    Ok(_) => Err(format!("expected malformed module ({message})")),
                    Err(_) => Ok(true),
                }
            }
            WastDirective::AssertUnlinkable {
                module, message, ..
            } => {
                let bytes = module.encode().map_err(|e| format!("encode: {e}"))?;
                let m = self.compile(&bytes)?;
                match self.instantiate(&m) {
                    Ok(_) => Err(format!("expected unlinkable module ({message})")),
                    Err(_) => Ok(true),
                }
            }
            WastDirective::AssertInvalidCustom { .. }
            | WastDirective::AssertMalformedCustom { .. } => Ok(false),
            WastDirective::AssertException { exec, .. } => match exec {
                WastExecute::Invoke(inv) => match self.invoke(inv) {
                    Ok(_) => Err("expected an exception, got a result".into()),
                    Err((Some(Exit::Throw(oxide_js::raw::vm::Throw::Value(_))), _)) => Ok(true),
                    Err((_, e)) => Err(format!("expected an exception, got {e}")),
                },
                _ => Ok(false),
            },
            WastDirective::AssertSuspension { .. }
            | WastDirective::Thread(_)
            | WastDirective::Wait { .. } => Err("not supported".into()),
        }
    }

    /// Invokes an export; returns its result types and slots.
    #[allow(clippy::type_complexity)]
    fn invoke(
        &mut self,
        inv: &WastInvoke<'_>,
    ) -> Result<(Vec<oxide_js::raw::wasm::types::ValType>, Vec<u64>), (Option<Exit>, String)> {
        let f = match self.export(inv.module, inv.name) {
            Ok(ExternVal::Func(f)) => f,
            Ok(_) => return Err((None, "not a function".into())),
            Err(e) => return Err((None, e)),
        };
        let ty = f.ty.clone();
        let n = ty.param_slots().max(ty.result_slots()) as usize;
        let mut slots = vec![0u64; n.max(1)];
        let mut off = 0;
        if inv.args.len() != ty.params.len() {
            return Err((None, "wrong number of arguments".into()));
        }
        for (a, &t) in inv.args.iter().zip(ty.params.iter()) {
            let WastArg::Core(a) = a else {
                return Err((None, "component value".into()));
            };
            let v = self.arg(a).map_err(|e| (None, e))?;
            slots[off] = v[0];
            if t.slots() == 2 {
                slots[off + 1] = v[1];
            }
            off += t.slots() as usize;
        }
        match call_func(self.vm(), &f, &mut slots) {
            Ok(()) => {
                slots.truncate(ty.result_slots() as usize);
                Ok((ty.results.to_vec(), slots))
            }
            Err(e) => {
                let d = describe_exit(self.vm(), &e);
                Err((Some(e), d))
            }
        }
    }

    fn arg(&mut self, a: &WastArgCore<'_>) -> Result<[u64; 2], String> {
        Ok(match a {
            WastArgCore::I32(x) => [u64::from(*x as u32), 0],
            WastArgCore::I64(x) => [*x as u64, 0],
            WastArgCore::F32(x) => [u64::from(x.bits), 0],
            WastArgCore::F64(x) => [x.bits, 0],
            WastArgCore::V128(v) => {
                let b = u128::from_le_bytes(v.to_le_bytes());
                [b as u64, (b >> 64) as u64]
            }
            WastArgCore::RefNull(_) => [0, 0],
            WastArgCore::RefExtern(n) | WastArgCore::RefHost(n) => [self.host(*n), 0],
        })
    }

    /// The reference of host object `n` (created on first use, rooted by
    /// the VM's host data).
    fn host(&mut self, n: u32) -> u64 {
        let o = match self.hosts.get(&n) {
            Some(&o) => o,
            None => {
                let o = self.vm().new_object();
                self.hosts.insert(n, o);
                let all: Vec<Value> = self.hosts.values().map(|&o| Value::Object(o)).collect();
                let a = self.vm().new_array(all);
                self.vm()
                    .host_data
                    .insert("wasm-spec hosts", Value::Object(a));
                o
            }
        };
        wrt::ref_bits(Some(o))
    }

    fn check_results(
        &mut self,
        types: &[oxide_js::raw::wasm::types::ValType],
        slots: &[u64],
        expected: &[WastRet<'_>],
    ) -> Result<(), String> {
        if types.len() != expected.len() {
            return Err(format!(
                "expected {} results, got {}",
                expected.len(),
                types.len()
            ));
        }
        let mut off = 0;
        for (i, (t, e)) in types.iter().zip(expected).enumerate() {
            let WastRet::Core(e) = e else {
                return Err("component value".into());
            };
            let v = [slots[off], slots.get(off + 1).copied().unwrap_or(0)];
            off += t.slots() as usize;
            if !self.matches(*t, v, e) {
                return Err(format!("result {i}: expected {e:?}, got {t} {v:x?}"));
            }
        }
        Ok(())
    }

    fn matches(
        &mut self,
        t: oxide_js::raw::wasm::types::ValType,
        v: [u64; 2],
        e: &WastRetCore<'_>,
    ) -> bool {
        use oxide_js::raw::wasm::canon;
        use oxide_js::raw::wasm::gc;
        use oxide_js::raw::wasm::types::{HeapType as H, ValType as T};
        let top = match t {
            T::Ref(r) => Some(canon::top(r.heap)),
            _ => None,
        };
        let gc_kind = |vm: &Vm, bits: u64| gc::object(vm, bits).map(|o| o.layout.kind);
        match e {
            WastRetCore::I32(x) => t == T::I32 && v[0] as u32 == *x as u32,
            WastRetCore::I64(x) => t == T::I64 && v[0] == *x as u64,
            WastRetCore::F32(p) => t == T::F32 && f32_matches(v[0] as u32, p),
            WastRetCore::F64(p) => t == T::F64 && f64_matches(v[0], p),
            WastRetCore::V128(p) => {
                t == T::V128 && v128_matches(u128::from(v[0]) | (u128::from(v[1]) << 64), p)
            }
            WastRetCore::RefNull(_) => t.is_ref() && v[0] == 0,
            WastRetCore::RefFunc(_) => top == Some(H::Func) && v[0] != 0,
            WastRetCore::RefExtern(n) => {
                if top != Some(H::Extern) || v[0] == 0 {
                    return false;
                }
                match n {
                    None => true,
                    Some(n) => v[0] == self.host(*n),
                }
            }
            WastRetCore::RefHost(n) => top == Some(H::Any) && v[0] == self.host(*n),
            WastRetCore::RefAny => top == Some(H::Any) && v[0] != 0,
            WastRetCore::RefEq => {
                top == Some(H::Any) && (gc::is_i31(v[0]) || gc::object(self.vm(), v[0]).is_some())
            }
            WastRetCore::RefI31 => top == Some(H::Any) && gc::is_i31(v[0]),
            WastRetCore::RefStruct => {
                top == Some(H::Any) && gc_kind(self.vm(), v[0]) == Some(canon::Kind::Struct)
            }
            WastRetCore::RefArray => {
                top == Some(H::Any) && gc_kind(self.vm(), v[0]) == Some(canon::Kind::Array)
            }
            WastRetCore::Either(alts) => alts.iter().any(|a| self.matches(t, v, a)),
            _ => false,
        }
    }
}

fn f32_matches(bits: u32, p: &NanPattern<wast::token::F32>) -> bool {
    match p {
        NanPattern::CanonicalNan => bits & 0x7FFF_FFFF == 0x7FC0_0000,
        NanPattern::ArithmeticNan => bits & 0x7FC0_0000 == 0x7FC0_0000,
        NanPattern::Value(x) => bits == x.bits,
    }
}

fn f64_matches(bits: u64, p: &NanPattern<wast::token::F64>) -> bool {
    match p {
        NanPattern::CanonicalNan => bits & 0x7FFF_FFFF_FFFF_FFFF == 0x7FF8_0000_0000_0000,
        NanPattern::ArithmeticNan => bits & 0x7FF8_0000_0000_0000 == 0x7FF8_0000_0000_0000,
        NanPattern::Value(x) => bits == x.bits,
    }
}

fn v128_matches(v: u128, p: &V128Pattern) -> bool {
    let b = v.to_le_bytes();
    match p {
        V128Pattern::I8x16(l) => l.iter().enumerate().all(|(i, x)| b[i] == *x as u8),
        V128Pattern::I16x8(l) => l
            .iter()
            .enumerate()
            .all(|(i, x)| u16::from_le_bytes([b[2 * i], b[2 * i + 1]]) == *x as u16),
        V128Pattern::I32x4(l) => l.iter().enumerate().all(|(i, x)| {
            u32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]) == *x as u32
        }),
        V128Pattern::I64x2(l) => l.iter().enumerate().all(|(i, x)| {
            let mut a = [0u8; 8];
            a.copy_from_slice(&b[8 * i..8 * i + 8]);
            u64::from_le_bytes(a) == *x as u64
        }),
        V128Pattern::F32x4(l) => l.iter().enumerate().all(|(i, p)| {
            f32_matches(
                u32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]),
                p,
            )
        }),
        V128Pattern::F64x2(l) => l.iter().enumerate().all(|(i, p)| {
            let mut a = [0u8; 8];
            a.copy_from_slice(&b[8 * i..8 * i + 8]);
            f64_matches(u64::from_le_bytes(a), p)
        }),
    }
}
