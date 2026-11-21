//! The smallest useful embedding: evaluate JavaScript, expose a Rust
//! function, read results back.
//!
//! ```sh
//! cargo run -p oxide-js --example hello
//! ```

use oxide_js::{JsError, Runtime};

fn main() -> Result<(), JsError> {
    let mut rt = Runtime::new();

    // A Rust function callable from JavaScript.
    rt.register_function("greet", |cx| {
        let name: String = cx.arg(0)?;
        Ok(format!("Hello, {name}!"))
    })?;

    // Evaluate a script and convert its result.
    let message: String = rt.eval_as("greet('oxide-js')")?;
    println!("{message}");

    let primes: Vec<u32> = rt.eval_as(
        "Array.from({ length: 30 }, (_, i) => i)
            .filter(n => n > 1 && [...Array(n).keys()].slice(2).every(d => n % d))",
    )?;
    println!("primes below 30: {primes:?}");

    // Exceptions come back as `JsError`.
    if let Err(e) = rt.eval("undefinedFunction()") {
        println!("caught: {} ({})", e.message(), e.name());
    }
    Ok(())
}
