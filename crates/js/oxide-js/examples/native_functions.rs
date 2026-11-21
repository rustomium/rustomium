//! Native functions: argument conversion, optional arguments, callbacks into
//! JavaScript, error propagation and state shared with Rust.
//!
//! ```sh
//! cargo run -p oxide-js --example native_functions
//! ```

use std::cell::RefCell;
use std::rc::Rc;

use oxide_js::{Function, JsError, Object, Runtime, Value};

fn main() -> Result<(), JsError> {
    let mut rt = Runtime::new();

    // Typed arguments; `Option<T>` makes an argument optional.
    rt.register_function("repeat", |cx| {
        let text: String = cx.arg(0)?;
        let times: Option<usize> = cx.arg(1)?;
        Ok(text.repeat(times.unwrap_or(2)))
    })?;

    // Arrays convert to and from `Vec<T>`; objects are built with handles.
    rt.register_function("stats", |cx| {
        let xs: Vec<f64> = cx.arg(0)?;
        if xs.is_empty() {
            // Becomes a JavaScript RangeError.
            return Err(JsError::range_error("stats() needs at least one number"));
        }
        let mean = xs.iter().sum::<f64>() / xs.len() as f64;
        let result = Object::new(cx);
        result.set(cx, "mean", mean)?;
        result.set(cx, "max", xs.iter().copied().fold(f64::MIN, f64::max))?;
        Ok(result)
    })?;

    // Calling back into JavaScript from Rust.
    rt.register_function("applyTwice", |cx| {
        let f: Function = cx.arg(0)?;
        let x = cx.arg_value(1);
        let once = f.call(cx, Value::Undefined, &[x])?;
        f.call(cx, Value::Undefined, &[once])
    })?;

    // State shared between Rust and native functions.
    let log = Rc::new(RefCell::new(Vec::<String>::new()));
    let sink = log.clone();
    rt.register_function("log", move |cx| {
        let mut parts = Vec::new();
        for v in cx.args() {
            parts.push(v.to_js_string(cx)?);
        }
        sink.borrow_mut().push(parts.join(" "));
        Ok(())
    })?;

    rt.eval(
        r#"
        log(repeat("ab"), repeat("-", 5));
        const s = stats([3, 1, 4, 1, 5]);
        log("mean", s.mean, "max", s.max);
        log("applyTwice", applyTwice(x => x * 10, 7));
        try { stats([]) } catch (e) { log(e.name, e.message) }
        "#,
    )?;
    for line in log.borrow().iter() {
        println!("{line}");
    }

    // Rust calling a function defined by a script.
    let fib: Function =
        rt.eval_as("(function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2) })")?;
    let r = fib.call(&mut rt, Value::Undefined, &[20.into()])?;
    println!("fib(20) = {}", r.as_number().unwrap_or_default());
    Ok(())
}
