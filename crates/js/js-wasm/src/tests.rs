//! Unit tests: decoding and validation edge cases, interpreter traps,
//! memories and tables.

use std::rc::Rc;

use oxide_js_vm::Vm;
use oxide_js_vm::vm::HostHooks;

use crate::runtime::{Exit, InstantiateError, ModuleRt, Trap, call_func, instantiate};

fn wat(s: &str) -> Vec<u8> {
    wat::parse_str(s).expect("valid wat")
}

fn valid(s: &str) -> bool {
    ModuleRt::new(&wat(s)).is_ok()
}

fn error(bytes: &[u8]) -> String {
    ModuleRt::new(bytes).expect_err("invalid").message
}

fn vm() -> Vm {
    let mut vm = Vm::new(HostHooks {
        init_realm: |vm, r| {
            oxide_js_builtins::init_realm(vm, r);
            crate::install(vm);
        },
        print: None,
    });
    let r = vm.create_realm();
    vm.realm = r;
    vm
}

/// Runs export function `name` of a module without imports.
fn run(src: &str, name: &str, args: &[u64]) -> Result<Vec<u64>, Exit> {
    let mut vm = vm();
    let m = Rc::new(ModuleRt::new(&wat(src)).expect("valid"));
    let inst = match instantiate(&mut vm, &m, Vec::new()) {
        Ok(i) => i,
        Err(InstantiateError::Exit(e)) => return Err(e),
        Err(e) => panic!("{e:?}"),
    };
    let e = m
        .module
        .exports
        .iter()
        .find(|e| e.name == name)
        .expect("export");
    let f = inst.func(&mut vm, e.index);
    let n = f.ty.param_slots().max(f.ty.result_slots()).max(1) as usize;
    let mut slots = vec![0; n];
    slots[..args.len()].copy_from_slice(args);
    call_func(&mut vm, &f, &mut slots)?;
    slots.truncate(f.ty.result_slots() as usize);
    Ok(slots)
}

fn trap_of(r: Result<Vec<u64>, Exit>) -> Option<Trap> {
    match r {
        Err(Exit::Trap(t)) => Some(t),
        _ => None,
    }
}

#[test]
fn malformed_binaries() {
    let with = |rest: &[u8]| {
        let mut b = b"\0asm\x01\0\0\0".to_vec();
        b.extend_from_slice(rest);
        b
    };
    assert_eq!(error(b"\0asm"), "unexpected end");
    assert_eq!(error(b"asm\0\x01\0\0\0"), "magic header not detected");
    assert_eq!(error(b"\0asm\x0d\0\0\0"), "unknown binary version");
    // Section out of order (memory before table) and duplicate sections.
    assert!(error(&with(&[5, 1, 0, 4, 1, 0])).contains("unexpected content"));
    assert!(error(&with(&[1, 1, 0, 1, 1, 0])).contains("unexpected content"));
    // Section sizes larger and smaller than the contents.
    assert_eq!(error(&with(&[1, 2, 0])), "length out of bounds");
    assert!(error(&with(&[1, 2, 1, 0x60, 0, 0])).starts_with("unexpected end"));
    assert_eq!(
        error(&with(&[1, 5, 1, 0x60, 0, 0, 0])),
        "section size mismatch"
    );
    // Function section without a code section.
    assert!(error(&with(&[1, 4, 1, 0x60, 0, 0, 3, 2, 1, 0])).contains("inconsistent lengths"));
    // Unknown section id, bad value type, bad UTF-8, bad mutability.
    assert_eq!(error(&with(&[14, 0])), "malformed section id");
    assert_eq!(
        error(&with(&[1, 5, 1, 0x60, 1, 0x40, 0])),
        "malformed value type"
    );
    assert_eq!(error(&with(&[0, 2, 1, 0xFF])), "malformed UTF-8 encoding");
    assert_eq!(
        error(&with(&[6, 6, 1, 0x7F, 2, 0x41, 0, 0x0B])),
        "malformed mutability"
    );
    // A function body with bytes after its final `end`.
    let m = with(&[
        1, 4, 1, 0x60, 0, 0, 3, 2, 1, 0, 10, 6, 1, 4, 0, 0x0B, 0x01, 0x0B,
    ]);
    assert!(ModuleRt::new(&m).is_err());
    // A body ending without `end`.
    let m = with(&[1, 4, 1, 0x60, 0, 0, 3, 2, 1, 0, 10, 4, 1, 2, 0, 0x01]);
    assert!(ModuleRt::new(&m).is_err());
    // A minimal module.
    assert!(ModuleRt::new(&with(&[])).is_ok());
}

#[test]
fn validation() {
    assert!(valid("(module (func (result i32) i32.const 1))"));
    assert!(!valid("(module (func (result i32) i64.const 1))"));
    assert!(!valid("(module (func (result i32)))"));
    assert!(!valid(
        "(module (func (result i32) i32.const 1 i32.const 2))"
    ));
    assert!(!valid("(module (func (local.get 0) drop))"));
    assert!(!valid("(module (func (br 1)))"));
    // The stack is polymorphic after `unreachable`.
    assert!(valid("(module (func (result i32) unreachable i32.add))"));
    assert!(valid(
        "(module (func (result f64) (block (result f64) (block (result f32) unreachable \
         (br_table 0 1 1 (i32.const 1))) drop (f64.const 0))))"
    ));
    assert!(!valid(
        "(module (func (block (result i32) (block (result i64) \
         (br_table 0 1 (i64.const 0) (i32.const 0))) drop (i32.const 0)) drop))"
    ));
    // Alignment larger than natural.
    assert!(!valid(
        "(module (memory 1) (func (drop (i32.load align=8 (i32.const 0)))))"
    ));
    assert!(valid(
        "(module (memory 1) (func (drop (i64.load align=8 (i32.const 0)))))"
    ));
    // Memory instructions need a memory.
    assert!(!valid("(module (func (drop (i32.load (i32.const 0)))))"));
    // Immutable globals cannot be set.
    assert!(!valid(
        "(module (global i32 (i32.const 0)) (func (global.set 0 (i32.const 1))))"
    ));
    // Constant expressions.
    assert!(!valid(
        "(module (global i32 (i32.add (i32.const 1) (i64.const 2))))"
    ));
    assert!(valid(
        "(module (global i32 (i32.add (i32.const 1) (i32.const 2))))"
    ));
    assert!(!valid(
        "(module (global (mut i32) (i32.const 0)) (global i32 (global.get 0)))"
    ));
    // ref.func needs a declaration.
    assert!(!valid("(module (func $f) (func (drop (ref.func $f))))"));
    assert!(valid(
        "(module (func $f) (elem declare func $f) (func (drop (ref.func $f))))"
    ));
    // Untyped select of references.
    assert!(!valid(
        "(module (func (param externref) (drop (select (local.get 0) (local.get 0) (i32.const 1)))))"
    ));
    assert!(valid(
        "(module (func (param externref) \
         (drop (select (result externref) (local.get 0) (local.get 0) (i32.const 1)))))"
    ));
    // Exports and the start function.
    assert!(!valid(
        "(module (func (export \"a\")) (func (export \"a\")))"
    ));
    assert!(!valid("(module (func $s (param i32)) (start $s))"));
    // Memory limits.
    assert!(!valid("(module (memory 2 1))"));
    assert!(!valid("(module (memory 65537))"));
    // Multi-value blocks and `if` with parameters.
    assert!(valid(
        "(module (func (result i32 i64) (block (result i32 i64) (i32.const 1) (i64.const 2))))"
    ));
    assert!(valid(
        "(module (func (param i32) (result i32) (local.get 0) \
         (if (param i32) (result i32) (i32.const 1) (then) (else drop (i32.const 2)))))"
    ));
}

#[test]
fn numeric_semantics_and_traps() {
    let m = r#"(module
      (func (export "divs") (param i32 i32) (result i32) (i32.div_s (local.get 0) (local.get 1)))
      (func (export "rems") (param i32 i32) (result i32) (i32.rem_s (local.get 0) (local.get 1)))
      (func (export "trunc") (param f32) (result i32) (i32.trunc_f32_u (local.get 0)))
      (func (export "sat") (param f64) (result i64) (i64.trunc_sat_f64_s (local.get 0)))
      (func (export "min") (param f32 f32) (result f32) (f32.min (local.get 0) (local.get 1)))
      (func (export "nearest") (param f64) (result f64) (f64.nearest (local.get 0)))
      (func (export "ext") (param i32) (result i32) (i32.extend8_s (local.get 0)))
      (func (export "unr") unreachable))"#;
    let min = i32::MIN as u32 as u64;
    let m1 = (-1i32) as u32 as u64;
    assert_eq!(
        trap_of(run(m, "divs", &[min, m1])),
        Some(Trap::IntegerOverflow)
    );
    assert_eq!(trap_of(run(m, "divs", &[1, 0])), Some(Trap::DivideByZero));
    assert_eq!(run(m, "rems", &[min, m1]).unwrap(), [0]);
    let f = |x: f32| u64::from(x.to_bits());
    assert_eq!(
        trap_of(run(m, "trunc", &[f(-1.0)])),
        Some(Trap::IntegerOverflow)
    );
    assert_eq!(
        trap_of(run(m, "trunc", &[f(f32::NAN)])),
        Some(Trap::InvalidConversion)
    );
    assert_eq!(run(m, "trunc", &[f(-0.9)]).unwrap(), [0]);
    assert_eq!(
        run(m, "sat", &[1e30f64.to_bits()]).unwrap(),
        [i64::MAX as u64]
    );
    assert_eq!(run(m, "sat", &[f64::NAN.to_bits()]).unwrap(), [0]);
    let r = run(m, "min", &[f(0.0), f(-0.0)]).unwrap();
    assert_eq!(r[0] as u32, (-0.0f32).to_bits());
    let r = run(m, "min", &[f(f32::NAN), 0]).unwrap();
    assert!(f32::from_bits(r[0] as u32).is_nan());
    assert_eq!(
        run(m, "nearest", &[2.5f64.to_bits()]).unwrap(),
        [2.0f64.to_bits()]
    );
    assert_eq!(run(m, "ext", &[0x80]).unwrap()[0] as u32, 0xFFFF_FF80);
    assert_eq!(trap_of(run(m, "unr", &[])), Some(Trap::Unreachable));
}

#[test]
fn memory_and_tables() {
    let m = r#"(module
      (memory 1 3)
      (table 2 funcref)
      (func $f (result i32) i32.const 7)
      (elem (i32.const 1) $f)
      (data "\01\02\03")
      (func (export "grow") (param i32) (result i32) (memory.grow (local.get 0)))
      (func (export "load") (param i32) (result i32) (i32.load8_u (local.get 0)))
      (func (export "init_oob") (memory.init 0 (i32.const 65535) (i32.const 0) (i32.const 3)))
      (func (export "fill") (memory.fill (i32.const 0) (i32.const 9) (i32.const 65537)))
      (func (export "copy") (result i32)
        (memory.init 0 (i32.const 0) (i32.const 0) (i32.const 3))
        (memory.copy (i32.const 1) (i32.const 0) (i32.const 3))
        (i32.load8_u (i32.const 3)))
      (func (export "call") (param i32) (result i32) (call_indirect (result i32) (local.get 0)))
      (func $deep (export "deep") (param i32) (result i32)
        (if (result i32) (local.get 0)
          (then (i32.add (i32.const 1) (call $deep (i32.sub (local.get 0) (i32.const 1)))))
          (else (i32.const 0)))))"#;
    assert_eq!(run(m, "grow", &[1]).unwrap(), [1]);
    assert_eq!(run(m, "grow", &[5]).unwrap()[0] as u32, u32::MAX);
    assert_eq!(
        trap_of(run(m, "load", &[65536])),
        Some(Trap::MemoryOutOfBounds)
    );
    assert_eq!(
        trap_of(run(m, "init_oob", &[])),
        Some(Trap::MemoryOutOfBounds)
    );
    assert_eq!(trap_of(run(m, "fill", &[])), Some(Trap::MemoryOutOfBounds));
    assert_eq!(run(m, "copy", &[]).unwrap(), [3]);
    assert_eq!(run(m, "call", &[1]).unwrap(), [7]);
    assert_eq!(
        trap_of(run(m, "call", &[0])),
        Some(Trap::UninitializedElement)
    );
    assert_eq!(trap_of(run(m, "call", &[2])), Some(Trap::UndefinedElement));
    assert_eq!(run(m, "deep", &[1000]).unwrap(), [1000]);
    assert_eq!(
        trap_of(run(m, "deep", &[10_000_000])),
        Some(Trap::StackExhausted)
    );
}

#[test]
fn instantiation_traps() {
    let mut vm = vm();
    let m = Rc::new(
        ModuleRt::new(&wat(r#"(module (memory 1) (data (i32.const 65535) "ab"))"#)).expect("valid"),
    );
    assert!(matches!(
        instantiate(&mut vm, &m, Vec::new()),
        Err(InstantiateError::Exit(Exit::Trap(Trap::MemoryOutOfBounds)))
    ));
    let m =
        Rc::new(ModuleRt::new(&wat("(module (func $s unreachable) (start $s))")).expect("valid"));
    assert!(matches!(
        instantiate(&mut vm, &m, Vec::new()),
        Err(InstantiateError::Exit(Exit::Trap(Trap::Unreachable)))
    ));
}

#[test]
fn local_get_folding_respects_writes() {
    // `local.get 0` is folded into its consumer; a later write to the local
    // before the consumer runs must not change the operand.
    let m = r#"(module (func (export "f") (param i32) (result i32)
      (local.get 0)
      (local.set 0 (i32.const 100))
      (local.get 0)
      i32.sub)
      (func (export "tee") (param i32) (result i32) (local $x i32)
      (i32.add (local.tee $x (i32.mul (local.get 0) (i32.const 2))) (local.get $x)))
      (func (export "loop") (param i32) (result i32) (local $acc i32)
        (local.get 0)
        (block $b (loop $l
          (br_if $b (i32.eqz (local.get 0)))
          (local.set $acc (i32.add (local.get $acc) (local.get 0)))
          (local.set 0 (i32.sub (local.get 0) (i32.const 1)))
          (br $l)))
        (local.get $acc) i32.add))"#;
    assert_eq!(run(m, "f", &[5]).unwrap()[0] as u32, (5i32 - 100) as u32);
    assert_eq!(run(m, "tee", &[3]).unwrap(), [12]);
    assert_eq!(run(m, "loop", &[4]).unwrap(), [4 + 10]);
}
