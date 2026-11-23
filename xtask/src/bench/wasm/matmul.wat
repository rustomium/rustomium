;; rustOmium WebAssembly benchmark (our own code; MIT OR Apache-2.0).
;; f64 matrix multiplication (96x96) in linear memory.
(module
  (memory 4)
  (func $init (param $n i32)
    (local $i i32)
    (loop $l
      (f64.store (i32.shl (local.get $i) (i32.const 3))
        (f64.div (f64.convert_i32_u (i32.rem_u (local.get $i) (i32.const 17))) (f64.const 7)))
      (f64.store offset=73728 (i32.shl (local.get $i) (i32.const 3))
        (f64.sub (f64.const 1)
          (f64.div (f64.convert_i32_u (i32.rem_u (local.get $i) (i32.const 13))) (f64.const 5))))
      (local.set $i (i32.add (local.get $i) (i32.const 1)))
      (br_if $l (i32.lt_u (local.get $i) (i32.mul (local.get $n) (local.get $n))))))
  (func $mul (param $n i32) (result f64)
    (local $i i32) (local $j i32) (local $k i32) (local $acc f64) (local $trace f64)
    (loop $li
      (local.set $j (i32.const 0))
      (loop $lj
        (local.set $acc (f64.const 0))
        (local.set $k (i32.const 0))
        (loop $lk
          (local.set $acc (f64.add (local.get $acc)
            (f64.mul
              (f64.load (i32.shl (i32.add (i32.mul (local.get $i) (local.get $n)) (local.get $k)) (i32.const 3)))
              (f64.load offset=73728
                (i32.shl (i32.add (i32.mul (local.get $k) (local.get $n)) (local.get $j)) (i32.const 3))))))
          (local.set $k (i32.add (local.get $k) (i32.const 1)))
          (br_if $lk (i32.lt_u (local.get $k) (local.get $n))))
        (f64.store offset=147456
          (i32.shl (i32.add (i32.mul (local.get $i) (local.get $n)) (local.get $j)) (i32.const 3))
          (local.get $acc))
        (if (i32.eq (local.get $i) (local.get $j))
          (then (local.set $trace (f64.add (local.get $trace) (local.get $acc)))))
        (local.set $j (i32.add (local.get $j) (i32.const 1)))
        (br_if $lj (i32.lt_u (local.get $j) (local.get $n))))
      (local.set $i (i32.add (local.get $i) (i32.const 1)))
      (br_if $li (i32.lt_u (local.get $i) (local.get $n))))
    (local.get $trace))
  (func (export "run") (param $scale i32) (result f64)
    (local $k i32) (local $sum f64)
    (call $init (i32.const 96))
    (loop $l
      (local.set $sum (f64.add (local.get $sum) (call $mul (i32.const 96))))
      (local.set $k (i32.add (local.get $k) (i32.const 1)))
      (br_if $l (i32.lt_u (local.get $k) (local.get $scale))))
    (local.get $sum)))
