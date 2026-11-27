//! WebGL on the renderer side (design: `docs/design-webgl.md`, D-27).
//!
//! - [`glsl`]: GLSL ES 1.00/3.00 → WGSL translation, linking and
//!   reflection. Runs in the sandboxed renderer, so compile and link
//!   results are synchronous and translator bugs stay in the sandbox.

#![forbid(unsafe_code)]

pub mod context;
pub mod formats;
pub mod gl;
pub mod glsl;
pub mod protocol;
