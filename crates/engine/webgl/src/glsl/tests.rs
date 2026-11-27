use std::collections::HashMap;

use super::*;

pub(crate) fn validate_wgsl(src: &str) {
    let module = match naga::front::wgsl::parse_str(src) {
        Ok(m) => m,
        Err(e) => panic!(
            "WGSL parse error: {}\n--- source ---\n{}",
            e.emit_to_string(src),
            numbered(src)
        ),
    };
    let mut v = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    );
    if let Err(e) = v.validate(&module) {
        panic!(
            "WGSL validation error: {}\n--- source ---\n{}",
            e.emit_to_string(src),
            numbered(src)
        );
    }
}

fn numbered(s: &str) -> String {
    s.lines()
        .enumerate()
        .map(|(i, l)| format!("{:4} {l}\n", i + 1))
        .collect()
}

pub(crate) fn build(vs: &str, fs: &str, webgl2: bool) -> Program {
    let opts = CompileOptions {
        webgl2,
        macros: vec!["GL_OES_standard_derivatives".into()],
    };
    let v = compile(vs, Stage::Vertex, &opts).unwrap_or_else(|e| panic!("vertex: {e}"));
    let f = compile(fs, Stage::Fragment, &opts).unwrap_or_else(|e| panic!("fragment: {e}"));
    let p = link(&v, &f, &HashMap::new(), 16).unwrap_or_else(|e| panic!("link: {e}"));
    let inputs = vec![AttrInput::Float; 16];
    validate_wgsl(&p.vertex_module(&inputs, false));
    validate_wgsl(&p.fragment_module(&[Some(TargetKind::Float)], false));
    validate_wgsl(&p.vertex_module(&inputs, true));
    validate_wgsl(&p.fragment_module(&[Some(TargetKind::Float)], true));
    p
}

#[test]
fn triangle() {
    let p = build(
        "attribute vec2 pos; void main() { gl_Position = vec4(pos, 0.0, 1.0); }",
        "precision mediump float; uniform vec4 color; void main() { gl_FragColor = color; }",
        false,
    );
    assert_eq!(p.attributes.len(), 1);
    assert_eq!(p.attributes[0].location, 0);
    assert_eq!(p.uniforms.len(), 1);
    assert_eq!(p.uniforms[0].name, "color");
    assert_eq!(p.uniforms[0].targets[0].stage, Stage::Fragment);
}

#[test]
fn get_webgl_cube() {
    // The spinning cube of get.webgl.org (shape, not verbatim).
    build(
        "uniform mat4 u_modelViewProjMatrix; uniform mat4 u_normalMatrix; uniform vec3 lightDir;
         attribute vec3 vNormal; attribute vec4 vTexCoord; attribute vec4 vPosition;
         varying float v_Dot; varying vec2 v_texCoord;
         void main() {
           gl_Position = u_modelViewProjMatrix * vPosition;
           v_texCoord = vTexCoord.st;
           vec4 transNormal = u_normalMatrix * vec4(vNormal, 1);
           v_Dot = max(dot(transNormal.xyz, lightDir), 0.0);
         }",
        "precision mediump float; uniform sampler2D sampler2d; varying float v_Dot; varying vec2 v_texCoord;
         void main() {
           vec2 texCoord = vec2(v_texCoord.s, 1.0 - v_texCoord.t);
           vec4 color = texture2D(sampler2d, texCoord);
           color += vec4(0.1, 0.1, 0.1, 1);
           gl_FragColor = vec4(color.xyz * v_Dot, color.a);
         }",
        false,
    );
}

#[test]
fn language_features() {
    build(
        "#define N 4
         attribute vec3 p; uniform float w[N]; uniform bool flip; uniform mat3 m;
         struct L { vec3 dir; float k; }; uniform L lights[2];
         varying vec3 col; varying mat2 vm;
         float sum(in float a[N]) { float s = 0.0; for (int i = 0; i < N; i++) { s += a[i]; } return s; }
         void bump(inout vec3 v, out float r) { v.xy *= 2.0; r = v.z; }
         void main() {
           vec3 q = m * p;
           float r;
           bump(q, r);
           q.zx = vec2(r, 1.0);
           int k = 0;
           k++;
           float t = flip ? -1.0 : 1.0;
           col = lights[0].dir * lights[1].k + vec3(sum(w)) * t + vec3(float(k));
           vm = mat2(1.0);
           mat4 big = mat4(m);
           gl_Position = big * vec4(q, 1.0);
           gl_PointSize = 1.0;
         }",
        "#extension GL_OES_standard_derivatives : enable
         precision highp float; varying vec3 col; varying mat2 vm;
         uniform samplerCube env; uniform sampler2D tex[2];
         vec4 shade(sampler2D s, vec2 uv) { return texture2D(s, uv); }
         void main() {
           vec3 n = normalize(cross(dFdx(col), dFdy(col)));
           vec4 c = textureCube(env, n) + shade(tex[1], gl_FragCoord.xy) + texture2D(tex[0], vec2(0.5), 1.0);
           if (c.a < 0.1) discard;
           c.rgb = mix(c.rgb, vec3(1.0), 0.5) * vm[0].x;
           gl_FragColor = vec4(mod(c.rgb, 2.0), clamp(c.a, 0.0, 1.0));
           gl_FragColor.a = gl_FrontFacing ? 1.0 : 0.5;
         }",
        false,
    );
}

#[test]
fn glsl_es3() {
    let p = build(
        "#version 300 es
         layout(location = 0) in vec3 position; in uvec2 ids; flat out int vid; out vec2 uv;
         uniform Block { mat4 mvp; vec4 tint; } blk;
         void main() {
           vid = gl_VertexID + int(ids.x & 3u) + (5 >> 1) % 2;
           uv = position.xy;
           switch (vid) { case 0: case 1: uv *= 2.0; break; default: break; }
           gl_Position = blk.mvp * vec4(position, 1.0);
         }",
        "#version 300 es
         precision highp float; precision highp sampler2DArray;
         flat in int vid; in vec2 uv;
         uniform sampler2DArray arr; uniform highp isampler2D ints; uniform sampler2DShadow sh;
         layout(location = 0) out vec4 color;
         void main() {
           vec4 c = texture(arr, vec3(uv, 1.0)) + vec4(texelFetch(ints, ivec2(0), 0));
           c.x += texture(sh, vec3(uv, 0.5));
           c.y += float(textureSize(arr, 0).z);
           int i = 0;
           while (i < 3) { i++; if (i == vid) continue; }
           do { i--; } while (i > 0);
           color = c * float(vid) + vec4(inverse(mat2(2.0))[0], transpose(mat2(1.0))[1]);
         }",
        true,
    );
    assert_eq!(
        p.attributes
            .iter()
            .find(|a| a.name == "position")
            .map(|a| a.location),
        Some(0)
    );
    assert!(
        p.uniforms
            .iter()
            .any(|u| u.name == "Block.mvp" && u.block.is_some())
    );
    assert_eq!(p.blocks.len(), 1);
    assert_eq!(p.blocks[0].data_size, 80);
}

#[test]
fn errors_are_reported() {
    let opts = CompileOptions::default();
    let e = compile(
        "void main() { gl_FragColor = vec3(1.0); }",
        Stage::Fragment,
        &opts,
    )
    .unwrap_err();
    assert!(e.contains("ERROR: 0:1"), "{e}");
    let e = compile(
        "void main() { undefinedThing = 1.0; }",
        Stage::Fragment,
        &opts,
    )
    .unwrap_err();
    assert!(e.contains("undeclared identifier"), "{e}");
    assert!(compile("void main() { int x = 1.0; }", Stage::Vertex, &opts).is_err());
    assert!(compile("void main() {", Stage::Vertex, &opts).is_err());
    assert!(compile("void f(); void main() { f(); }", Stage::Vertex, &opts).is_err());
    assert!(compile("#version 300 es\nvoid main() {}", Stage::Vertex, &opts).is_err());
    assert!(
        compile(
            "uniform float u; void main() { u = 1.0; }",
            Stage::Vertex,
            &opts
        )
        .is_err()
    );
    // Deep nesting must not overflow the stack.
    let deep = format!(
        "void main() {{ float x = {}1.0{}; }}",
        "(".repeat(5000),
        ")".repeat(5000)
    );
    assert!(compile(&deep, Stage::Vertex, &opts).is_err());
}

#[test]
fn link_errors() {
    let opts = CompileOptions::default();
    let v = compile(
        "varying vec2 a; void main() { gl_Position = vec4(0.0); }",
        Stage::Vertex,
        &opts,
    )
    .unwrap();
    let f = compile(
        "precision mediump float; varying vec3 a; void main() { gl_FragColor = vec4(a, 1.0); }",
        Stage::Fragment,
        &opts,
    )
    .unwrap();
    assert!(link(&v, &f, &HashMap::new(), 16).is_err());
    let f = compile("precision mediump float; varying vec2 b; void main() { gl_FragColor = vec4(b, 0.0, 1.0); }", Stage::Fragment, &opts).unwrap();
    assert!(link(&v, &f, &HashMap::new(), 16).is_err());
}

#[test]
fn uniform_locations() {
    let p = build(
        "attribute vec4 p; uniform vec3 a[3]; struct S { float x; vec2 y[2]; }; uniform S s;
         void main() { gl_Position = p + vec4(a[2] + vec3(s.x, s.y[1]), 0.0); }",
        "precision mediump float; void main() { gl_FragColor = vec4(1.0); }",
        false,
    );
    let (i, e) = p.uniform_location("a[2]").unwrap();
    assert_eq!(e, 2);
    assert_eq!(p.uniforms[i].targets[0].stride, 16);
    assert_eq!(p.uniform_location("a").unwrap().1, 0);
    assert!(p.uniform_location("a[3]").is_none());
    let (i, _) = p.uniform_location("s.y[0]").unwrap();
    assert_eq!(p.uniforms[i].targets[0].offset, 32 + 48 + 8);
}
