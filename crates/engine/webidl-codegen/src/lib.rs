//! WebIDL parser and code generator for the DOM bindings (requirement
//! ENG-005).
//!
//! - [`parser`] parses WebIDL (<https://webidl.spec.whatwg.org/#idl-grammar>)
//!   into the [`ast`]: interfaces (partial, mixins, callback interfaces,
//!   namespaces), dictionaries, enums, callback functions, typedefs,
//!   `includes`, all member kinds (constants, attributes, operations,
//!   constructors, special operations, stringifiers, iterable / maplike /
//!   setlike) and extended attributes.
//! - [`model`] merges partials and mixins and resolves typedefs.
//! - [`codegen`] emits Rust binding glue for a selected set of interfaces;
//!   see its module docs for the shape of the generated code.
//!
//! The bindings crate runs [`generate`] from its `build.rs` over the
//! vendored `.webidl` files in `resources/webidl/`, so the glue is always in
//! sync with the IDL and never checked in.

#![forbid(unsafe_code)]

pub mod ast;
pub mod codegen;
pub mod model;
pub mod parser;

#[cfg(test)]
mod tests;

pub use codegen::Config;
pub use model::Model;
pub use parser::{ParseError, parse};

/// Parses every `(file name, source)` pair, builds the model and generates
/// the glue for `config`.
pub fn generate(sources: &[(&str, &str)], config: &Config) -> Result<String, String> {
    let mut defs = Vec::new();
    for (name, src) in sources {
        defs.extend(parse(src).map_err(|e| format!("{name}: {e}"))?);
    }
    let model = Model::build(defs)?;
    codegen::generate(&model, config)
}
