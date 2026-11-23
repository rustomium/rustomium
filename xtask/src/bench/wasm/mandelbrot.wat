;; rustOmium WebAssembly benchmark (our own code; MIT OR Apache-2.0).
;; Mandelbrot set (128x128, up to 64 iterations): f64 arithmetic in
;; nested loops.
(module
  (func $mandel (param $size i32) (result i32)
    (local $px i32) (local $py i32) (local $it i32) (local $total i32)
    (local $cx f64) (local $cy f64) (local $x f64) (local $y f64) (local $t f64)
    (loop $ly
      (local.set $px (i32.const 0))
      (loop $lx
        (local.set $cx (f64.sub (f64.div (f64.mul (f64.convert_i32_u (local.get $px)) (f64.const 3))
          (f64.convert_i32_u (local.get $size))) (f64.const 2)))
        (local.set $cy (f64.sub (f64.div (f64.mul (f64.convert_i32_u (local.get $py)) (f64.const 2))
          (f64.convert_i32_u (local.get $size))) (f64.const 1)))
        (local.set $x (f64.const 0))
        (local.set $y (f64.const 0))
        (local.set $it (i32.const 0))
        (block $esc (loop $li
          (br_if $esc (f64.gt (f64.add (f64.mul (local.get $x) (local.get $x))
            (f64.mul (local.get $y) (local.get $y))) (f64.const 4)))
          (local.set $t (f64.add (f64.sub (f64.mul (local.get $x) (local.get $x))
            (f64.mul (local.get $y) (local.get $y))) (local.get $cx)))
          (local.set $y (f64.add (f64.mul (f64.mul (f64.const 2) (local.get $x)) (local.get $y))
            (local.get $cy)))
          (local.set $x (local.get $t))
          (local.set $it (i32.add (local.get $it) (i32.const 1)))
          (br_if $li (i32.lt_u (local.get $it) (i32.const 64)))))
        (local.set $total (i32.add (local.get $total) (local.get $it)))
        (local.set $px (i32.add (local.get $px) (i32.const 1)))
        (br_if $lx (i32.lt_u (local.get $px) (local.get $size))))
      (local.set $py (i32.add (local.get $py) (i32.const 1)))
      (br_if $ly (i32.lt_u (local.get $py) (local.get $size))))
    (local.get $total))
  (func (export "run") (param $scale i32) (result i32)
    (local $k i32) (local $sum i32)
    (loop $l
      (local.set $sum (i32.add (local.get $sum) (call $mandel (i32.const 128))))
      (local.set $k (i32.add (local.get $k) (i32.const 1)))
      (br_if $l (i32.lt_u (local.get $k) (local.get $scale))))
    (local.get $sum)))
