//! Compiles arbitrary text as a GLSL ES vertex and fragment shader (1.00
//! and 3.00) and links pairs that compile. Must never panic or overflow
//! the stack; the WGSL of programs that link must parse and validate with
//! naga (what the GL service would hand to wgpu).
#![no_main]

use std::collections::HashMap;

use libfuzzer_sys::fuzz_target;
use rustomium_webgl::glsl::{self, AttrInput, CompileOptions, Stage, TargetKind};

fuzz_target!(|data: &[u8]| {
    let Ok(src) = std::str::from_utf8(data) else {
        return;
    };
    // The input is "vertex\0fragment" (one source alone is both).
    let (vs, fs) = src.split_once('\0').unwrap_or((src, src));
    for webgl2 in [false, true] {
        let opts = CompileOptions { webgl2, macros: vec!["GL_OES_standard_derivatives".into()] };
        let v = glsl::compile(vs, Stage::Vertex, &opts);
        let f = glsl::compile(fs, Stage::Fragment, &opts);
        let (Ok(v), Ok(f)) = (v, f) else { continue };
        let Ok(p) = glsl::link(&v, &f, &HashMap::new(), 16) else { continue };
        for wgsl in [p.vertex_module(&[AttrInput::Float; 16], false), p.fragment_module(&[Some(TargetKind::Float)], false), p.vertex_module(&[AttrInput::Float; 16], true), p.fragment_module(&[Some(TargetKind::Float)], true)] {
            let module = naga::front::wgsl::parse_str(&wgsl).unwrap_or_else(|e| panic!("bad WGSL: {e}\n{wgsl}"));
            let mut val = naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::empty());
            val.validate(&module).unwrap_or_else(|e| panic!("invalid WGSL: {e:?}\n{wgsl}"));
        }
    }
});
