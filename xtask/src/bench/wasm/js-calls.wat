;; rustOmium WebAssembly benchmark (our own code; MIT OR Apache-2.0).
;; Calls across the JS boundary: WebAssembly calls imported JS functions,
;; passing i32, f64 and i64 (BigInt) values.
(module
  (import "env" "f" (func $f (param i32 f64) (result i32)))
  (import "env" "g" (func $g (param i64) (result i64)))
  (func (export "run") (param $scale i32) (result i32)
    (local $i i32) (local $sum i32) (local $big i64)
    (loop $l
      (local.set $sum (i32.add (local.get $sum) (call $f (local.get $i) (f64.const 0.5))))
      (if (i32.eqz (i32.and (local.get $i) (i32.const 15)))
        (then (local.set $big (call $g (local.get $big)))))
      (local.set $i (i32.add (local.get $i) (i32.const 1)))
      (br_if $l (i32.lt_u (local.get $i) (i32.mul (local.get $scale) (i32.const 2000)))))
    (i32.add (local.get $sum) (i32.wrap_i64 (local.get $big)))))
