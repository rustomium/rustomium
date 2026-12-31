//! Guard-page memories (`wasm::guard`): out-of-bounds accesses of every
//! width trap at the end of memory, after `memory.grow`, past the budget
//! of guarded memories (where compiled code checks bounds again), and
//! faults that are not out-of-bounds accesses of compiled WebAssembly still
//! crash the process.
//!
//! Guarded memories are counted per process, so everything that creates
//! them runs under one lock.

use std::rc::Rc;
use std::sync::Mutex;

use oxide_js_vm::Vm;
use oxide_js_wasm::runtime::{Exit, InstanceRt, ModuleRt, call_func, instantiate};

use super::super::guard;

pub(super) static LOCK: Mutex<()> = Mutex::new(());

/// Encodes WebAssembly text.
pub(super) fn wat(src: &str) -> Vec<u8> {
    let buf = wast::parser::ParseBuffer::new(src).expect("lexes");
    let mut w: wast::Wat<'_> = wast::parser::parse(&buf).expect("parses");
    w.encode().expect("encodes")
}

/// A VM whose WebAssembly memories come from the compiled tier (guarded
/// when guard pages are on).
pub(super) fn vm_with_backend() -> Vm {
    let mut vm = super::vm();
    oxide_js_wasm::set_backend(&mut vm, super::super::backend());
    vm
}

/// Runs function `f` of `inst` on `args`: its result slot, or the trap.
pub(super) fn run(vm: &mut Vm, inst: &Rc<InstanceRt>, f: u32, args: &[u64]) -> String {
    let fi = inst.func(vm, f);
    let mut s = args.to_vec();
    s.resize(s.len().max(2), 0);
    match call_func(vm, &fi, &mut s) {
        Ok(()) => format!("{:x}", s[0]),
        Err(Exit::Trap(t)) => format!("trap {t:?}"),
        Err(_) => "exception".into(),
    }
}

const KINDS: &[(&str, &str, u32)] = &[
    ("i32.load8_u", "i32", 1),
    ("i32.load8_s", "i32", 1),
    ("i32.load16_u", "i32", 2),
    ("i32.load16_s", "i32", 2),
    ("i32.load", "i32", 4),
    ("i64.load8_u", "i64", 1),
    ("i64.load16_s", "i64", 2),
    ("i64.load32_u", "i64", 4),
    ("i64.load", "i64", 8),
    ("f32.load", "f32", 4),
    ("f64.load", "f64", 8),
    ("v128.load", "v128", 16),
    ("v128.load64_splat", "v128", 8),
    ("v128.load32_zero", "v128", 4),
];

const STORES: &[(&str, &str, u32)] = &[
    ("i32.store8", "i32", 1),
    ("i32.store16", "i32", 2),
    ("i32.store", "i32", 4),
    ("i64.store32", "i64", 4),
    ("i64.store", "i64", 8),
    ("f32.store", "f32", 4),
    ("f64.store", "f64", 8),
    ("v128.store", "v128", 16),
];

/// Static offsets: none, small, and past the guard region (checked
/// explicitly even in guarded memories).
const OFFSETS: &[u32] = &[0, 7, 65_536, 0xC000_0000];

/// A module with one memory of `pages` (maximum 4), a load function per
/// kind and offset (`(param i32) (result i64)`, folding the value into an
/// i64), a store per kind and offset (`(param i32)`, storing a fixed
/// pattern), and `grow` (function 0).
fn access_module(pages: u32) -> String {
    let mut f = String::from(
        "(func (param i32) (result i64) (i64.extend_i32_s (memory.grow (local.get 0))))\n",
    );
    let fold = |t: &str| match t {
        "i32" => "i64.extend_i32_u",
        "i64" => "",
        "f32" => "i32.reinterpret_f32 i64.extend_i32_u",
        "f64" => "i64.reinterpret_f64",
        _ => "i64x2.extract_lane 0",
    };
    for &off in OFFSETS {
        for (op, t, _) in KINDS {
            f.push_str(&format!(
                "(func (param i32) (result i64) (local.get 0) ({op} offset={off}) {})\n",
                fold(t)
            ));
        }
        for (op, t, _) in STORES {
            let v = match *t {
                "i32" => "(i32.const 0x5a5a5a5a)".to_owned(),
                "i64" => "(i64.const 0x5a5a5a5a5a5a5a5a)".to_owned(),
                "f32" => "(f32.const 1.5)".to_owned(),
                "f64" => "(f64.const 2.5)".to_owned(),
                _ => "(v128.const i64x2 0x0102030405060708 0x1112131415161718)".to_owned(),
            };
            f.push_str(&format!(
                "(func (param i32) (result i64) (local.get 0) {v} ({op} offset={off}) (i64.const 1))\n"
            ));
        }
    }
    format!("(module (memory {pages} 4)\n{f})")
}

/// Index probes around the end of a memory of `len` bytes for an access
/// of `size` bytes at offset `off`.
fn probes(len: u64, size: u32, off: u32) -> Vec<u64> {
    let end = len.saturating_sub(u64::from(off) + u64::from(size));
    let mut v = vec![
        0,
        end,
        end + 1,
        end + u64::from(size),
        len,
        0xFFFF_FFFF,
        0x8000_0000,
    ];
    v.extend([end.saturating_sub(1), 0xFFFF_FFFF - u64::from(size)]);
    v.into_iter().map(|x| x & 0xFFFF_FFFF).collect()
}

/// Every load and store at the boundary of `inst`'s memory (`len` bytes)
/// agrees with the interpreter (`reference`).
fn check_accesses(vm: &mut Vm, inst: &Rc<InstanceRt>, reference: &Rc<InstanceRt>, len: u64) {
    let mut f = 1;
    for &off in OFFSETS {
        for (op, _, size) in KINDS.iter().chain(STORES) {
            for a in probes(len, *size, off) {
                let got = run(vm, inst, f, &[a]);
                let want = run(vm, reference, f, &[a]);
                assert_eq!(got, want, "{op} offset={off} at {a:#x} (memory {len:#x})");
            }
            f += 1;
        }
    }
}

fn instances(vm: &mut Vm, pages: u32) -> (Rc<InstanceRt>, Rc<InstanceRt>) {
    let bytes = wat(&access_module(pages));
    let backend = super::super::backend().expect("backend");
    let interp = Rc::new(ModuleRt::new(&bytes).expect("valid"));
    let mut jit = ModuleRt::new(&bytes).expect("valid");
    jit.compile_with(&*backend);
    assert!(jit.compiled_mask.iter().all(|&b| b), "not compiled");
    let jit = Rc::new(jit);
    let a = instantiate(vm, &jit, Vec::new()).expect("instance");
    let b = instantiate(vm, &interp, Vec::new()).expect("instance");
    (a, b)
}

#[test]
fn guard_pages() {
    let Some(_) = super::super::backend() else {
        return;
    };
    let _l = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut vm = vm_with_backend();

    // Every width at the boundary, in a memory of one page, of none, and
    // after growing.
    for pages in [1, 0] {
        let (inst, reference) = instances(&mut vm, pages);
        assert_eq!(inst.mems[0].guarded, guard::enabled());
        let len = u64::from(pages) * 65_536;
        check_accesses(&mut vm, &inst, &reference, len);
        // Grow both by 2 pages, then access the new end.
        assert_eq!(run(&mut vm, &inst, 0, &[2]), format!("{pages:x}"));
        assert_eq!(run(&mut vm, &reference, 0, &[2]), format!("{pages:x}"));
        check_accesses(&mut vm, &inst, &reference, len + 2 * 65_536);
        // Past the maximum: -1, nothing changes.
        assert_eq!(run(&mut vm, &inst, 0, &[3]), "ffffffffffffffff");
        check_accesses(&mut vm, &inst, &reference, len + 2 * 65_536);
    }

    // Past the budget of guarded memories: the memories are heap vectors,
    // and the module's instances run the variant that checks bounds.
    if guard::enabled() {
        let mut keep = Vec::new();
        let mut unguarded = None;
        for _ in 0..guard::MAX_MEMORIES + 2 {
            let (inst, reference) = instances(&mut vm, 1);
            if !inst.mems[0].guarded {
                unguarded = Some((inst, reference));
                break;
            }
            keep.push(inst);
        }
        let (inst, reference) = unguarded.expect("the budget ends");
        check_accesses(&mut vm, &inst, &reference, 65_536);
        // Memories freed (with their VM): guarded again.
        drop((keep, inst, reference, vm));
        let mut vm = vm_with_backend();
        let (inst, _) = instances(&mut vm, 1);
        assert!(inst.mems[0].guarded, "reservations are released");
    }
}

/// With `OXJS_WASM_GUARD_CRASH=<kind>` set, faults the way `kind` says
/// and must not survive; otherwise (a normal test run) starts itself in a
/// child process per kind and checks that the child crashed with an
/// access violation.
#[test]
fn foreign_faults_still_crash() {
    if !guard::enabled() {
        return;
    }
    if let Ok(kind) = std::env::var("OXJS_WASM_GUARD_CRASH") {
        crash(&kind);
        return;
    }
    let _l = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for kind in ["null", "reservation"] {
        let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", "wasm::tests::guard::foreign_faults_still_crash"])
            .args(["--test-threads=1", "--nocapture"])
            .env("OXJS_WASM_GUARD_CRASH", kind)
            .output()
            .expect("child runs");
        assert!(
            !out.status.success(),
            "{kind}: the child survived the fault"
        );
        #[cfg(windows)]
        assert_eq!(
            out.status.code().map(|c| c as u32),
            Some(0xC000_0005),
            "{kind}: not an access violation"
        );
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(
                out.status.signal(),
                Some(libc::SIGSEGV),
                "{kind}: not SIGSEGV"
            );
        }
    }
}

/// Faults outside compiled WebAssembly with the handler installed and a
/// guarded memory alive: a null access, and an access to the memory's
/// guard region from Rust code.
fn crash(kind: &str) {
    let mut vm = vm_with_backend();
    let (inst, _) = instances(&mut vm, 1);
    assert!(inst.mems[0].guarded);
    // Run some compiled code first (the handler has seen activations).
    let _ = run(&mut vm, &inst, 1, &[0xFFFF_FFFF]);
    let p = match kind {
        "null" => 16usize,
        _ => {
            let (base, _) = oxide_js_wasm::runtime::memory_ptr(&mut vm, &inst.mems[0]);
            base as usize + (1usize << 32) + 4096
        }
    };
    // SAFETY: deliberately faults; the process must die here.
    #[allow(unsafe_code)]
    unsafe {
        std::ptr::write_volatile(p as *mut u8, 1);
    }
    std::process::exit(0);
}
