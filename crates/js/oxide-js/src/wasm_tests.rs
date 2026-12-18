//! Tests of WebAssembly through the JS API, with the interpreter and with
//! the compiled tier.

use crate::*;

/// Runtimes for every available tier: interpreter, then compiled.
fn tiers() -> Vec<(&'static str, Runtime)> {
    let mut out = Vec::new();
    let mut rt = Runtime::builder().jit(false).build();
    rt.set_wasm_compiled(false);
    out.push(("interp", rt));
    let mut rt = Runtime::builder().jit(true).build();
    if rt.set_wasm_compiled(true) {
        out.push(("jit", rt));
    }
    out
}

/// A JS expression creating a `Uint8Array` of the module `wat`.
fn bytes(wat: &str) -> String {
    let b = wat::parse_str(wat).expect("valid wat");
    let list: Vec<String> = b.iter().map(u8::to_string).collect();
    format!("new Uint8Array([{}])", list.join(","))
}

/// Runs `js` (with `BYTES` bound to the module) in every tier; the script
/// returns `"ok"` or a description of the first failed check.
fn check(wat: &str, js: &str) {
    for (tier, mut rt) in tiers() {
        let src = format!(
            "(function () {{ const BYTES = {}; const fails = [];\n\
             function ok(c, what) {{ if (!c) fails.push(what); }}\n\
             function throws(f, ctor, what) {{ try {{ f(); fails.push(what + ': no exception'); }}\n\
             catch (e) {{ if (!(e instanceof ctor)) fails.push(what + ': ' + e); }} }}\n\
             {js}\n return fails.length ? fails.join('; ') : 'ok'; }})()",
            bytes(wat)
        );
        let r = rt.eval(&src);
        match r {
            Ok(v) => assert_eq!(
                v.as_string().map(|s| s.to_string()).as_deref(),
                Some("ok"),
                "tier {tier}"
            ),
            Err(e) => panic!("tier {tier}: {e}"),
        }
    }
}

const MODULE: &str = r#"(module
  (import "env" "cb" (func $cb (param i32) (result i32)))
  (import "env" "big" (func $big (param i64) (result i64)))
  (memory (export "mem") 1 10)
  (global $g (export "g") (mut i32) (i32.const 7))
  (table (export "tab") 2 funcref)
  (elem (i32.const 0) $add $callcb)
  (func $add (export "add") (param i32 i32) (result i32) local.get 0 local.get 1 i32.add)
  (func $callcb (export "callcb") (param i32) (result i32)
    local.get 0 call $cb i32.const 1 i32.add)
  (func (export "big") (param i64) (result i64) local.get 0 call $big)
  (func (export "pair") (result i32 i64) i32.const 1 i64.const 2)
  (func (export "store") (param i32 i32) local.get 0 local.get 1 i32.store)
  (func (export "load") (param i32) (result i32) local.get 0 i32.load)
  (func (export "grow") (param i32) (result i32) local.get 0 memory.grow)
  (func (export "size") (result i32) memory.size)
  (func (export "div") (param i32 i32) (result i32) local.get 0 local.get 1 i32.div_s)
  (func $rec (export "rec") (param i32) (result i32) local.get 0 call $rec)
  (func (export "spin") (loop br 0))
  (func (export "indirect") (param i32 i32 i32) (result i32)
    local.get 1 local.get 2 local.get 0 call_indirect (param i32 i32) (result i32))
  (func (export "getg") (result i32) global.get $g)
  (func (export "setg") (param i32) local.get 0 global.set $g)
  (func (export "f2i") (param f64) (result i32) local.get 0 i32.trunc_f64_s)
  (func (export "fib") (param i32) (result i32)
    (local $a i32) (local $b i32) (local $t i32)
    (local.set $b (i32.const 1))
    (block $done (loop $l
      (br_if $done (i32.eqz (local.get 0)))
      (local.set $t (i32.add (local.get $a) (local.get $b)))
      (local.set $a (local.get $b))
      (local.set $b (local.get $t))
      (local.set 0 (i32.sub (local.get 0) (i32.const 1)))
      (br $l)))
    local.get $a)
  (data (i32.const 16) "hi")
  (@custom "meta" "abc")
)"#;

const IMPORTS: &str = "const imports = { env: { cb: x => x * 2, big: x => x + 1n } };";

#[test]
fn module_api() {
    check(
        MODULE,
        &format!(
            "{IMPORTS}
            ok(WebAssembly.validate(BYTES), 'validate');
            ok(!WebAssembly.validate(new Uint8Array([0, 97, 115, 109, 2, 0, 0, 0])), 'validate bad');
            // wasm-feature-detect's relaxed SIMD probe (i8x16.relaxed_swizzle).
            ok(WebAssembly.validate(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0, 1, 5, 1, 96, 0, 1, 123, 3, 2, 1, 0, 10, 15, 1, 13, 0, 65, 1, 253, 15, 65, 2, 253, 15, 253, 128, 2, 11])), 'validate relaxed SIMD');
            throws(() => new WebAssembly.Module(new Uint8Array([1, 2, 3])), WebAssembly.CompileError, 'compile error');
            throws(() => WebAssembly.Module(BYTES), TypeError, 'Module without new');
            const m = new WebAssembly.Module(BYTES);
            ok(String(m) === '[object WebAssembly.Module]', 'toStringTag');
            const ex = WebAssembly.Module.exports(m);
            ok(ex.length === 19 && ex[0].name === 'mem' && ex[0].kind === 'memory', 'exports');
            ok(ex.some(e => e.name === 'add' && e.kind === 'function'), 'exports function');
            const im = WebAssembly.Module.imports(m);
            ok(im.length === 2 && im[0].module === 'env' && im[0].name === 'cb' && im[0].kind === 'function', 'imports');
            const cs = WebAssembly.Module.customSections(m, 'meta');
            ok(cs.length === 1 && cs[0].byteLength === 3 && new Uint8Array(cs[0])[0] === 97, 'custom sections');
            throws(() => new WebAssembly.Instance(m), TypeError, 'missing imports');
            throws(() => new WebAssembly.Instance(m, {{ env: {{ cb: 1, big: 2 }} }}), WebAssembly.LinkError, 'link error');
            const i = new WebAssembly.Instance(m, imports);
            const e = i.exports;
            ok(Object.isFrozen(e) && Object.getPrototypeOf(e) === null, 'exports object');
            ok(e.add.name === '2' && e.add.length === 2, 'function name and length');
            ok(e.add === i.exports.add, 'function identity');
            ok(WebAssembly.RuntimeError.prototype.__proto__ === Error.prototype, 'error prototype');"
        ),
    );
}

#[test]
fn calls_and_values() {
    check(
        MODULE,
        &format!(
            "{IMPORTS}
            const e = new WebAssembly.Instance(new WebAssembly.Module(BYTES), imports).exports;
            ok(e.add(2, 3) === 5, 'add');
            ok(e.add(0x7fffffff, 1) === -0x80000000, 'wrapping');
            ok(e.add('4', {{ valueOf() {{ return 5; }} }}) === 9, 'ToInt32');
            ok(e.callcb(10) === 21, 'JS import');
            ok(e.big(5n) === 6n, 'BigInt');
            throws(() => e.big(5), TypeError, 'i64 from a Number');
            const p = e.pair();
            ok(Array.isArray(p) && p[0] === 1 && p[1] === 2n, 'multi-value');
            ok(e.fib(30) === 832040, 'loop');
            ok(e.f2i(-3.9) === -3, 'trunc');
            ok(e.indirect(0, 2, 3) === 5, 'call_indirect');
            throws(() => e.indirect(1, 2, 3), WebAssembly.RuntimeError, 'signature mismatch');
            throws(() => e.indirect(5, 2, 3), WebAssembly.RuntimeError, 'undefined element');
            throws(() => e.div(1, 0), WebAssembly.RuntimeError, 'divide by zero');
            throws(() => e.f2i(NaN), WebAssembly.RuntimeError, 'invalid conversion');
            throws(() => e.rec(0), RangeError, 'stack overflow');
            try {{ e.div(1, 0); }} catch (x) {{ ok(/divide by zero/.test(x.message), 'trap message'); }}
            // Errors thrown by imports propagate unchanged.
            const e2 = new WebAssembly.Instance(new WebAssembly.Module(BYTES),
              {{ env: {{ cb: () => {{ throw new SyntaxError('x'); }}, big: x => x }} }}).exports;
            throws(() => e2.callcb(1), SyntaxError, 'import exception');
            // Exported functions as imports keep their identity.
            const e3 = new WebAssembly.Instance(new WebAssembly.Module(BYTES),
              {{ env: {{ cb: e.callcb, big: x => x }} }}).exports;
            ok(e3.callcb(3) === 8, 'exported function as import');
            ok(e3.tab.get(0) !== e.add, 'distinct instances');"
        ),
    );
}

/// Functions compiled lazily (the compiled tier's default): exports called
/// right after instantiation, from JS imports while compiled frames are
/// suspended below them, and through `Table.prototype.get`.
#[test]
fn lazily_compiled_functions_from_js() {
    check(
        r#"(module
  (import "env" "cb" (func $cb (param i32) (result i32)))
  (table (export "tab") 2 funcref)
  (elem (i32.const 0) $fib $viajs)
  (func $fib (export "fib") (param i32) (result i32)
    (if (result i32) (i32.lt_u (local.get 0) (i32.const 2))
      (then (local.get 0))
      (else (i32.add (call $fib (i32.sub (local.get 0) (i32.const 1)))
                     (call $fib (i32.sub (local.get 0) (i32.const 2)))))))
  (func $viajs (export "viajs") (param i32) (result i32)
    (i32.add (call $cb (local.get 0)) (i32.const 1)))
  (func (export "late") (param i32) (result i32) (i32.mul (local.get 0) (i32.const 10)))
  (func (export "boom") (param i32) (result i32) unreachable))"#,
        "let inst;
        const imports = { env: { cb: x => inst.exports.late(x) + inst.exports.tab.get(0)(10) } };
        inst = new WebAssembly.Instance(new WebAssembly.Module(BYTES), imports);
        ok(inst.exports.viajs(3) === 30 + 55 + 1, 'export calling JS calling uncompiled exports');
        ok(inst.exports.tab.get(1)(2) === 20 + 55 + 1, 'through the table');
        ok(inst.exports.fib(20) === 6765, 'recursion');
        throws(() => inst.exports.boom(1), WebAssembly.RuntimeError, 'trap on first call');
        throws(() => inst.exports.boom(1), WebAssembly.RuntimeError, 'trap again');
        const other = new WebAssembly.Instance(new WebAssembly.Module(BYTES), imports).exports;
        ok(other.fib(10) === 55, 'second instance');",
    );
}

#[test]
fn memory_buffer_aliasing_and_grow() {
    check(
        MODULE,
        &format!(
            "{IMPORTS}
            const e = new WebAssembly.Instance(new WebAssembly.Module(BYTES), imports).exports;
            const mem = e.mem;
            ok(mem instanceof WebAssembly.Memory, 'memory export');
            const b0 = mem.buffer;
            ok(b0 === mem.buffer && b0.byteLength === 65536, 'buffer');
            ok(new Uint8Array(b0)[16] === 104 && new Uint8Array(b0)[17] === 105, 'data segment');
            e.store(32, 0x12345678);
            ok(new Uint32Array(b0)[8] === 0x12345678, 'wasm writes visible to JS');
            new Uint8Array(b0)[100] = 7;
            ok(e.load(100) === 7, 'JS writes visible to wasm');
            throws(() => b0.transfer(), TypeError, 'memory buffers are not detachable');
            ok(e.grow(1) === 1 && e.size() === 2, 'memory.grow');
            ok(b0.byteLength === 0, 'old buffer detached');
            const b1 = mem.buffer;
            ok(b1 !== b0 && b1.byteLength === 131072, 'new buffer');
            ok(new Uint8Array(b1)[100] === 7, 'contents kept');
            ok(mem.grow(0) === 2 && b1.byteLength === 0, 'JS grow(0) refreshes the buffer');
            ok(e.grow(100) === -1, 'grow past maximum');
            throws(() => mem.grow(100), RangeError, 'JS grow past maximum');
            throws(() => e.load(65536 * 2 - 2), WebAssembly.RuntimeError, 'out of bounds');
            const m2 = new WebAssembly.Memory({{ initial: 1, maximum: 2 }});
            ok(m2.buffer.byteLength === 65536, 'Memory constructor');
            throws(() => new WebAssembly.Memory({{ initial: 3, maximum: 2 }}), RangeError, 'initial > maximum');
            throws(() => new WebAssembly.Memory({{}}), TypeError, 'initial required');"
        ),
    );
}

#[test]
fn tables_and_globals() {
    check(
        MODULE,
        &format!(
            "{IMPORTS}
            const e = new WebAssembly.Instance(new WebAssembly.Module(BYTES), imports).exports;
            const t = e.tab;
            ok(t.length === 2 && t.get(0) === e.add && t.get(1) === e.callcb, 'table elements');
            ok(t.grow(1) === 2 && t.length === 3 && t.get(2) === null, 'table.grow');
            t.set(2, e.add);
            ok(e.indirect(2, 4, 5) === 9, 'set from JS');
            throws(() => t.set(0, () => 1), TypeError, 'plain functions are not funcrefs');
            throws(() => t.get(10), RangeError, 'get out of range');
            const g = e.g;
            ok(g.value === 7 && g.valueOf() === 7, 'global value');
            e.setg(9);
            ok(g.value === 9, 'wasm writes global');
            g.value = 11;
            ok(e.getg() === 11, 'JS writes global');
            const c = new WebAssembly.Global({{ value: 'i64' }}, 5n);
            ok(c.value === 5n, 'i64 global');
            throws(() => {{ c.value = 1n; }}, TypeError, 'immutable global');
            const x = new WebAssembly.Table({{ element: 'externref', initial: 2 }});
            ok(x.get(0) === undefined, 'externref default');
            x.set(1, 'str');
            ok(x.get(1) === 'str', 'externref table');"
        ),
    );
}

#[test]
fn memory64_and_table64() {
    check(
        r#"(module
          (memory (export "mem") i64 1 4)
          (table (export "tab") i64 2 funcref)
          (func $f (export "f") (result i32) i32.const 42)
          (elem (table 0) (i64.const 1) func $f)
          (func (export "store") (param i64 i32) local.get 0 local.get 1 i32.store)
          (func (export "load") (param i64) (result i32) local.get 0 i32.load offset=4)
          (func (export "size") (result i64) memory.size)
          (func (export "grow") (param i64) (result i64) local.get 0 memory.grow)
          (func (export "fill") (param i64 i32 i64)
            local.get 0 local.get 1 local.get 2 memory.fill)
          (func (export "call") (param i64) (result i32)
            local.get 0 call_indirect (result i32))
        )"#,
        "const e = new WebAssembly.Instance(new WebAssembly.Module(BYTES)).exports;
        e.store(8n, 0x01020304);
        ok(e.load(4n) === 0x01020304, 'i64 addresses');
        throws(() => e.load(65532n), WebAssembly.RuntimeError, 'bounds');
        throws(() => e.load(-1n), WebAssembly.RuntimeError, 'huge address');
        ok(e.size() === 1n, 'memory.size');
        ok(e.grow(1n) === 1n && e.size() === 2n, 'memory.grow');
        ok(e.grow(10n) === -1n, 'memory.grow failure');
        ok(e.mem.grow(1n) === 2n, 'Memory.prototype.grow with a BigInt');
        throws(() => e.mem.grow(1), TypeError, 'Number delta');
        e.fill(100n, 7, 4n);
        ok(new Uint8Array(e.mem.buffer)[103] === 7, 'memory.fill');
        throws(() => e.fill(-2n, 7, 4n), WebAssembly.RuntimeError, 'memory.fill bounds');
        ok(e.call(1n) === 42, 'call_indirect');
        throws(() => e.call(1n << 40n), WebAssembly.RuntimeError, 'index past the table');
        ok(e.tab.length === 2n && e.tab.get(1n) === e.f, 'Table with i64 indices');
        ok(e.tab.grow(1n) === 2n && e.tab.length === 3n, 'Table.prototype.grow');
        const m = new WebAssembly.Memory({ address: 'i64', initial: 1n, maximum: 2n });
        ok(m.buffer.byteLength === 65536 && m.grow(1n) === 1n, 'Memory constructor');
        throws(() => new WebAssembly.Memory({ address: 'i64', initial: 1 }), TypeError,
          'Number initial');
        throws(() => new WebAssembly.Memory({ address: 'i65', initial: 1 }), TypeError,
          'bad address type');
        const t = new WebAssembly.Table({ address: 'i64', element: 'anyfunc', initial: 1n });
        ok(t.length === 1n, 'Table constructor');
        const imp = new WebAssembly.Module(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0,
          2, 8, 1, 1, 109, 1, 109, 2, 4, 1]));
        throws(() => new WebAssembly.Instance(imp, { m: { m: new WebAssembly.Memory({ initial: 1 }) } }),
          WebAssembly.LinkError, 'address types must match');
        new WebAssembly.Instance(imp, { m: { m } });",
    );
}

#[test]
fn tail_calls() {
    check(
        r#"(module
          (import "env" "id" (func $id (param i64) (result i64)))
          (type $t (func (param i64 i64) (result i64)))
          (table 3 funcref)
          (elem (i32.const 0) $sum_ind $even $odd)
          (func $sum (export "sum") (param i64 i64) (result i64)
            (if (result i64) (i64.eqz (local.get 0))
              (then (local.get 1))
              (else (return_call $sum (i64.sub (local.get 0) (i64.const 1))
                                      (i64.add (local.get 1) (local.get 0))))))
          (func $sum_ind (export "sum_ind") (param i64 i64) (result i64)
            (if (result i64) (i64.eqz (local.get 0))
              (then (local.get 1))
              (else (return_call_indirect (type $t)
                      (i64.sub (local.get 0) (i64.const 1))
                      (i64.add (local.get 1) (local.get 0))
                      (i32.const 0)))))
          (func $even (param i64 i64) (result i64)
            (if (result i64) (i64.eqz (local.get 0))
              (then (i64.const 1))
              (else (return_call_indirect (type $t)
                      (i64.sub (local.get 0) (i64.const 1)) (local.get 1) (i32.const 2)))))
          (func $odd (param i64 i64) (result i64)
            (if (result i64) (i64.eqz (local.get 0))
              (then (i64.const 0))
              (else (return_call_indirect (type $t)
                      (i64.sub (local.get 0) (i64.const 1)) (local.get 1) (i32.const 1)))))
          (func (export "even") (param i64) (result i64)
            (return_call $even (local.get 0) (i64.const 0)))
          (func (export "via_import") (param i64) (result i64)
            (return_call $id (local.get 0)))
          (func (export "bad") (result i64)
            (return_call_indirect (type $t) (i64.const 0) (i64.const 0) (i32.const 7)))
        )"#,
        "const e = new WebAssembly.Instance(new WebAssembly.Module(BYTES),
            { env: { id: x => x * 2n } }).exports;
        ok(e.sum(1000000n, 0n) === 500000500000n, 'return_call loop');
        ok(e.sum_ind(1000000n, 0n) === 500000500000n, 'return_call_indirect loop');
        ok(e.even(1000001n) === 0n && e.even(1000000n) === 1n, 'mutual recursion');
        ok(e.via_import(21n) === 42n, 'tail call of an import');
        throws(() => e.bad(), WebAssembly.RuntimeError, 'undefined element');",
    );
}

#[test]
fn exceptions() {
    check(
        r#"(module
          (import "env" "f" (func $f (param i32)))
          (import "env" "t" (tag $imp (param i32)))
          (import "env" "jstag" (tag $js (param externref)))
          (tag $e (export "e") (param i32 i64))
          (tag $e0)
          (func (export "throw") (param i32) (throw $e (local.get 0) (i64.const 7)))
          (func (export "throw_imp") (param i32) (throw $imp (local.get 0)))
          (func (export "throw_js") (param externref) (throw $js (local.get 0)))
          (func (export "catch_imp") (param i32) (result i32)
            (block $h (result i32)
              (try_table (catch $imp $h) (call $f (local.get 0)))
              (i32.const -1)))
          (func (export "catch_js") (param i32) (result externref)
            (block $h (result externref)
              (try_table (catch $js $h) (call $f (local.get 0)))
              (ref.null extern)))
          (func (export "rethrow_all") (param i32) (result i32)
            (block $h (result exnref)
              (try_table (catch_all_ref $h) (call $f (local.get 0)))
              (return (i32.const 1)))
            (throw_ref))
          (func (export "catch_all") (param i32) (result i32)
            (block $h
              (try_table (catch_all $h) (call $f (local.get 0)))
              (return (i32.const 1)))
            (i32.const 2))
          (func (export "legacy") (param i32) (result i32)
            try (result i32)
              local.get 0 call $f i32.const 0
            catch $imp
              i32.const 100 i32.add
            catch_all
              i32.const 5
            end)
          (func (export "legacy_rethrow") (param i32)
            try
              local.get 0 call $f
            catch_all
              rethrow 0
            end)
          (func (export "legacy_delegate") (param i32) (result i32)
            try (result i32)
              try
                local.get 0 call $f
              delegate 0
              i32.const 0
            catch $imp
            end)
          (func $deep (param i32)
            (if (local.get 0)
              (then (call $deep (i32.sub (local.get 0) (i32.const 1))))
              (else (throw $e0))))
          (func (export "deep") (result i32)
            (block $h (try_table (catch $e0 $h) (call $deep (i32.const 50))) (return (i32.const 0)))
            (i32.const 1))
        )"#,
        "const t = new WebAssembly.Tag({ parameters: ['i32'] });
        let thrown;
        const env = { t, jstag: WebAssembly.JSTag, f: x => {
          if (x === 1) throw new WebAssembly.Exception(t, [41]);
          if (x === 2) throw thrown;
          if (x === 3) throw 'str';
        } };
        const e = new WebAssembly.Instance(new WebAssembly.Module(BYTES), { env }).exports;
        ok(e.e instanceof WebAssembly.Tag, 'tag export');
        try { e.throw(5); fails.push('no exception'); } catch (x) {
          ok(x instanceof WebAssembly.Exception, 'Exception thrown');
          ok(x.is(e.e) && !x.is(t), 'is');
          ok(x.getArg(e.e, 0) === 5 && x.getArg(e.e, 1) === 7n, 'getArg');
        }
        try { e.throw_imp(3); } catch (x) { ok(x.is(t) && x.getArg(t, 0) === 3, 'imported tag'); }
        ok(e.catch_imp(1) === 41, 'catch an exception from JS');
        ok(e.catch_imp(0) === -1, 'no exception');
        thrown = new Error('x');
        ok(e.catch_js(2) === thrown, 'JSTag catches JS values');
        try { e.throw_js(thrown); } catch (x) { ok(x === thrown, 'throw with JSTag'); }
        try { e.rethrow_all(2); } catch (x) { ok(x === thrown, 'throw_ref keeps the JS value'); }
        try { e.rethrow_all(3); } catch (x) { ok(x === 'str', 'throw_ref of a primitive'); }
        try { e.rethrow_all(1); } catch (x) { ok(x.is(t), 'throw_ref of an Exception'); }
        ok(e.catch_all(3) === 2 && e.catch_all(0) === 1, 'catch_all');
        ok(e.legacy(1) === 141 && e.legacy(3) === 5 && e.legacy(0) === 0, 'legacy try/catch');
        try { e.legacy_rethrow(2); } catch (x) { ok(x === thrown, 'legacy rethrow'); }
        ok(e.legacy_delegate(1) === 41, 'legacy delegate');
        ok(e.deep() === 1, 'unwinding frames');
        const x = new WebAssembly.Exception(t, [1]);
        throws(() => x.getArg(t, 1), RangeError, 'getArg range');
        throws(() => new WebAssembly.Exception(WebAssembly.JSTag, [1]), TypeError, 'JSTag');
        throws(() => new WebAssembly.Exception(t, []), TypeError, 'payload length');
        ok(t.type().parameters[0] === 'i32', 'Tag.type');
        ok(WebAssembly.Module.exports(new WebAssembly.Module(BYTES))
          .some(d => d.kind === 'tag'), 'export descriptor');",
    );
}

#[test]
fn promises() {
    for (tier, mut rt) in tiers() {
        let src = format!(
            "var result = 'pending'; const BYTES = {};
             WebAssembly.instantiate(BYTES, {{ env: {{ cb: x => x, big: x => x }} }})
               .then(r => r.instance.exports.add(1, 2) === 3 && r.module instanceof WebAssembly.Module
                 ? WebAssembly.instantiate(r.module, {{ env: {{ cb: x => x, big: x => x }} }}) : null)
               .then(i => {{ result = i instanceof WebAssembly.Instance ? 'ok' : 'bad'; }},
                     err => {{ result = String(err); }});
             WebAssembly.compile(new Uint8Array([1])).catch(e => {{
               if (!(e instanceof WebAssembly.CompileError)) result = 'bad compile rejection'; }});",
            bytes(MODULE)
        );
        rt.eval(&src).unwrap();
        rt.run_jobs().unwrap();
        let r = rt.eval("result").unwrap();
        assert_eq!(
            r.as_string().map(|s| s.to_string()).as_deref(),
            Some("ok"),
            "tier {tier}"
        );
    }
}

#[test]
fn infinite_loops_are_interruptible() {
    for (tier, mut rt) in tiers() {
        rt.eval(&format!(
            "var e = new WebAssembly.Instance(new WebAssembly.Module({}), \
             {{ env: {{ cb: x => x, big: x => x }} }}).exports;",
            bytes(MODULE)
        ))
        .unwrap();
        rt.set_step_limit(Some(1_000_000));
        let r = rt.eval("e.spin()");
        assert!(matches!(r, Err(JsError::Halted(_))), "tier {tier}: {r:?}");
        rt.set_step_limit(None);
        let flag = rt.interrupt_handle();
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
        let r = rt.eval("e.spin()");
        assert!(matches!(r, Err(JsError::Halted(_))), "tier {tier}: {r:?}");
        flag.store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(rt.eval("e.add(1, 1)").unwrap().as_number(), Some(2.0));
    }
}

const REFS: &str = r#"(module
  (import "env" "make" (func $make (result externref)))
  (import "env" "touch" (func $touch (param externref) (result externref)))
  (table $t 4 externref)
  (global $keep (mut externref) (ref.null extern))
  (func (export "run") (param externref) (result externref)
    (local $a externref)
    (local.set $a (call $make))
    (table.set $t (i32.const 0) (call $make))
    (global.set $keep (call $make))
    (drop (call $touch (local.get 0)))
    (drop (call $touch (call $make)))
    (call $touch (local.get $a)))
  (func (export "get") (result externref) (table.get $t (i32.const 0)))
  (func (export "kept") (result externref) (global.get $keep))
  (func (export "id") (param externref) (result externref) local.get 0)
)"#;

#[test]
fn references_survive_gc_during_calls() {
    for (tier, mut rt) in tiers() {
        rt.set_gc_stress(true);
        let r = rt.eval(&format!(
            "(function () {{
               let n = 0;
               const make = () => ({{ n: n++, arr: new Array(50).fill(n) }});
               const touch = x => {{ for (let i = 0; i < 200; i++) new Array(8); return x; }};
               const e = new WebAssembly.Instance(new WebAssembly.Module({}),
                 {{ env: {{ make, touch }} }}).exports;
               const arg = {{ tag: 'arg' }};
               const r = e.run(arg);
               if (r.n !== 0 || r.arr.length !== 50) return 'local';
               for (let i = 0; i < 1000; i++) new Array(8);
               if (e.get().n !== 1 || e.get().arr[0] !== 2) return 'table';
               if (e.kept().n !== 2) return 'global';
               if (e.id(arg) !== arg || e.id(42) !== 42 || e.id('s') !== 's' || e.id(null) !== null
                   || e.id(undefined) !== undefined) return 'identity';
               return 'ok';
             }})()",
            bytes(REFS)
        ));
        match r {
            Ok(v) => assert_eq!(
                v.as_string().map(|s| s.to_string()).as_deref(),
                Some("ok"),
                "tier {tier}"
            ),
            Err(e) => panic!("tier {tier}: {e}"),
        }
    }
}

#[test]
fn shared_memory_and_globals_between_instances() {
    let provider = r#"(module
      (memory (export "mem") 1)
      (global (export "g") (mut i32) (i32.const 1))
      (func (export "inc") (global.set 0 (i32.add (global.get 0) (i32.const 1))))
      (func (export "put") (param i32 i32) local.get 0 local.get 1 i32.store8))"#;
    let user = r#"(module
      (import "p" "mem" (memory 1))
      (import "p" "g" (global (mut i32)))
      (import "p" "put" (func $put (param i32 i32)))
      (func (export "get") (param i32) (result i32) local.get 0 i32.load8_u)
      (func (export "putget") (param i32 i32) (result i32)
        local.get 0 local.get 1 call $put local.get 0 i32.load8_u)
      (func (export "grow") (result i32) i32.const 1 memory.grow)
      (func (export "g") (result i32) global.get 0))"#;
    for (tier, mut rt) in tiers() {
        let r = rt.eval(&format!(
            "(function () {{
               const p = new WebAssembly.Instance(new WebAssembly.Module({})).exports;
               const u = new WebAssembly.Instance(new WebAssembly.Module({}), {{ p }}).exports;
               if (u.putget(5, 77) !== 77) return 'shared memory';
               p.inc();
               if (u.g() !== 2) return 'shared global';
               const old = p.mem.buffer;
               if (u.grow() !== 1 || old.byteLength !== 0 || p.mem.buffer.byteLength !== 131072) return 'grow';
               p.put(70000, 9);
               if (u.get(70000) !== 9) return 'after grow';
               return 'ok';
             }})()",
            bytes(provider),
            bytes(user)
        ));
        match r {
            Ok(v) => assert_eq!(
                v.as_string().map(|s| s.to_string()).as_deref(),
                Some("ok"),
                "tier {tier}"
            ),
            Err(e) => panic!("tier {tier}: {e}"),
        }
    }
}

#[test]
fn compiled_tier_follows_the_jit_setting() {
    let rt = Runtime::builder().jit(true).build();
    assert_eq!(
        oxide_js_wasm::backend(rt.vm()).is_some(),
        crate::jit_available()
    );
    let rt = Runtime::builder().jit(false).build();
    assert!(oxide_js_wasm::backend(rt.vm()).is_none());
}

const TABLES_GLOBALS: &str = r#"(module
  (table (export "t") 4 externref)
  (global (export "g") (mut externref) (ref.null extern))
  (func (export "tset") (param i32 externref) local.get 0 local.get 1 table.set 0)
  (func (export "tget") (param i32) (result externref) local.get 0 table.get 0)
  (func (export "gset") (param externref) local.get 0 global.set 0)
  (func (export "gget") (result externref) global.get 0)
)"#;

#[test]
fn table_and_global_stores_survive_minor_collections() {
    // Wasm tables and globals change behind shared cells (from JS, the
    // interpreter and compiled code), which the write barrier does not
    // see: their objects are rescanned by every minor collection. Each
    // round stores fresh objects (in a separate script, so nothing else
    // refers to them) into old tables and globals, runs a verified minor
    // collection and reads them back.
    use crate::vm::vm::CollectionKind;
    for (tier, mut rt) in tiers() {
        rt.vm_mut().set_gc_verify(true);
        rt.eval(&format!(
            "var e = new WebAssembly.Instance(new WebAssembly.Module({})).exports;
             var t2 = new WebAssembly.Table({{ element: 'externref', initial: 2 }});
             var g2 = new WebAssembly.Global({{ value: 'externref', mutable: true }}, null);
             var put = i => {{
               e.tset(i % 4, {{ v: i }}); e.gset({{ v: i + 1 }});
               t2.set(i % 2, {{ v: i + 2 }}); g2.value = {{ v: i + 3 }};
               e.t.set((i + 1) % 4, {{ v: i + 4 }}); t2.grow(1, {{ v: i + 5 }});
             }};
             var check = i => e.tget(i % 4).v === i && e.gget().v === i + 1 && t2.get(i % 2).v === i + 2
               && g2.value.v === i + 3 && e.t.get((i + 1) % 4).v === i + 4 && t2.get(t2.length - 1).v === i + 5;
             0",
            bytes(TABLES_GLOBALS)
        ))
        .unwrap_or_else(|e| panic!("tier {tier}: {e}"));
        rt.vm_mut().collect_garbage();
        for i in 0..4 {
            rt.eval(&format!("put({i}); 0"))
                .unwrap_or_else(|e| panic!("tier {tier}: {e}"));
            rt.vm_mut().collect_garbage_of(CollectionKind::Minor);
            let ok = rt
                .eval(&format!("check({i})"))
                .unwrap_or_else(|e| panic!("tier {tier}: {e}"));
            assert_eq!(ok.as_bool(), Some(true), "tier {tier}, round {i}");
        }
        assert!(rt.vm().heap_stats().minor_collections >= 4, "tier {tier}");
    }
}

const GC_MODULE: &str = r#"(module
  (rec
    (type $node (sub (struct (field $v (mut i32)) (field $next (mut (ref null $node))))))
    (type $node2 (sub final $node (struct (field $v (mut i32)) (field $next (mut (ref null $node))) (field i8)))))
  (type $bytes (array (mut i8)))
  (type $refs (array (mut anyref)))
  (type $fn (func (param i32) (result i32)))
  (import "env" "cb" (func $cb (param anyref) (result anyref)))
  (global $list (mut (ref null $node)) (ref.null $node))
  (func $inc (type $fn) (i32.add (local.get 0) (i32.const 1)))
  (elem declare func $inc)
  (func (export "push") (param i32)
    (global.set $list (struct.new $node (local.get 0) (global.get $list))))
  (func (export "sum") (result i32) (local $n (ref null $node)) (local $s i32)
    (local.set $n (global.get $list))
    (block $done (loop $l
      (local.set $s (i32.add (local.get $s)
        (struct.get $node $v (br_on_null $done (local.get $n)))))
      (local.set $n (struct.get $node $next (local.get $n)))
      (br $l)))
    (local.get $s))
  (func (export "mk") (param i32) (result anyref) (struct.new $node2 (local.get 0) (ref.null $node) (i32.const -1)))
  (func (export "packed") (param anyref) (result i32 i32)
    (struct.get_s $node2 2 (ref.cast (ref $node2) (local.get 0)))
    (struct.get_u $node2 2 (ref.cast (ref $node2) (local.get 0))))
  (func (export "is_node") (param anyref) (result i32) (ref.test (ref $node) (local.get 0)))
  (func (export "cast_node") (param anyref) (result i32) (struct.get $node $v (ref.cast (ref $node) (local.get 0))))
  (func (export "i31") (param i32) (result anyref) (ref.i31 (local.get 0)))
  (func (export "i31_get") (param anyref) (result i32) (i31.get_s (ref.cast i31ref (local.get 0))))
  (func (export "bytes") (param i32) (result i32) (local $a (ref $bytes))
    (local.set $a (array.new $bytes (i32.const 200) (local.get 0)))
    (array.set $bytes (local.get $a) (i32.const 0) (i32.const 7))
    (array.fill $bytes (local.get $a) (i32.const 1) (i32.const 300) (i32.const 2))
    (i32.add (i32.add (array.get_u $bytes (local.get $a) (i32.const 0))
                      (array.get_u $bytes (local.get $a) (i32.const 1)))
             (i32.add (array.get_s $bytes (local.get $a) (i32.const 3)) (array.len (local.get $a)))))
  (func (export "keep") (param anyref) (result anyref) (local $a (ref $refs))
    (local.set $a (array.new_fixed $refs 2 (local.get 0) (struct.new $node (i32.const 5) (ref.null $node))))
    (drop (call $cb (ref.null any)))
    (array.get $refs (local.get $a) (i32.const 0)))
  (func (export "call") (param i32) (result i32) (call_ref $fn (local.get 0) (ref.func $inc)))
  (func (export "oob") (array.get_u $bytes (array.new_default $bytes (i32.const 1)) (i32.const 1)) drop)
)"#;

#[test]
fn gc_objects_through_js() {
    check(
        GC_MODULE,
        "let collect = null;
         const e = new WebAssembly.Instance(new WebAssembly.Module(BYTES),
           { env: { cb: x => { if (collect) collect(); return x; } } }).exports;
         for (let i = 1; i <= 100; i++) e.push(i);
         ok(e.sum() === 5050, 'sum');
         const s = e.mk(42);
         ok(typeof s === 'object' && Object.getPrototypeOf(s) === null, 'opaque object');
         ok(s.foo === undefined && Object.keys(s).length === 0, 'no properties');
         ok(!Object.isExtensible(s), 'not extensible');
         throws(() => { s.foo = 1; }, TypeError, 'set');
         throws(() => Object.defineProperty(s, 'x', { value: 1 }), TypeError, 'define');
         throws(() => Object.setPrototypeOf(s, {}), TypeError, 'setPrototypeOf');
         const p = e.packed(s);
         ok(p[0] === -1 && p[1] === 255, 'packed ' + p);
         ok(e.is_node(s) === 1 && e.is_node({}) === 0 && e.is_node(5) === 0, 'ref.test');
         ok(e.cast_node(s) === 42, 'ref.cast');
         throws(() => e.cast_node({}), WebAssembly.RuntimeError, 'cast failure');
         ok(e.i31(-5) === -5 && e.i31(0x40000000) === -0x40000000, 'i31 to JS');
         ok(e.i31_get(1234) === 1234, 'number to i31');
         throws(() => e.i31_get(2 ** 30), WebAssembly.RuntimeError, 'non-i31 number');
         ok(e.bytes(10) === 7 + 44 - 56 + 10, 'arrays ' + e.bytes(10));
         const m = new Map([[s, 1]]);
         ok(m.get(s) === 1, 'map key');
         const o = { a: 1 };
         ok(e.keep(o) === o && e.keep('str') === 'str' && e.keep(7) === 7, 'anyref round trip');
         ok(e.call(41) === 42, 'call_ref');
         throws(() => e.oob(), WebAssembly.RuntimeError, 'array bounds');
         const g = new WebAssembly.Global({ value: 'anyref', mutable: true }, 12);
         ok(g.value === 12, 'anyref global');
         throws(() => new WebAssembly.Global({ value: 'i31ref', mutable: true }, 2 ** 31), TypeError, 'i31ref range');
         throws(() => new WebAssembly.Global({ value: 'eqref' }, {}), TypeError, 'eqref of object');",
    );
}

#[test]
fn gc_objects_survive_collections() {
    // Structs reachable from a wasm global, from interpreter frames across
    // calls out to JS (which collect), and stored into old structs (the
    // write barrier).
    use crate::vm::vm::CollectionKind;
    for (tier, mut rt) in tiers() {
        rt.vm_mut().set_gc_verify(true);
        rt.eval(&format!(
            "var e = new WebAssembly.Instance(new WebAssembly.Module({}),
               {{ env: {{ cb: x => x }} }}).exports; 0",
            bytes(GC_MODULE)
        ))
        .unwrap_or_else(|e| panic!("tier {tier}: {e}"));
        let mut expect = 0;
        for i in 1..=6 {
            rt.eval(&format!("for (let k = 0; k < 50; k++) e.push({i}); 0"))
                .unwrap_or_else(|e| panic!("tier {tier}: {e}"));
            expect += 50 * i;
            if i % 2 == 0 {
                rt.vm_mut().collect_garbage();
            } else {
                rt.vm_mut().collect_garbage_of(CollectionKind::Minor);
            }
            let sum = rt
                .eval("e.sum()")
                .unwrap_or_else(|e| panic!("tier {tier}: {e}"));
            assert_eq!(
                sum.as_number(),
                Some(f64::from(expect)),
                "tier {tier}, round {i}"
            );
        }
        let kept = rt
            .eval("var o = { v: 3 }; e.keep(o) === o")
            .unwrap_or_else(|e| panic!("tier {tier}: {e}"));
        assert_eq!(kept.as_bool(), Some(true), "tier {tier}");
    }
}

#[test]
fn gc_objects_survive_gc_during_calls() {
    // Structs and arrays held only by interpreter frames while JS code
    // (which allocates, under GC stress) runs.
    let wat = r#"(module
      (type $pair (struct (field i32) (field (mut anyref))))
      (type $arr (array (mut (ref null $pair))))
      (import "env" "touch" (func $touch (param anyref) (result anyref)))
      (func (export "run") (param anyref) (result i32) (local $p (ref $pair)) (local $a (ref $arr)) (local $i i32)
        (local.set $a (array.new_default $arr (i32.const 20)))
        (loop $l
          (local.set $p (struct.new $pair (local.get $i) (local.get 0)))
          (array.set $arr (local.get $a) (local.get $i) (local.get $p))
          (drop (call $touch (local.get $p)))
          (struct.set $pair 1 (local.get $p) (call $touch (local.get 0)))
          (br_if $l (i32.lt_u (local.tee $i (i32.add (local.get $i) (i32.const 1))) (i32.const 20))))
        (local.set $i (i32.const 0))
        (block $bad
          (loop $c
            (br_if $bad (i32.ne (struct.get $pair 0 (array.get $arr (local.get $a) (local.get $i))) (local.get $i)))
            (br_if $bad (ref.is_null (struct.get $pair 1 (array.get $arr (local.get $a) (local.get $i)))))
            (br_if $c (i32.lt_u (local.tee $i (i32.add (local.get $i) (i32.const 1))) (i32.const 20))))
          (return (i32.const 1)))
        (i32.const 0)))"#;
    for (tier, mut rt) in tiers() {
        rt.set_gc_stress(true);
        let r = rt.eval(&format!(
            "(function () {{
               const touch = x => {{ for (let i = 0; i < 200; i++) new Array(8); return x; }};
               const e = new WebAssembly.Instance(new WebAssembly.Module({}),
                 {{ env: {{ touch }} }}).exports;
               return e.run({{ tag: 1 }}) === 1 ? 'ok' : 'lost';
             }})()",
            bytes(wat)
        ));
        match r {
            Ok(v) => assert_eq!(
                v.as_string().map(|s| s.to_string()).as_deref(),
                Some("ok"),
                "tier {tier}"
            ),
            Err(e) => panic!("tier {tier}: {e}"),
        }
    }
}

/// Runtimes for the tests of calls between compiled JS and WebAssembly: the
/// interpreter, the JIT at its default threshold and at threshold 0.
fn call_tiers() -> Vec<(&'static str, Runtime)> {
    let mut out = tiers();
    let mut rt = Runtime::builder().jit(true).jit_threshold(0).build();
    if rt.set_wasm_compiled(true) {
        out.push(("jit-t0", rt));
    }
    out
}

/// [`check`] in every tier of [`call_tiers`], on a thread whose stack is
/// larger than the VM's 4 MiB limit (recursion across the boundary).
fn check_calls(wat: &str, js: &str) {
    let (wat, js) = (wat.to_string(), js.to_string());
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(move || check_calls_here(&wat, &js))
        .expect("thread")
        .join()
        .unwrap_or_else(|p| std::panic::resume_unwind(p));
}

fn check_calls_here(wat: &str, js: &str) {
    for (tier, mut rt) in call_tiers() {
        let src = format!(
            "(function () {{ const BYTES = {}; const fails = [];\n\
             function ok(c, what) {{ if (!c) fails.push(what); }}\n\
             function throws(f, ctor, what) {{ try {{ f(); fails.push(what + ': no exception'); }}\n\
             catch (e) {{ if (!(e instanceof ctor)) fails.push(what + ': ' + e); }} }}\n\
             function message(f) {{ try {{ f(); }} catch (e) {{ return e.constructor.name + ': ' + e.message; }} return 'none'; }}\n\
             {js}\n return fails.length ? fails.join('; ') : 'ok'; }})()",
            bytes(wat)
        );
        match rt.eval(&src) {
            Ok(v) => assert_eq!(
                v.as_string().map(|s| s.to_string()).as_deref(),
                Some("ok"),
                "tier {tier}"
            ),
            Err(e) => panic!("tier {tier}: {e}"),
        }
    }
}

const CALLS: &str = r#"(module
  (import "env" "cb" (func $cb (param i32) (result i32)))
  (type $ii (func (param i32) (result i32)))
  (type $ff (func (param f64) (result f64)))
  (memory (export "mem") 1 200)
  (table (export "tab") 4 funcref)
  (elem (i32.const 0) $inc $dbl $fsq)
  (func $inc (export "inc") (type $ii) (i32.add (local.get 0) (i32.const 1)))
  (func $dbl (export "dbl") (type $ii) (i32.shl (local.get 0) (i32.const 1)))
  (func $fsq (export "fsq") (type $ff) (f64.mul (local.get 0) (local.get 0)))
  (func (export "i32add") (param i32 i32) (result i32) (i32.add (local.get 0) (local.get 1)))
  (func (export "f32add") (param f32 f32) (result f32) (f32.add (local.get 0) (local.get 1)))
  (func (export "f64add") (param f64 f64) (result f64) (f64.add (local.get 0) (local.get 1)))
  (func (export "i64add") (param i64 i64) (result i64) (i64.add (local.get 0) (local.get 1)))
  (func (export "mixed") (param i32 f64 f32) (result f64)
    (f64.add (f64.add (f64.convert_i32_s (local.get 0)) (local.get 1)) (f64.promote_f32 (local.get 2))))
  (func (export "none") (param i32) (drop (local.get 0)))
  (func (export "ind") (param i32 i32) (result i32)
    (call_indirect (type $ii) (local.get 1) (local.get 0)))
  (func (export "viacb") (param i32) (result i32) (call $cb (local.get 0)))
  (func (export "grow") (param i32) (result i32) (memory.grow (local.get 0)))
  (func (export "store") (param i32 i32) (i32.store (local.get 0) (local.get 1)))
  (func (export "load") (param i32) (result i32) (i32.load (local.get 0)))
  ;; calls the import (which may grow the memory), then reads address $a
  (func (export "cbload") (param $a i32) (param $x i32) (result i32)
    (drop (call $cb (local.get $x))) (i32.load (local.get $a))))"#;

/// Compiled JS calling exports of every value type in hot loops (directly
/// and through an Emscripten-style `apply` wrapper), with the conversions
/// of the JS API: numbers, `undefined`, strings and objects with
/// `valueOf` (in argument order), BigInts for `i64`.
#[test]
fn compiled_js_calls_exports() {
    check_calls(
        CALLS,
        "const e = new WebAssembly.Instance(new WebAssembly.Module(BYTES),
           { env: { cb: x => x } }).exports;
        const asm = { i32add: e.i32add };
        function wrap() { return asm['i32add'].apply(null, arguments); }
        let s = 0, f = 0, d = 0, m = 0, u = 0, b = 0n;
        for (let i = 0; i < 3000; i++) {
          s = (s + e.i32add(i, 1) + wrap(i, 2)) | 0;
          f += e.f32add(i + 0.1, 0.2);
          d += e.f64add(i, 0.5);
          m += e.mixed(i, 0.25, 0.5);
          u += e.none(i) === undefined ? 1 : 0;
          b += e.i64add(BigInt(i), 1n);
        }
        let s2 = 0, f2 = 0, d2 = 0, m2 = 0, b2 = 0n;
        for (let i = 0; i < 3000; i++) {
          s2 = (s2 + (i + 1) + (i + 2)) | 0;
          f2 += Math.fround(Math.fround(i + 0.1) + Math.fround(0.2));
          d2 += i + 0.5;
          m2 += i + 0.25 + 0.5;
          b2 += BigInt(i) + 1n;
        }
        ok(s === s2, 'i32 ' + s + ' ' + s2);
        ok(f === f2, 'f32 ' + f + ' ' + f2);
        ok(d === d2, 'f64');
        ok(m === m2, 'mixed');
        ok(u === 3000, 'no result');
        ok(b === b2, 'i64');
        // Conversions, hot.
        const order = [];
        const va = { valueOf() { order.push('a'); return 4; } };
        const vb = { valueOf() { order.push('b'); return 5; } };
        let bad = 0;
        for (let i = 0; i < 2000; i++) {
          if (e.i32add(2.9, -1.9) !== 1) bad++;
          if (e.i32add(0x100000005, 0) !== 5) bad++;
          if (e.i32add(NaN, Infinity) !== 0) bad++;
          if (e.i32add(7) !== 7) bad++;
          if (e.i32add(-0, 0) !== 0 || 1 / e.i32add(-0, 0) !== Infinity) bad++;
          if (e.i32add(0x7fffffff, 1) !== -0x80000000) bad++;
          if (!Number.isNaN(e.f64add(undefined, 1))) bad++;
          if (!Object.is(e.f64add(-0, -0), -0)) bad++;
          if (e.f32add(16777217, 0) !== 16777216) bad++;
          if (e.i32add('4', true) !== 5) bad++;
          if (e.i32add(va, vb) !== 9) bad++;
          if (e.f64add(1n === 1n ? 1 : 0, null) !== 1) bad++;
          if (e.i64add(-1n, 0n) !== -1n || e.i64add(2n ** 63n, 0n) !== -(2n ** 63n)) bad++;
          if (e.i32add(1, 2, 3, 4) !== 3) bad++;
        }
        ok(bad === 0, 'conversions ' + bad);
        ok(order.length === 4000 && order.join('').startsWith('abab'), 'valueOf order');
        let te = 0;
        for (let i = 0; i < 2000; i++) {
          try { e.i64add(1, 2n); } catch (x) { if (x instanceof TypeError) te++; }
          try { e.i32add(Symbol(), 1); } catch (x) { if (x instanceof TypeError) te++; }
          try { e.i32add(1n, 1); } catch (x) { if (x instanceof TypeError) te++; }
        }
        ok(te === 6000, 'TypeErrors ' + te);",
    );
}

/// A call site whose callee changes after warm-up: another export, an
/// export of another instance, a JS function, a non-callable.
#[test]
fn compiled_js_call_site_with_changing_callee() {
    check_calls(
        CALLS,
        "const e = new WebAssembly.Instance(new WebAssembly.Module(BYTES),
           { env: { cb: x => x } }).exports;
        const e2 = new WebAssembly.Instance(new WebAssembly.Module(BYTES),
           { env: { cb: x => x } }).exports;
        const asm = { f: e.inc };
        function call(x) { return asm['f'].apply(null, arguments); }
        function direct(f, x) { return f(x); }
        let s = 0;
        for (let i = 0; i < 3000; i++) s += call(i) + direct(e.inc, i);
        ok(s === 2 * (3000 * 2999 / 2 + 3000), 'warm');
        asm.f = e.dbl;
        ok(call(21) === 42 && direct(e.dbl, 21) === 42, 'other export');
        asm.f = e2.inc;
        ok(call(1) === 2 && direct(e2.inc, 1) === 2, 'other instance');
        asm.f = e.fsq;
        ok(call(1.5) === 2.25 && direct(e.fsq, 1.5) === 2.25, 'other signature');
        asm.f = e.i64add;
        ok(call(2n, 3n) === 5n, 'i64 export');
        asm.f = x => x * 3;
        ok(call(5) === 15 && direct(x => x - 1, 5) === 4, 'JS function');
        asm.f = 5;
        throws(() => call(1), TypeError, 'not callable');
        throws(() => direct(null, 1), TypeError, 'null callee');
        asm.f = e.inc;
        let t = 0;
        for (let i = 0; i < 3000; i++) t += call(i);
        ok(t === 3000 * 2999 / 2 + 3000, 'warm again');",
    );
}

/// `call_indirect` from compiled code after warm-up: a swapped table entry,
/// a null entry, an index out of bounds and a signature mismatch trap with
/// the messages of the first, cold calls; a grown table.
#[test]
fn call_indirect_after_warm_up() {
    check_calls(
        CALLS,
        "const e = new WebAssembly.Instance(new WebAssembly.Module(BYTES),
           { env: { cb: x => x } }).exports;
        const other = new WebAssembly.Instance(new WebAssembly.Module(BYTES),
           { env: { cb: x => x } }).exports;
        const cold = {
          nul: message(() => e.ind(3, 1)),
          oob: message(() => e.ind(4, 1)),
          sig: message(() => e.ind(2, 1)),
        };
        ok(cold.nul.startsWith('RuntimeError') && cold.oob.startsWith('RuntimeError')
          && cold.sig.startsWith('RuntimeError'), 'cold traps ' + JSON.stringify(cold));
        let s = 0;
        for (let i = 0; i < 4000; i++) s += e.ind(i & 1, i);
        let s2 = 0;
        for (let i = 0; i < 4000; i++) s2 += (i & 1) ? i * 2 : i + 1;
        ok(s === s2, 'polymorphic');
        e.tab.set(0, e.dbl);
        ok(e.ind(0, 5) === 10, 'swapped entry');
        e.tab.set(0, other.inc);
        ok(e.ind(0, 5) === 6, 'function of another instance');
        e.tab.set(0, e.inc);
        ok(e.ind(0, 5) === 6, 'swapped back');
        let n = 0;
        for (let i = 0; i < 1000; i++) {
          if (message(() => e.ind(3, 1)) === cold.nul) n++;
          if (message(() => e.ind(4, 1)) === cold.oob) n++;
          if (message(() => e.ind(-1, 1)) === cold.oob) n++;
          if (message(() => e.ind(2, 1)) === cold.sig) n++;
        }
        ok(n === 4000, 'hot traps ' + n);
        e.tab.set(1, null);
        ok(message(() => e.ind(1, 1)) === cold.nul, 'entry set to null');
        e.tab.grow(4, e.dbl);
        ok(e.ind(6, 4) === 8, 'grown table');
        ok(message(() => e.ind(8, 1)) === cold.oob, 'past the grown table');
        e.tab.set(6, e.fsq);
        ok(message(() => e.ind(6, 1)) === cold.sig, 'mismatch after set');",
    );
}

/// An import calling back into the instance (re-entrancy), deep
/// recursion across the boundary (stack overflow as a RangeError), and
/// `memory.grow` during a call (by the instance and from JS).
#[test]
fn reentrancy_recursion_and_memory_growth_across_calls() {
    check_calls(
        CALLS,
        "let e, mode = 0;
        const cb = x => {
          if (mode === 0) return x > 0 ? e.viacb(x - 1) + 1 : 0;
          if (mode === 1) return e.viacb(x + 1);
          if (mode === 2) { e.grow(1); return 0; }
          if (mode === 3) { e.mem.grow(1); return 0; }
          return x;
        };
        e = new WebAssembly.Instance(new WebAssembly.Module(BYTES), { env: { cb } }).exports;
        let s = 0;
        for (let i = 0; i < 2000; i++) s += e.viacb(i % 20);
        ok(s === 100 * (19 * 20 / 2), 're-entrant');
        mode = 1;
        throws(() => e.viacb(0), RangeError, 'stack overflow');
        mode = 0;
        ok(e.viacb(10) === 10, 'after the overflow');
        // Growth inside a call: the load after the import sees the new page.
        for (let k = 2; k <= 3; k++) {
          mode = 4;
          for (let i = 0; i < 2000; i++) e.cbload(16, i);
          const pages = e.mem.buffer.byteLength >> 16;
          const old = e.mem.buffer;
          const a = pages * 65536 + 8;
          throws(() => e.cbload(a, 0), WebAssembly.RuntimeError, 'out of bounds before ' + k);
          mode = k;
          ok(e.cbload(a, 0) === 0, 'new page after growth in the import ' + k);
          ok(old.byteLength === 0, 'old buffer detached ' + k);
          ok(e.mem.buffer.byteLength === (pages + 1) * 65536, 'grown ' + k);
          mode = 4;
          e.store(a, 77);
          let t = 0;
          for (let i = 0; i < 2000; i++) t += e.cbload(a, i);
          ok(t === 77 * 2000, 'stored in the grown page ' + k);
        }",
    );
}

const DIRECT: &str = r#"(module
  (import "env" "cb" (func $cb (param i32) (result i32)))
  (memory (export "mem") 1 200)
  (func (export "inc") (param i32) (result i32) (i32.add (local.get 0) (i32.const 1)))
  (func (export "dbl") (param i32) (result i32) (i32.shl (local.get 0) (i32.const 1)))
  (func (export "mix") (param i32 f64 f32) (result f64)
    (f64.add (f64.add (f64.convert_i32_s (local.get 0)) (local.get 1)) (f64.promote_f32 (local.get 2))))
  (func (export "fl") (param f32) (result f32) (f32.mul (local.get 0) (f32.const 2)))
  (func (export "div") (param i32 i32) (result i32) (i32.div_s (local.get 0) (local.get 1)))
  (func (export "trap") (param i32) (result i32)
    (if (local.get 0) (then unreachable)) (local.get 0))
  (func (export "i64id") (param i64) (result i64) (local.get 0))
  (func (export "none") (param f64))
  (func (export "viacb") (param i32) (result i32) (call $cb (local.get 0)))
  (func (export "store") (param i32 i32) (i32.store (local.get 0) (local.get 1)))
  ;; calls the import (which may grow the memory), then reads address $a
  (func (export "cbload") (param $a i32) (param $x i32) (result i32)
    (drop (call $cb (local.get $x))) (i32.load (local.get $a))))"#;

/// The calls of the next tests: Emscripten-style wrappers (`apply` with
/// the wrapper's `arguments`) and plain calls, both inlined into a hot
/// loop, so that optimized code calls the export directly.
const DIRECT_WRAPPERS: &str = "
  const asm = {};
  function f() { return asm['f'].apply(null, arguments); }
  function g(x) { return asm.f(x); }
  function run(n) { let s = 0; for (let i = 0; i < n; i++) s += f(i) + g(i); return s; }
  function runArgs(n, mk) { let s = 0; for (let i = 0; i < n; i++) s += f(...mk(i)); return s; }";

/// Optimized code calling an export directly whose callee changes after it
/// was compiled: another export, an export of another instance, another
/// signature, a JavaScript function, a value that is not callable, also in
/// the middle of a hot loop. Each change leaves the code (a deopt) with the
/// right results; the code calls directly again after it is warm again.
#[test]
fn direct_wasm_calls_guard_failures() {
    check_calls(
        DIRECT,
        &(DIRECT_WRAPPERS.to_string()
            + "
        const mk = () => new WebAssembly.Instance(new WebAssembly.Module(BYTES),
          { env: { cb: x => x } }).exports;
        const e = mk(), e2 = mk();
        const want = n => 2 * (n * (n - 1) / 2 + n);
        asm.f = e.inc;
        for (let k = 0; k < 6; k++) ok(run(3000) === want(3000), 'warm ' + k);
        asm.f = e.dbl;
        ok(run(100) === 2 * 100 * 99, 'other export');
        asm.f = e2.inc;
        ok(run(100) === want(100), 'other instance');
        asm.f = e.fl;
        ok(run(3) === 2 * (0 + 2 + 4), 'other signature');
        asm.f = e.i64id;
        throws(() => run(3), TypeError, 'i64 export with a Number');
        ok(f(5n) === 5n && g(-7n) === -7n, 'i64 export with BigInts');
        asm.f = x => x + 1;
        ok(run(100) === want(100), 'JS function');
        asm.f = 5;
        throws(() => run(10), TypeError, 'not callable');
        asm.f = undefined;
        throws(() => run(10), TypeError, 'undefined callee');
        asm.f = e.inc;
        for (let k = 0; k < 6; k++) ok(run(3000) === want(3000), 'warm again ' + k);
        // Swapped in the middle of a hot loop, by code the loop calls.
        function swapping(n, at, to) {
          let s = 0;
          for (let i = 0; i < n; i++) { if (i === at) asm.f = to; s += f(i); }
          return s;
        }
        asm.f = e.inc;
        ok(swapping(3000, 1500, e.dbl) === 1500 * 1499 / 2 + 1500 + 2 * (2999 * 3000 / 2 - 1499 * 1500 / 2),
          'swap to another export mid-loop');
        asm.f = e.inc;
        ok(swapping(3000, 2000, x => -x) === 2000 * 1999 / 2 + 2000 - (2999 * 3000 / 2 - 1999 * 2000 / 2),
          'swap to a JS function mid-loop');
        asm.f = e.inc;
        let te = 0;
        try { swapping(3000, 10, null); } catch (x) { if (x instanceof TypeError) te++; }
        ok(te === 1, 'swap to null mid-loop');
        asm.f = e.inc;
        ok(run(3000) === want(3000), 'after everything');"),
    );
}

/// Arguments that are not Numbers after optimized code started calling an
/// export directly: objects with `valueOf` (converted in order, each once),
/// strings, Booleans, `null`, `undefined`, too few and too many arguments,
/// BigInts (a TypeError for a Number parameter), Symbols; then Numbers
/// again.
#[test]
fn direct_wasm_calls_argument_conversions() {
    check_calls(
        DIRECT,
        &(DIRECT_WRAPPERS.to_string()
            + "
        const e = new WebAssembly.Instance(new WebAssembly.Module(BYTES),
          { env: { cb: x => x } }).exports;
        asm.f = e.mix;
        const num = i => [i, 0.5, 0.25];
        const want = n => n * (n - 1) / 2 + 0.75 * n;
        for (let k = 0; k < 6; k++) ok(runArgs(3000, num) === want(3000), 'warm ' + k);
        const order = [];
        const v = (t, x) => ({ valueOf() { order.push(t); return x; } });
        ok(f(v('a', 2), v('b', 0.5), v('c', 0.25)) === 2.75, 'valueOf');
        ok(order.join('') === 'abc', 'valueOf order ' + order.join(''));
        order.length = 0;
        ok(runArgs(4, i => [v('a', i), v('b', 0), v('c', 0)]) === 6 && order.join('') === 'abcabcabcabc',
          'valueOf in a hot loop ' + order.join(''));
        ok(f('7', '0.5', '0.25') === 7.75, 'strings');
        ok(f(true, false, null) === 1, 'Booleans and null');
        ok(Number.isNaN(f(undefined, 1, 1)) === false && f(undefined, 1, 1) === 2, 'undefined i32');
        ok(Number.isNaN(f(1, undefined, 1)), 'undefined f64');
        ok(Number.isNaN(f(1)), 'too few');
        ok(f(1, 2, 3, 4, 5) === 6, 'too many');
        ok(f(2 ** 32 + 5, 0, 0) === 5 && f(-0.5, 0, 0) === 0 && f(2 ** 31, 0, 0) === -(2 ** 31), 'ToInt32');
        ok(f(0, 0, 16777217) === 16777216, 'f32 rounding');
        throws(() => f(1n, 0, 0), TypeError, 'BigInt');
        throws(() => f(Symbol(), 0, 0), TypeError, 'Symbol');
        order.length = 0;
        throws(() => f(v('a', 1), 1n, v('c', 1)), TypeError, 'BigInt after valueOf');
        ok(order.join('') === 'a', 'conversions stop at the error ' + order.join(''));
        let te = 0;
        for (let i = 0; i < 3000; i++) {
          try { f(i, i % 7 === 0 ? 1n : 1, 0); } catch (x) { if (x instanceof TypeError) te++; }
        }
        ok(te === 429, 'BigInts in a hot loop ' + te);
        ok(runArgs(3000, i => i % 2 ? [String(i), 0.5, 0.25] : [i, 0.5, 0.25]) === want(3000),
          'strings in a hot loop');
        for (let k = 0; k < 6; k++) ok(runArgs(3000, num) === want(3000), 'Numbers again ' + k);
        // f32 and no result.
        asm.f = e.fl;
        for (let k = 0; k < 4; k++) ok(runArgs(3000, i => [i + 0.1]) > 0, 'f32 warm');
        ok(f(0.1) === Math.fround(Math.fround(0.1) * 2), 'f32 result');
        ok(Number.isNaN(f(NaN)) && Object.is(f(-0), -0), 'f32 NaN and -0');
        asm.f = e.none;
        let u = 0;
        for (let i = 0; i < 6000; i++) if (f(i) === undefined) u++;
        ok(u === 6000, 'no result');"),
    );
}

/// Traps inside an export optimized code calls directly: RuntimeErrors
/// with the messages of cold calls, caught in the loop or outside it; the
/// code goes on calling directly afterwards.
#[test]
fn direct_wasm_calls_traps() {
    check_calls(
        DIRECT,
        &(DIRECT_WRAPPERS.to_string()
            + "
        const e = new WebAssembly.Instance(new WebAssembly.Module(BYTES),
          { env: { cb: x => x } }).exports;
        const cold = { div: message(() => e.div(1, 0)), ovf: message(() => e.div(-(2 ** 31), -1)),
          unr: message(() => e.trap(1)) };
        ok(cold.div.startsWith('RuntimeError') && cold.unr.startsWith('RuntimeError'),
          'cold ' + JSON.stringify(cold));
        asm.f = e.div;
        for (let k = 0; k < 6; k++) ok(runArgs(3000, i => [i, 1]) === 3000 * 2999 / 2, 'warm ' + k);
        ok(message(() => f(1, 0)) === cold.div, 'divide by zero');
        ok(message(() => runArgs(3000, i => [i, i === 2500 ? 0 : 1])) === cold.div, 'in a hot loop');
        ok(message(() => runArgs(10, i => [-(2 ** 31), -1])) === cold.ovf, 'overflow');
        let caught = 0, s = 0;
        for (let i = 0; i < 3000; i++) {
          try { s += f(i, i % 3); } catch (x) {
            if (x instanceof WebAssembly.RuntimeError && x.message === cold.div.slice(14)) caught++;
          }
        }
        ok(caught === 1000, 'caught in the loop ' + caught);
        asm.f = e.trap;
        for (let k = 0; k < 6; k++) ok(runArgs(3000, i => [0]) === 0, 'warm trap ' + k);
        ok(message(() => runArgs(3000, i => [i === 1234 ? 1 : 0])) === cold.unr, 'unreachable');
        asm.f = e.div;
        ok(runArgs(3000, i => [i, 1]) === 3000 * 2999 / 2, 'after the traps');"),
    );
}

/// Exports optimized code calls directly whose imports call back into
/// JavaScript: re-entrancy through the same optimized code, deep recursion
/// ending in a RangeError (and calls working afterwards), and
/// `memory.grow` inside the import (by the instance and from JS: the old
/// buffer is detached, the new pages are visible to the export).
#[test]
fn direct_wasm_calls_reentrancy_recursion_and_growth() {
    check_calls(
        DIRECT,
        &(DIRECT_WRAPPERS.to_string()
            + "
        let e, mode = 0;
        const cb = x => {
          if (mode === 0) return x > 0 ? f(x - 1) + 1 : 0;
          if (mode === 1) return f(x + 1);
          if (mode === 2) { e.mem.grow(1); return 0; }
          return x;
        };
        e = new WebAssembly.Instance(new WebAssembly.Module(BYTES), { env: { cb } }).exports;
        asm.f = e.viacb;
        for (let k = 0; k < 6; k++) {
          let s = 0;
          for (let i = 0; i < 2000; i++) s += f(i % 20) + g(i % 20);
          ok(s === 2 * 100 * (19 * 20 / 2), 're-entrant ' + k);
        }
        mode = 1;
        throws(() => f(0), RangeError, 'stack overflow');
        throws(() => run(10), RangeError, 'stack overflow from the loop');
        mode = 0;
        ok(f(10) === 10 && g(10) === 10, 'after the overflow');
        let s = 0;
        for (let i = 0; i < 2000; i++) s += f(i % 20);
        ok(s === 100 * (19 * 20 / 2), 're-entrant after the overflow');
        // Growth inside the import of a direct call.
        asm.f = e.cbload;
        mode = 3;
        for (let k = 0; k < 6; k++) ok(runArgs(3000, i => [16, i]) === 0, 'warm load ' + k);
        for (let k = 0; k < 3; k++) {
          const pages = e.mem.buffer.byteLength >> 16;
          const old = e.mem.buffer;
          const a = pages * 65536 + 8;
          throws(() => f(a, 0), WebAssembly.RuntimeError, 'out of bounds before ' + k);
          mode = 2;
          ok(f(a, 0) === 0, 'new page after growth in the import ' + k);
          ok(old.byteLength === 0, 'old buffer detached ' + k);
          ok(e.mem.buffer.byteLength === (pages + 1) * 65536, 'grown ' + k);
          mode = 3;
          e.store(a, 77);
          ok(runArgs(3000, i => [a, i]) === 77 * 3000, 'stored in the grown page ' + k);
          new Uint32Array(e.mem.buffer)[a >> 2] = 5;
          ok(runArgs(3000, i => [a, i]) === 5 * 3000, 'written through the new buffer ' + k);
        }"),
    );
}
