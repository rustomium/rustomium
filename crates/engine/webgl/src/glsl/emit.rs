//! WGSL generation from the checked IR.
//!
//! Naming (all generated names are prefixed, so GLSL identifiers never
//! collide with WGSL keywords or each other): globals `g<N>` (private),
//! `c<N>` (const), `a<N>` (attribute), `v<N>` (varying), `o<N>` (fragment
//! output), uniforms are members `u<N>` of the storage struct `U`,
//! samplers `t<N>`/`s<N>` (`t<N>_<k>` for array elements), structs
//! `S_<name>` with fields `m<k>`, functions `f<N>_<name>`, locals `l<N>`,
//! parameters `p<N>`, temporaries `t_<N>`, helpers `_h_*`.

use std::collections::BTreeMap;
use std::fmt::Write;

use super::ir::*;
use super::types::*;

/// Program-wide layout information the emitter needs for one stage.
#[derive(Clone, Debug, Default)]
pub(crate) struct StageLayout {
    /// Binding of the uniform storage buffer (0 vertex, 1 fragment) if the
    /// stage has uniforms.
    pub(crate) uniform_binding: Option<u32>,
    /// Uniform globals in the storage struct, in order.
    pub(crate) uniforms: Vec<usize>,
    /// Texture binding of each used sampler leaf: (global, element).
    pub(crate) samplers: BTreeMap<(usize, Option<u32>), u32>,
}

pub(crate) struct Emitter<'m> {
    m: &'m Module,
    lay: &'m StageLayout,
    helpers: BTreeMap<String, String>,
    pre: Vec<String>,
    tmp: u32,
    /// Function being emitted.
    func: Option<usize>,
    indent: usize,
    errors: Vec<String>,
}

fn comp(c: u8) -> char {
    ['x', 'y', 'z', 'w'][c as usize]
}

/// Formats an f32 literal.
pub(crate) fn float_lit(v: f64) -> String {
    let f = v as f32;
    if f.is_nan() {
        return "bitcast<f32>(0x7fc00000u)".into();
    }
    if f.is_infinite() {
        return if f > 0.0 {
            "bitcast<f32>(0x7f800000u)".into()
        } else {
            "bitcast<f32>(0xff800000u)".into()
        };
    }
    let mut s = format!("{f:?}");
    if !s.contains(['.', 'e', 'E']) {
        s.push_str(".0");
    }
    if f < 0.0 || s.starts_with('-') {
        format!("({s}f)")
    } else {
        format!("{s}f")
    }
}

fn int_lit(v: i64) -> String {
    let v = v as i32;
    if v == i32::MIN {
        "i32(-2147483647 - 1)".into()
    } else if v < 0 {
        format!("({v}i)")
    } else {
        format!("{v}i")
    }
}

fn has_effects(e: &TExpr) -> bool {
    let mut eff = false;
    super::check::walk(e, &mut |x| {
        if matches!(
            x.kind,
            TK::Assign(..) | TK::IncDec { .. } | TK::Call(..) | TK::Builtin("modf", _)
        ) {
            eff = true;
        }
    });
    eff
}

impl<'m> Emitter<'m> {
    pub(crate) fn new(m: &'m Module, lay: &'m StageLayout) -> Self {
        Emitter {
            m,
            lay,
            helpers: BTreeMap::new(),
            pre: Vec::new(),
            tmp: 0,
            func: None,
            indent: 1,
            errors: Vec::new(),
        }
    }

    fn ty(&self, t: &Ty) -> String {
        t.wgsl(&self.m.structs)
    }

    fn fail(&mut self, msg: &str) -> String {
        self.errors.push(msg.to_string());
        "0".into()
    }

    fn fresh(&mut self) -> String {
        self.tmp += 1;
        format!("t_{}", self.tmp)
    }

    /// Hoists `s` into a `let` so it is evaluated once.
    fn hoist(&mut self, s: String) -> String {
        if s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return s;
        }
        let t = self.fresh();
        self.pre.push(format!("let {t} = {s};"));
        t
    }

    // ---- names ----

    fn global_name(&self, g: usize) -> String {
        let gl = &self.m.globals[g];
        match gl.kind {
            GKind::Uniform => format!("U.u{g}"),
            GKind::Attribute => format!("a{g}"),
            GKind::Varying => format!("v{g}"),
            GKind::FragOut => format!("o{g}"),
            GKind::Private => format!("g{g}"),
            GKind::Const => format!("c{g}"),
            GKind::Builtin(b) => builtin_name(b).into(),
        }
    }

    fn local_is_ptr(&self, l: usize) -> bool {
        let f = &self.m.funcs[self.func.expect("function")];
        matches!(f.locals[l].param, Some("out" | "inout"))
    }

    fn local_name(&self, l: usize) -> String {
        if self.local_is_ptr(l) {
            format!("(*p{l})")
        } else {
            format!("l{l}")
        }
    }

    // ---- module ----

    /// Emits everything except the entry point. Returns the WGSL and any
    /// unsupported-construct errors.
    pub(crate) fn module(mut self) -> (String, Vec<String>) {
        let m = self.m;
        let mut out = String::new();
        // Structs (all of them; unused ones are harmless).
        for s in &m.structs {
            let _ = writeln!(out, "struct S_{} {{", s.name);
            for (k, f) in s.fields.iter().enumerate() {
                let _ = writeln!(out, "    m{k}: {},", self.ty(&f.ty));
            }
            out.push_str("}\n");
        }
        // Uniforms.
        if let Some(b) = self.lay.uniform_binding {
            for s in m
                .structs
                .iter()
                .enumerate()
                .filter(|(i, _)| Ty::Struct(*i).has_bool(&m.structs))
            {
                let _ = writeln!(out, "struct SH_{} {{", s.1.name);
                for (k, f) in s.1.fields.iter().enumerate() {
                    let _ = writeln!(out, "    m{k}: {},", f.ty.wgsl_host(&m.structs));
                }
                out.push_str("}\n");
            }
            out.push_str("struct UB {\n");
            if m.stage == Stage::Vertex {
                // Written by the GL service: viewport correction
                // (scale x, scale y, offset x, offset y).
                out.push_str("    _vp: vec4<f32>,\n");
                // Written by the renderer: 1 / GL viewport width and
                // height (point sprites).
                out.push_str("    _ps: vec4<f32>,\n");
            }
            for &g in &self.lay.uniforms {
                let _ = writeln!(out, "    u{g}: {},", m.globals[g].ty.wgsl_host(&m.structs));
            }
            out.push_str("}\n");
            let _ = writeln!(out, "@group(0) @binding({b}) var<storage, read> U: UB;");
        }
        for (&(g, k), &b) in &self.lay.samplers {
            let gl = &m.globals[g];
            let st = match &gl.ty {
                Ty::Sampler(s) => *s,
                Ty::Array(e, _) => match **e {
                    Ty::Sampler(s) => s,
                    _ => continue,
                },
                _ => continue,
            };
            let suffix = k.map(|k| format!("_{k}")).unwrap_or_default();
            let _ = writeln!(
                out,
                "@group(0) @binding({b}) var t{g}{suffix}: {};",
                st.wgsl_texture()
            );
            let _ = writeln!(
                out,
                "@group(0) @binding({}) var s{g}{suffix}: {};",
                b + 1,
                if st.shadow {
                    "sampler_comparison"
                } else {
                    "sampler"
                }
            );
        }
        // Globals.
        for (g, gl) in m.globals.iter().enumerate() {
            if !m.used_globals.contains(&g) {
                continue;
            }
            match gl.kind {
                GKind::Uniform => {}
                GKind::Const => match gl.value {
                    Some(v) if gl.ty.is_scalar() => {
                        let lit = self.lit(v);
                        let _ = writeln!(out, "const c{g}: {} = {lit};", self.ty(&gl.ty));
                    }
                    _ => {
                        let _ = writeln!(out, "var<private> c{g}: {};", self.ty(&gl.ty));
                    }
                },
                GKind::Builtin(b) => {
                    let _ = writeln!(
                        out,
                        "var<private> {}: {};",
                        builtin_name(b),
                        self.ty(&gl.ty)
                    );
                }
                _ => {
                    let _ = writeln!(
                        out,
                        "var<private> {}: {};",
                        self.global_name(g),
                        self.ty(&gl.ty)
                    );
                }
            }
        }
        // Global initializers run at the start of main.
        let mut init = String::new();
        self.func = None;
        for (g, gl) in m.globals.iter().enumerate() {
            if !m.used_globals.contains(&g) {
                continue;
            }
            if gl.kind == GKind::Const && gl.value.is_some() && gl.ty.is_scalar() {
                continue;
            }
            if let Some(e) = &gl.init {
                let v = self.expr(e);
                for p in self.pre.drain(..) {
                    let _ = writeln!(init, "    {p}");
                }
                let _ = writeln!(init, "    {} = {v};", self.global_name(g));
            }
        }
        // Functions.
        let mut fns = String::new();
        for &f in &m.reachable {
            self.function(f, &mut fns);
        }
        let _ = writeln!(fns, "fn init_globals() {{\n{init}}}");
        for h in self.helpers.values() {
            out.push_str(h);
        }
        out.push_str(&fns);
        (out, self.errors)
    }

    fn function(&mut self, f: usize, out: &mut String) {
        let m = self.m;
        let func = &m.funcs[f];
        self.func = Some(f);
        self.tmp = 0;
        let mut params = Vec::new();
        let mut prologue = String::new();
        for &l in &func.params {
            let lo = &func.locals[l];
            match (&lo.ty, lo.param) {
                (Ty::Sampler(s), _) => {
                    params.push(format!("pt{l}: {}", s.wgsl_texture()));
                    params.push(format!(
                        "ps{l}: {}",
                        if s.shadow {
                            "sampler_comparison"
                        } else {
                            "sampler"
                        }
                    ));
                }
                (t, Some("out" | "inout")) => {
                    params.push(format!("p{l}: ptr<function, {}>", self.ty(t)))
                }
                (t, _) => {
                    params.push(format!("p{l}: {}", self.ty(t)));
                    let _ = writeln!(prologue, "    var l{l}: {} = p{l};", self.ty(t));
                }
            }
        }
        let ret = if func.ret == Ty::Void {
            String::new()
        } else {
            format!(" -> {}", self.ty(&func.ret))
        };
        let _ = writeln!(out, "fn {}({}){ret} {{", func.mangled, params.join(", "));
        out.push_str(&prologue);
        let mut body = String::new();
        self.indent = 1;
        for s in func.body.as_deref().unwrap_or(&[]) {
            self.stmt(s, &mut body);
        }
        out.push_str(&body);
        // WGSL requires a return at the end of non-void functions even when
        // every GLSL path returns (the checker accepts falling off the end,
        // whose value is undefined).
        if func.ret != Ty::Void {
            let _ = writeln!(out, "    return {};", self.zero(&func.ret));
        }
        out.push_str("}\n");
        self.func = None;
    }

    fn zero(&self, t: &Ty) -> String {
        format!("{}()", self.ty(t))
    }

    fn lit(&self, c: Const) -> String {
        match c {
            Const::Bool(b) => b.to_string(),
            Const::Int(v) => int_lit(v),
            Const::Uint(v) => format!("{}u", v as u32),
            Const::Float(f) => float_lit(f),
        }
    }

    // ---- statements ----

    fn line(&self, out: &mut String, s: &str) {
        for _ in 0..self.indent {
            out.push_str("    ");
        }
        out.push_str(s);
        out.push('\n');
    }

    fn flush_pre(&mut self, out: &mut String) {
        let pre = std::mem::take(&mut self.pre);
        for p in pre {
            self.line(out, &p);
        }
    }

    fn block(&mut self, s: &TStmt, out: &mut String) {
        self.indent += 1;
        match &s.kind {
            SK::Block(b) => {
                for s in b {
                    self.stmt(s, out);
                }
            }
            _ => self.stmt(s, out),
        }
        self.indent -= 1;
    }

    fn stmt(&mut self, s: &TStmt, out: &mut String) {
        match &s.kind {
            SK::Decl(vars) => {
                for (l, init) in vars {
                    let f = &self.m.funcs[self.func.expect("function")];
                    let lo = &f.locals[*l];
                    let ty = self.ty(&lo.ty);
                    let is_const = lo.is_const;
                    match init {
                        Some(e) => {
                            let v = self.expr(e);
                            self.flush_pre(out);
                            let kw = if is_const { "let" } else { "var" };
                            self.line(out, &format!("{kw} l{l}: {ty} = {v};"));
                        }
                        None => self.line(out, &format!("var l{l}: {ty};")),
                    }
                }
            }
            SK::Expr(e) => {
                self.expr_stmt(e);
                self.flush_pre(out);
            }
            SK::Block(b) => {
                self.line(out, "{");
                self.indent += 1;
                for s in b {
                    self.stmt(s, out);
                }
                self.indent -= 1;
                self.line(out, "}");
            }
            SK::If(c, t, e) => {
                let c = self.expr(c);
                self.flush_pre(out);
                self.line(out, &format!("if ({c}) {{"));
                self.block(t, out);
                if let Some(e) = e {
                    self.line(out, "} else {");
                    self.block(e, out);
                }
                self.line(out, "}");
            }
            SK::For {
                init,
                cond,
                update,
                body,
            } => {
                self.line(out, "{");
                self.indent += 1;
                self.stmt(init, out);
                self.line(out, "loop {");
                self.indent += 1;
                if let Some(c) = cond {
                    let c = self.expr(c);
                    self.flush_pre(out);
                    self.line(out, &format!("if (!({c})) {{ break; }}"));
                }
                self.block_inline(body, out);
                if let Some(u) = update {
                    self.line(out, "continuing {");
                    self.indent += 1;
                    self.expr_stmt(u);
                    self.flush_pre(out);
                    self.indent -= 1;
                    self.line(out, "}");
                }
                self.indent -= 1;
                self.line(out, "}");
                self.indent -= 1;
                self.line(out, "}");
            }
            SK::While(c, body) => {
                self.line(out, "loop {");
                self.indent += 1;
                let c = self.expr(c);
                self.flush_pre(out);
                self.line(out, &format!("if (!({c})) {{ break; }}"));
                self.block_inline(body, out);
                self.indent -= 1;
                self.line(out, "}");
            }
            SK::DoWhile(body, c) => {
                self.line(out, "loop {");
                self.indent += 1;
                self.block_inline(body, out);
                self.line(out, "continuing {");
                self.indent += 1;
                let c = self.expr(c);
                self.flush_pre(out);
                self.line(out, &format!("break if !({c});"));
                self.indent -= 1;
                self.line(out, "}");
                self.indent -= 1;
                self.line(out, "}");
            }
            SK::Switch(sel, groups) => {
                let sel = self.expr(sel);
                self.flush_pre(out);
                self.line(out, &format!("switch ({sel}) {{"));
                self.indent += 1;
                let mut has_default = false;
                for (labels, default, body) in groups {
                    let mut ls: Vec<String> = labels
                        .iter()
                        .map(|l| match l.kind {
                            TK::Lit(c) => self.lit(c),
                            _ => {
                                let mut e = Emitter::new(self.m, self.lay);
                                e.func = self.func;
                                e.expr(l)
                            }
                        })
                        .collect();
                    if *default {
                        ls.push("default".into());
                        has_default = true;
                    }
                    self.line(out, &format!("case {}: {{", ls.join(", ")));
                    self.indent += 1;
                    for s in body {
                        self.stmt(s, out);
                    }
                    self.indent -= 1;
                    self.line(out, "}");
                }
                if !has_default {
                    self.line(out, "default: {}");
                }
                self.indent -= 1;
                self.line(out, "}");
            }
            SK::Break => self.line(out, "break;"),
            SK::Continue => self.line(out, "continue;"),
            SK::Discard => self.line(out, "discard;"),
            SK::Return(e) => match e {
                Some(e) => {
                    let v = self.expr(e);
                    self.flush_pre(out);
                    self.line(out, &format!("return {v};"));
                }
                None => self.line(out, "return;"),
            },
        }
    }

    fn block_inline(&mut self, s: &TStmt, out: &mut String) {
        match &s.kind {
            SK::Block(b) => {
                for s in b {
                    self.stmt(s, out);
                }
            }
            _ => self.stmt(s, out),
        }
    }

    /// An expression used as a statement: assignments and increments become
    /// WGSL assignment statements; other values are discarded.
    fn expr_stmt(&mut self, e: &TExpr) {
        match &e.kind {
            TK::Assign(op, l, r) => {
                let r = self.expr(r);
                self.assign(*op, l, r);
            }
            TK::IncDec { inc, e: x, .. } => {
                let one = self.one(&x.ty);
                self.assign(Some(if *inc { "+" } else { "-" }), x, one);
            }
            TK::Comma(a, b) => {
                self.expr_stmt(a);
                self.expr_stmt(b);
            }
            TK::Call(..) => {
                let v = self.expr(e);
                if e.ty == Ty::Void {
                    if !v.is_empty() {
                        self.pre.push(format!("{v};"));
                    }
                } else {
                    self.pre.push(format!("_ = {v};"));
                }
            }
            TK::Lit(_) | TK::Var(_) => {}
            _ => {
                let v = self.expr(e);
                if has_effects(e) && e.ty != Ty::Void {
                    self.pre.push(format!("_ = {v};"));
                }
            }
        }
    }

    fn one(&self, t: &Ty) -> String {
        let s = match t.scalar() {
            Some(Scalar::Int) => "1i",
            Some(Scalar::Uint) => "1u",
            _ => "1.0f",
        };
        match t {
            Ty::Vec(..) => format!("{}({s})", self.ty(t)),
            Ty::Mat(c, r) => {
                let col = format!("vec{r}<f32>(1.0f)");
                format!("{}({})", self.ty(t), vec![col; *c as usize].join(", "))
            }
            _ => s.into(),
        }
    }

    /// Emits `lhs (op)= rhs` into the prelude.
    fn assign(&mut self, op: Option<&'static str>, lhs: &TExpr, rhs: String) {
        // Value to store.
        let needs_lowering = match op {
            None => false,
            Some(o) => {
                matches!(o, "<<" | ">>" | "&" | "|" | "^")
                    || matches!(lhs.ty, Ty::Mat(..))
                    || matches!(lhs.kind, TK::Swizzle(_, ref c) if c.len() > 1)
            }
        };
        if let TK::Swizzle(base, comps) = &lhs.kind
            && comps.len() > 1
        {
            let value = match op {
                None => rhs,
                Some(o) => {
                    let cur = self.expr(lhs);
                    self.binary_str(o, &lhs.ty, cur, &lhs.ty, rhs, &lhs.ty)
                }
            };
            let t = self.hoist(value);
            let b = self.lvalue(base);
            for (i, c) in comps.iter().enumerate() {
                self.pre
                    .push(format!("{b}.{} = {t}.{};", comp(*c), comp(i as u8)));
            }
            return;
        }
        let l = self.lvalue(lhs);
        match op {
            None => self.pre.push(format!("{l} = {rhs};")),
            Some(o) if needs_lowering => {
                let r_ty = lhs.ty.clone();
                let v = self.binary_str(o, &lhs.ty, l.clone(), &r_ty, rhs, &lhs.ty);
                self.pre.push(format!("{l} = {v};"));
            }
            Some(o) => self.pre.push(format!("{l} {o}= {rhs};")),
        }
    }

    fn lvalue(&mut self, e: &TExpr) -> String {
        match &e.kind {
            TK::Var(VarRef::Global(g)) => self.global_name(*g),
            TK::Var(VarRef::Local(l)) => self.local_name(*l),
            TK::Index(b, i) => {
                let b = self.lvalue(b);
                let i = self.expr(i);
                format!("{b}[{i}]")
            }
            TK::Field(b, k) => {
                let b = self.lvalue(b);
                format!("{b}.m{k}")
            }
            TK::Swizzle(b, c) if c.len() == 1 => {
                let b = self.lvalue(b);
                format!("{b}.{}", comp(c[0]))
            }
            _ => self.fail("unsupported assignment target"),
        }
    }

    // ---- expressions ----

    /// Emits `e` with its preludes captured separately.
    fn capture(&mut self, e: &TExpr) -> (String, Vec<String>) {
        let saved = std::mem::take(&mut self.pre);
        let v = self.expr(e);
        let pre = std::mem::replace(&mut self.pre, saved);
        (v, pre)
    }

    pub(crate) fn expr(&mut self, e: &TExpr) -> String {
        match &e.kind {
            TK::Lit(c) => self.lit(*c),
            TK::Var(VarRef::Global(g)) => {
                let gl = &self.m.globals[*g];
                if gl.kind == GKind::Uniform && gl.ty.has_bool(&self.m.structs) {
                    let n = self.global_name(*g);
                    return self.host_to_value(&gl.ty.clone(), n);
                }
                if gl.kind == GKind::Const
                    && gl.ty.is_scalar()
                    && let Some(v) = gl.value
                {
                    return self.lit(v);
                }
                self.global_name(*g)
            }
            TK::Var(VarRef::Local(l)) => self.local_name(*l),
            TK::Index(b, i) => {
                let bs = self.expr(b);
                let is = self.expr(i);
                format!("{bs}[{is}]")
            }
            TK::Field(b, k) => {
                let bs = self.expr(b);
                format!("{bs}.m{k}")
            }
            TK::Swizzle(b, c) => {
                let bs = self.expr(b);
                let s: String = c.iter().map(|&k| comp(k)).collect();
                format!("{bs}.{s}")
            }
            TK::Unary(op, x) => {
                let xs = self.expr(x);
                match *op {
                    "-" => format!("(-{xs})"),
                    "!" => format!("(!{xs})"),
                    _ => format!("(~{xs})"),
                }
            }
            TK::Binary(op, a, b) if *op == "&&" || *op == "||" => {
                let av = self.expr(a);
                let (bv, bpre) = self.capture(b);
                if bpre.is_empty() {
                    return format!("({av} {op} {bv})");
                }
                let t = self.fresh();
                self.pre.push(format!("var {t}: bool = {av};"));
                let cond = if *op == "&&" {
                    t.clone()
                } else {
                    format!("!{t}")
                };
                let mut body = String::new();
                for p in bpre {
                    body.push_str(&p);
                    body.push(' ');
                }
                self.pre
                    .push(format!("if ({cond}) {{ {body}{t} = {bv}; }}"));
                t
            }
            TK::Binary(op, a, b) => {
                let av = self.expr(a);
                let bv = self.expr(b);
                self.binary_str(op, &a.ty, av, &b.ty, bv, &e.ty)
            }
            TK::Assign(op, l, r) => {
                let rv = self.expr(r);
                self.assign(*op, l, rv);
                self.expr(l)
            }
            TK::IncDec { inc, post, e: x } => {
                let one = self.one(&x.ty);
                if *post {
                    let cur = self.expr(x);
                    let t = self.fresh();
                    self.pre.push(format!("let {t} = {cur};"));
                    self.assign(Some(if *inc { "+" } else { "-" }), x, one);
                    t
                } else {
                    self.assign(Some(if *inc { "+" } else { "-" }), x, one);
                    self.expr(x)
                }
            }
            TK::Ternary(c, a, b) => {
                let cv = self.expr(c);
                let (av, apre) = self.capture(a);
                let (bv, bpre) = self.capture(b);
                if apre.is_empty()
                    && bpre.is_empty()
                    && e.ty.is_scalar_or_vec()
                    && !has_effects(a)
                    && !has_effects(b)
                {
                    return format!("select({bv}, {av}, {cv})");
                }
                let t = self.fresh();
                let ty = self.ty(&e.ty);
                self.pre.push(format!("var {t}: {ty};"));
                self.pre.push(format!(
                    "if ({cv}) {{ {} {t} = {av}; }} else {{ {} {t} = {bv}; }}",
                    apre.join(" "),
                    bpre.join(" ")
                ));
                t
            }
            TK::Comma(a, b) => {
                self.expr_stmt(a);
                self.expr(b)
            }
            TK::Call(f, args) => self.call(*f, args, &e.ty),
            TK::Builtin(name, args) => self.builtin(name, args, &e.ty),
            TK::Construct(args) => self.construct(&e.ty, args),
        }
    }

    fn host_to_value(&mut self, ty: &Ty, v: String) -> String {
        match ty {
            Ty::Scalar(Scalar::Bool) => format!("({v} != 0u)"),
            Ty::Vec(Scalar::Bool, n) => format!("({v} != vec{n}<u32>(0u))"),
            Ty::Struct(id) if ty.has_bool(&self.m.structs) => {
                let s = &self.m.structs[*id];
                let name = format!("_h_cvt_{}", s.name);
                if !self.helpers.contains_key(&name) {
                    self.helpers.insert(name.clone(), String::new());
                    let mut fields = Vec::new();
                    let s = s.clone();
                    for (k, f) in s.fields.iter().enumerate() {
                        fields.push(self.host_to_value(&f.ty, format!("h.m{k}")));
                    }
                    let code = format!(
                        "fn {name}(h: SH_{}) -> S_{} {{ return S_{}({}); }}\n",
                        s.name,
                        s.name,
                        s.name,
                        fields.join(", ")
                    );
                    self.helpers.insert(name.clone(), code);
                }
                format!("{name}({v})")
            }
            Ty::Array(el, n) if ty.has_bool(&self.m.structs) => {
                let host = ty.wgsl_host(&self.m.structs);
                let real = self.ty(ty);
                let name = format!("_h_cvt_{}", sanitize(&real));
                if !self.helpers.contains_key(&name) {
                    self.helpers.insert(name.clone(), String::new());
                    let conv = self.host_to_value(el, "h[i]".into());
                    let code = format!(
                        "fn {name}(h: {host}) -> {real} {{ var r: {real}; for (var i = 0u; i < {n}u; i++) {{ r[i] = {conv}; }} return r; }}\n"
                    );
                    self.helpers.insert(name.clone(), code);
                }
                format!("{name}({v})")
            }
            _ => v,
        }
    }

    fn splat(&self, target: &Ty, v: String, ty: &Ty) -> String {
        if ty.is_scalar() && target.is_vec() {
            format!("{}({v})", self.ty(target))
        } else {
            v
        }
    }

    fn helper(&mut self, name: String, code: impl FnOnce(&mut Self) -> String) -> String {
        if !self.helpers.contains_key(&name) {
            self.helpers.insert(name.clone(), String::new());
            let c = code(self);
            self.helpers.insert(name.clone(), c);
        }
        name
    }

    fn eq(&mut self, ty: &Ty, a: String, b: String) -> String {
        match ty {
            Ty::Scalar(_) => format!("({a} == {b})"),
            Ty::Vec(..) => format!("all({a} == {b})"),
            _ => {
                let t = self.ty(ty);
                let ty2 = ty.clone();
                let name = self.helper(format!("_h_eq_{}", sanitize(&t)), |s| {
                    let body = match &ty2 {
                        Ty::Mat(c, _) => (0..*c).map(|i| format!("all(a[{i}] == b[{i}])")).collect::<Vec<_>>().join(" && "),
                        Ty::Struct(id) => {
                            let fields = s.m.structs[*id].fields.clone();
                            let parts: Vec<String> = fields.iter().enumerate().map(|(k, f)| s.eq(&f.ty, format!("a.m{k}"), format!("b.m{k}"))).collect();
                            if parts.is_empty() { "true".into() } else { parts.join(" && ") }
                        }
                        Ty::Array(el, n) => {
                            let inner = s.eq(el, "a[i]".into(), "b[i]".into());
                            return format!("fn _h_eq_{}(a: {t}, b: {t}) -> bool {{ for (var i = 0u; i < {n}u; i++) {{ if (!({inner})) {{ return false; }} }} return true; }}\n", sanitize(&t));
                        }
                        _ => "false".into(),
                    };
                    format!("fn _h_eq_{}(a: {t}, b: {t}) -> bool {{ return {body}; }}\n", sanitize(&t))
                });
                format!("{name}({a}, {b})")
            }
        }
    }

    fn binary_str(&mut self, op: &str, at: &Ty, a: String, bt: &Ty, b: String, rt: &Ty) -> String {
        match op {
            "==" => self.eq(at, a, b),
            "!=" => {
                let e = self.eq(at, a, b);
                format!("(!{e})")
            }
            "^^" => format!("({a} != {b})"),
            "<<" | ">>" => {
                let n = at.comps();
                let b = if bt.scalar() == Some(Scalar::Uint) {
                    b
                } else if bt.is_scalar() {
                    format!("u32({b})")
                } else {
                    format!("vec{}<u32>({b})", bt.comps())
                };
                let b = if at.is_vec() && bt.is_scalar() {
                    format!("vec{n}<u32>({b})")
                } else {
                    b
                };
                format!("({a} {op} {b})")
            }
            "&" | "|" | "^" => {
                let a = self.splat(rt, a, at);
                let b = self.splat(rt, b, bt);
                format!("({a} {op} {b})")
            }
            "/" if matches!(at, Ty::Mat(..)) || matches!(bt, Ty::Mat(..)) => {
                self.mat_cw(op, at, a, bt, b, rt)
            }
            "+" | "-"
                if (matches!(at, Ty::Mat(..)) && bt.is_scalar())
                    || (at.is_scalar() && matches!(bt, Ty::Mat(..))) =>
            {
                self.mat_cw(op, at, a, bt, b, rt)
            }
            _ => format!("({a} {op} {b})"),
        }
    }

    /// Component-wise matrix operation through a helper.
    fn mat_cw(&mut self, op: &str, at: &Ty, a: String, bt: &Ty, b: String, rt: &Ty) -> String {
        let Ty::Mat(c, _) = rt else {
            return self.fail("bad matrix operation");
        };
        let c = *c;
        let (ta, tb, tr) = (self.ty(at), self.ty(bt), self.ty(rt));
        let a_mat = matches!(at, Ty::Mat(..));
        let b_mat = matches!(bt, Ty::Mat(..));
        let opn = match op {
            "+" => "add",
            "-" => "sub",
            "*" => "mul",
            _ => "div",
        };
        let name = format!("_h_m{opn}_{}_{}", sanitize(&ta), sanitize(&tb));
        let op = op.to_string();
        let name = self.helper(name.clone(), |_| {
            let cols: Vec<String> = (0..c)
                .map(|i| {
                    let x = if a_mat { format!("a[{i}]") } else { "a".into() };
                    let y = if b_mat { format!("b[{i}]") } else { "b".into() };
                    format!("{x} {op} {y}")
                })
                .collect();
            format!(
                "fn {name}(a: {ta}, b: {tb}) -> {tr} {{ return {tr}({}); }}\n",
                cols.join(", ")
            )
        });
        format!("{name}({a}, {b})")
    }

    fn call(&mut self, f: usize, args: &[TExpr], ret: &Ty) -> String {
        let func = &self.m.funcs[f];
        let mangled = func.mangled.clone();
        let quals = func.param_quals.clone();
        let mut out_args = Vec::new();
        let mut copy_back = Vec::new();
        for (a, q) in args.iter().zip(&quals) {
            if let Ty::Sampler(_) = a.ty {
                let (t, s) = self.sampler(a);
                out_args.push(t);
                out_args.push(s);
                continue;
            }
            match *q {
                "out" | "inout" => {
                    let t = self.fresh();
                    let ty = self.ty(&a.ty);
                    if *q == "inout" {
                        let v = self.expr(a);
                        self.pre.push(format!("var {t}: {ty} = {v};"));
                    } else {
                        self.pre.push(format!("var {t}: {ty};"));
                    }
                    out_args.push(format!("&{t}"));
                    copy_back.push((a, t));
                }
                _ => out_args.push(self.expr(a)),
            }
        }
        let call = format!("{mangled}({})", out_args.join(", "));
        if copy_back.is_empty() {
            return call;
        }
        let result = if *ret == Ty::Void {
            self.pre.push(format!("{call};"));
            String::new()
        } else {
            let r = self.fresh();
            self.pre.push(format!("let {r} = {call};"));
            r
        };
        for (a, t) in copy_back {
            self.assign(None, a, t);
        }
        result
    }

    /// The texture and sampler names of a sampler expression.
    fn sampler(&mut self, e: &TExpr) -> (String, String) {
        match &e.kind {
            TK::Var(VarRef::Global(g)) => (format!("t{g}"), format!("s{g}")),
            TK::Var(VarRef::Local(l)) => (format!("pt{l}"), format!("ps{l}")),
            TK::Index(b, i) => match (&b.kind, &i.kind) {
                (TK::Var(VarRef::Global(g)), TK::Lit(c)) => {
                    let k = c.as_i64().unwrap_or(0);
                    (format!("t{g}_{k}"), format!("s{g}_{k}"))
                }
                _ => {
                    let f = self.fail("unsupported sampler expression");
                    (f.clone(), f)
                }
            },
            _ => {
                let f = self.fail("unsupported sampler expression");
                (f.clone(), f)
            }
        }
    }

    fn construct(&mut self, ty: &Ty, args: &[TExpr]) -> String {
        let tn = self.ty(ty);
        match ty {
            Ty::Struct(_) | Ty::Array(..) => {
                let a: Vec<String> = args.iter().map(|a| self.expr(a)).collect();
                format!("{tn}({})", a.join(", "))
            }
            Ty::Scalar(s) => {
                let a = &args[0];
                let v = self.expr(a);
                let v = match &a.ty {
                    Ty::Vec(..) => format!("{v}.x"),
                    Ty::Mat(..) => format!("{v}[0].x"),
                    _ => v,
                };
                if a.ty.scalar() == Some(*s) && !matches!(a.ty, Ty::Mat(..) | Ty::Vec(..)) {
                    v
                } else {
                    format!("{tn}({v})")
                }
            }
            Ty::Vec(s, n) => {
                let (s, n) = (*s, *n);
                if args.len() == 1 {
                    let a = &args[0];
                    let v = self.expr(a);
                    return match &a.ty {
                        Ty::Scalar(k) => {
                            let v = if *k == s {
                                v
                            } else {
                                format!("{}({v})", s.wgsl())
                            };
                            format!("{tn}({v})")
                        }
                        Ty::Vec(_, m) if *m == n => format!("{tn}({v})"),
                        Ty::Vec(_, _) => {
                            let sw: String = (0..n).map(comp).collect();
                            format!("{tn}({v}.{sw})")
                        }
                        _ => {
                            let comps = self.components(v, &a.ty, s);
                            format!("{tn}({})", comps[..n as usize].join(", "))
                        }
                    };
                }
                // Fast path: same scalar kind, no matrices, exact count.
                let total: usize = args.iter().map(|a| a.ty.comps() as usize).sum();
                if total == n as usize
                    && args
                        .iter()
                        .all(|a| a.ty.scalar() == Some(s) && !matches!(a.ty, Ty::Mat(..)))
                {
                    let a: Vec<String> = args.iter().map(|a| self.expr(a)).collect();
                    return format!("{tn}({})", a.join(", "));
                }
                let mut comps = Vec::new();
                for a in args {
                    let v = self.expr(a);
                    let need = n as usize - comps.len();
                    if need == 0 {
                        break;
                    }
                    if a.ty.scalar() == Some(s) && a.ty.is_vec() && a.ty.comps() as usize <= need {
                        // Whole vector: keep as one argument (counts as its
                        // components).
                        for _ in 0..a.ty.comps() {
                            comps.push(String::new());
                        }
                        let k = comps.len() - a.ty.comps() as usize;
                        comps[k] = v;
                        continue;
                    }
                    let cs = self.components(v, &a.ty, s);
                    comps.extend(cs.into_iter().take(need));
                }
                let parts: Vec<String> = comps.into_iter().filter(|c| !c.is_empty()).collect();
                format!("{tn}({})", parts.join(", "))
            }
            Ty::Mat(c, r) => {
                let (c, r) = (*c, *r);
                if args.len() == 1 {
                    let a = &args[0];
                    let v = self.expr(a);
                    match &a.ty {
                        Ty::Scalar(_) => {
                            let v = if a.ty == Ty::FLOAT {
                                v
                            } else {
                                format!("f32({v})")
                            };
                            let name = self.helper(format!("_h_diag_{c}x{r}"), |_| {
                                let cols: Vec<String> = (0..c)
                                    .map(|i| {
                                        let e: Vec<String> = (0..r).map(|j| if i == j { "s".into() } else { "0.0f".into() }).collect();
                                        format!("vec{r}<f32>({})", e.join(", "))
                                    })
                                    .collect();
                                format!("fn _h_diag_{c}x{r}(s: f32) -> mat{c}x{r}<f32> {{ return mat{c}x{r}<f32>({}); }}\n", cols.join(", "))
                            });
                            return format!("{name}({v})");
                        }
                        Ty::Mat(sc, sr) => {
                            let (sc, sr) = (*sc, *sr);
                            if sc == c && sr == r {
                                return v;
                            }
                            let name = self.helper(format!("_h_resize_{sc}x{sr}_{c}x{r}"), |_| {
                                let cols: Vec<String> = (0..c)
                                    .map(|i| {
                                        let e: Vec<String> = (0..r)
                                            .map(|j| {
                                                if i < sc && j < sr {
                                                    format!("m[{i}][{j}]")
                                                } else if i == j {
                                                    "1.0f".into()
                                                } else {
                                                    "0.0f".into()
                                                }
                                            })
                                            .collect();
                                        format!("vec{r}<f32>({})", e.join(", "))
                                    })
                                    .collect();
                                format!("fn _h_resize_{sc}x{sr}_{c}x{r}(m: mat{sc}x{sr}<f32>) -> mat{c}x{r}<f32> {{ return mat{c}x{r}<f32>({}); }}\n", cols.join(", "))
                            });
                            return format!("{name}({v})");
                        }
                        _ => {}
                    }
                }
                // Columns given as vectors.
                if args.len() == c as usize
                    && args.iter().all(|a| a.ty == Ty::Vec(Scalar::Float, r))
                {
                    let a: Vec<String> = args.iter().map(|a| self.expr(a)).collect();
                    return format!("{tn}({})", a.join(", "));
                }
                let mut comps = Vec::new();
                for a in args {
                    let v = self.expr(a);
                    comps.extend(self.components(v, &a.ty, Scalar::Float));
                }
                comps.truncate((c * r) as usize);
                format!("{tn}({})", comps.join(", "))
            }
            _ => self.fail("cannot construct this type"),
        }
    }

    /// Scalar component expressions of `v` (hoisted), converted to `to`.
    fn components(&mut self, v: String, ty: &Ty, to: Scalar) -> Vec<String> {
        let conv = |x: String, from: Option<Scalar>| {
            if from == Some(to) {
                x
            } else {
                format!("{}({x})", to.wgsl())
            }
        };
        match ty {
            Ty::Scalar(s) => vec![conv(v, Some(*s))],
            Ty::Vec(s, n) => {
                let t = self.hoist(v);
                (0..*n)
                    .map(|i| conv(format!("{t}.{}", comp(i)), Some(*s)))
                    .collect()
            }
            Ty::Mat(c, r) => {
                let t = self.hoist(v);
                let mut out = Vec::new();
                for i in 0..*c {
                    for j in 0..*r {
                        out.push(conv(format!("{t}[{i}][{j}]"), Some(Scalar::Float)));
                    }
                }
                out
            }
            _ => vec![self.fail("invalid constructor argument")],
        }
    }

    fn builtin(&mut self, name: &str, args: &[TExpr], rt: &Ty) -> String {
        let frag = self.m.stage == Stage::Fragment;
        if args.first().is_some_and(|a| a.ty.is_sampler()) {
            return self.texture(name, args, rt, frag);
        }
        let tys: Vec<Ty> = args.iter().map(|a| a.ty.clone()).collect();
        let mut v: Vec<String> = args.iter().map(|a| self.expr(a)).collect();
        let t0 = tys[0].clone();
        let simple = |n: &str, v: &[String]| format!("{n}({})", v.join(", "));
        match name {
            "radians" | "degrees" | "sin" | "cos" | "tan" | "asin" | "acos" | "exp" | "log"
            | "exp2" | "log2" | "sqrt" | "floor" | "ceil" | "fract" | "normalize" | "sinh"
            | "cosh" | "tanh" | "asinh" | "acosh" | "atanh" | "trunc" | "abs" | "sign" | "pow"
            | "length" | "distance" | "dot" | "cross" | "faceforward" | "reflect" | "refract"
            | "transpose" | "determinant" | "any" | "all" | "fwidth" => simple(name, &v),
            "inversesqrt" => simple("inverseSqrt", &v),
            "round" | "roundEven" => simple("round", &v),
            "dFdx" => simple("dpdx", &v),
            "dFdy" => simple("dpdy", &v),
            "atan" if v.len() == 2 => simple("atan2", &v),
            "atan" => simple("atan", &v),
            "min" | "max" => {
                v[1] = self.splat(&t0, v[1].clone(), &tys[1]);
                simple(name, &v)
            }
            "clamp" => {
                v[1] = self.splat(&t0, v[1].clone(), &tys[1]);
                v[2] = self.splat(&t0, v[2].clone(), &tys[2]);
                simple(name, &v)
            }
            "mix" if tys[2].is_bool_like() => format!("select({}, {}, {})", v[0], v[1], v[2]),
            "mix" => {
                v[2] = self.splat(&t0, v[2].clone(), &tys[2]);
                simple(name, &v)
            }
            "step" => {
                v[0] = self.splat(&tys[1], v[0].clone(), &tys[0]);
                simple(name, &v)
            }
            "smoothstep" => {
                v[0] = self.splat(&tys[2], v[0].clone(), &tys[0]);
                v[1] = self.splat(&tys[2], v[1].clone(), &tys[1]);
                simple(name, &v)
            }
            "mod" => {
                let y = self.splat(&t0, v[1].clone(), &tys[1]);
                let t = self.ty(&t0);
                let h = self.helper(format!("_h_mod_{}", sanitize(&t)), |_| {
                    format!(
                        "fn _h_mod_{}(x: {t}, y: {t}) -> {t} {{ return x - y * floor(x / y); }}\n",
                        sanitize(&t)
                    )
                });
                format!("{h}({}, {y})", v[0])
            }
            "modf" => {
                let r = self.fresh();
                self.pre.push(format!("let {r} = modf({});", v[0]));
                self.assign(None, &args[1], format!("{r}.whole"));
                format!("{r}.fract")
            }
            "isnan" | "isinf" => {
                let n = t0.comps();
                let u = if n == 1 {
                    "u32".to_string()
                } else {
                    format!("vec{n}<u32>")
                };
                let x = format!("(bitcast<{u}>({}) & {u}(0x7fffffffu))", v[0]);
                if name == "isnan" {
                    format!("({x} > {u}(0x7f800000u))")
                } else {
                    format!("({x} == {u}(0x7f800000u))")
                }
            }
            "floatBitsToInt" | "floatBitsToUint" | "intBitsToFloat" | "uintBitsToFloat" => {
                format!("bitcast<{}>({})", self.ty(rt), v[0])
            }
            "packSnorm2x16" => simple("pack2x16snorm", &v),
            "packUnorm2x16" => simple("pack2x16unorm", &v),
            "packHalf2x16" => simple("pack2x16float", &v),
            "unpackSnorm2x16" => simple("unpack2x16snorm", &v),
            "unpackUnorm2x16" => simple("unpack2x16unorm", &v),
            "unpackHalf2x16" => simple("unpack2x16float", &v),
            "lessThan" => format!("({} < {})", v[0], v[1]),
            "lessThanEqual" => format!("({} <= {})", v[0], v[1]),
            "greaterThan" => format!("({} > {})", v[0], v[1]),
            "greaterThanEqual" => format!("({} >= {})", v[0], v[1]),
            "equal" => format!("({} == {})", v[0], v[1]),
            "notEqual" => format!("({} != {})", v[0], v[1]),
            "not" => format!("(!{})", v[0]),
            "matrixCompMult" => {
                let (a, b) = (v[0].clone(), v[1].clone());
                self.mat_cw("*", &t0, a, &t0, b, &t0)
            }
            "outerProduct" => {
                let (Ty::Vec(_, c), Ty::Vec(_, r)) = (&tys[0], &tys[1]) else {
                    return self.fail("outerProduct");
                };
                let (rows, cols) = (*c, *r);
                let h = self.helper(format!("_h_outer_{rows}_{cols}"), |_| {
                    let colv: Vec<String> = (0..cols).map(|j| format!("c * r.{}", comp(j))).collect();
                    format!("fn _h_outer_{rows}_{cols}(c: vec{rows}<f32>, r: vec{cols}<f32>) -> mat{cols}x{rows}<f32> {{ return mat{cols}x{rows}<f32>({}); }}\n", colv.join(", "))
                });
                format!("{h}({}, {})", v[0], v[1])
            }
            "inverse" => {
                let Ty::Mat(n, _) = t0 else {
                    return self.fail("inverse");
                };
                let h = self.helper(format!("_h_inverse{n}"), |_| inverse_helper(n));
                format!("{h}({})", v[0])
            }
            _ => self.fail(&format!("unsupported built-in '{name}'")),
        }
    }

    fn texture(&mut self, name: &str, args: &[TExpr], rt: &Ty, frag: bool) -> String {
        let Ty::Sampler(st) = args[0].ty else {
            return self.fail("sampler");
        };
        let (t, s) = self.sampler(&args[0]);
        let v: Vec<String> = args[1..].iter().map(|a| self.expr(a)).collect();
        let arr = st.dim == SamplerDim::D2Array;
        // Splits a coordinate into (coords, layer) for array textures.
        let coords = |e: &mut Self, p: String, dims: u8| -> (String, Option<String>) {
            if arr {
                let p = e.hoist(p);
                (format!("{p}.xy"), Some(format!("i32(round({p}.z))")))
            } else {
                let _ = dims;
                (p, None)
            }
        };
        let proj = |e: &mut Self, p: String, pt: &Ty| -> String {
            let p = e.hoist(p);
            match pt.comps() {
                3 => format!("({p}.xy / {p}.z)"),
                _ => {
                    if st.dim == SamplerDim::D3 {
                        format!("({p}.xyz / {p}.w)")
                    } else {
                        format!("({p}.xy / {p}.w)")
                    }
                }
            }
        };
        let layer = |l: &Option<String>| l.as_ref().map(|l| format!(", {l}")).unwrap_or_default();
        if st.kind != Scalar::Float
            && !matches!(name, "texelFetch" | "texelFetchOffset" | "textureSize")
        {
            // Integer textures cannot be filtered: nearest texel load.
            let p = match name {
                "textureProj" | "textureProjLod" => proj(self, v[0].clone(), &args[1].ty),
                _ => v[0].clone(),
            };
            let lod = if matches!(name, "textureLod" | "textureLodOffset") {
                format!("i32({})", v[1])
            } else {
                "0i".into()
            };
            let tt = st.wgsl_texture();
            let h = match st.dim {
                SamplerDim::D2 | SamplerDim::Cube => self.helper(format!("_h_itex_{}", sanitize(&tt)), |_| {
                    format!("fn _h_itex_{}(t: {tt}, p: vec2<f32>, l: i32) -> vec4<{k}> {{ let d = vec2<i32>(textureDimensions(t, l)); let c = clamp(vec2<i32>(floor(p * vec2<f32>(d))), vec2<i32>(0), d - vec2<i32>(1)); return textureLoad(t, c, l); }}\n", sanitize(&tt), k = st.kind.wgsl())
                }),
                SamplerDim::D3 => self.helper(format!("_h_itex_{}", sanitize(&tt)), |_| {
                    format!("fn _h_itex_{}(t: {tt}, p: vec3<f32>, l: i32) -> vec4<{k}> {{ let d = vec3<i32>(textureDimensions(t, l)); let c = clamp(vec3<i32>(floor(p * vec3<f32>(d))), vec3<i32>(0), d - vec3<i32>(1)); return textureLoad(t, c, l); }}\n", sanitize(&tt), k = st.kind.wgsl())
                }),
                SamplerDim::D2Array => self.helper(format!("_h_itex_{}", sanitize(&tt)), |_| {
                    format!("fn _h_itex_{}(t: {tt}, p: vec3<f32>, l: i32) -> vec4<{k}> {{ let d = vec2<i32>(textureDimensions(t, l)); let c = clamp(vec2<i32>(floor(p.xy * vec2<f32>(d))), vec2<i32>(0), d - vec2<i32>(1)); let n = i32(textureNumLayers(t)); return textureLoad(t, c, clamp(i32(round(p.z)), 0, n - 1), l); }}\n", sanitize(&tt), k = st.kind.wgsl())
                }),
            };
            if st.dim == SamplerDim::Cube {
                return self.fail("integer cube textures are not supported");
            }
            return format!("{h}({t}, {p}, {lod})");
        }
        if st.shadow {
            // P carries the reference value in its last component.
            let p = self.hoist(v[0].clone());
            let (c, r) = match (st.dim, args[1].ty.comps()) {
                (SamplerDim::D2, 3) if name != "textureProj" => {
                    (format!("{p}.xy"), format!("{p}.z"))
                }
                (SamplerDim::D2, _) => (format!("({p}.xy / {p}.w)"), format!("({p}.z / {p}.w)")),
                (SamplerDim::Cube, _) => (format!("{p}.xyz"), format!("{p}.w")),
                _ => (format!("{p}.xy, i32(round({p}.z))"), format!("{p}.w")),
            };
            let off = if name == "textureOffset" {
                format!(", {}", v[1])
            } else {
                String::new()
            };
            return if frag && !matches!(name, "textureLod") {
                format!("textureSampleCompare({t}, {s}, {c}, {r}{off})")
            } else {
                format!("textureSampleCompareLevel({t}, {s}, {c}, {r}{off})")
            };
        }
        let level0 = "0.0f";
        match name {
            "texture2D" | "textureCube" | "texture" => {
                let (c, l) = coords(self, v[0].clone(), st.coord_dims());
                let l = layer(&l);
                if !frag {
                    format!("textureSampleLevel({t}, {s}, {c}{l}, {level0})")
                } else if v.len() == 2 {
                    format!("textureSampleBias({t}, {s}, {c}{l}, {})", v[1])
                } else {
                    format!("textureSample({t}, {s}, {c}{l})")
                }
            }
            "texture2DProj" | "textureProj" => {
                let c = proj(self, v[0].clone(), &args[1].ty);
                if !frag {
                    format!("textureSampleLevel({t}, {s}, {c}, {level0})")
                } else if v.len() == 2 {
                    format!("textureSampleBias({t}, {s}, {c}, {})", v[1])
                } else {
                    format!("textureSample({t}, {s}, {c})")
                }
            }
            "texture2DLod" | "texture2DLodEXT" | "textureCubeLod" | "textureCubeLodEXT"
            | "textureLod" => {
                let (c, l) = coords(self, v[0].clone(), st.coord_dims());
                format!("textureSampleLevel({t}, {s}, {c}{}, {})", layer(&l), v[1])
            }
            "texture2DProjLod" | "texture2DProjLodEXT" | "textureProjLod" => {
                let c = proj(self, v[0].clone(), &args[1].ty);
                format!("textureSampleLevel({t}, {s}, {c}, {})", v[1])
            }
            "texture2DGradEXT" | "textureCubeGradEXT" | "textureGrad" => {
                let (c, l) = coords(self, v[0].clone(), st.coord_dims());
                format!(
                    "textureSampleGrad({t}, {s}, {c}{}, {}, {})",
                    layer(&l),
                    v[1],
                    v[2]
                )
            }
            "textureGradOffset" => {
                let (c, l) = coords(self, v[0].clone(), st.coord_dims());
                format!(
                    "textureSampleGrad({t}, {s}, {c}{}, {}, {}, {})",
                    layer(&l),
                    v[1],
                    v[2],
                    v[3]
                )
            }
            "texture2DProjGradEXT" => {
                let c = proj(self, v[0].clone(), &args[1].ty);
                format!("textureSampleGrad({t}, {s}, {c}, {}, {})", v[1], v[2])
            }
            "textureOffset" => {
                let (c, l) = coords(self, v[0].clone(), st.coord_dims());
                let l = layer(&l);
                if !frag {
                    format!("textureSampleLevel({t}, {s}, {c}{l}, {level0}, {})", v[1])
                } else if v.len() == 3 {
                    format!("textureSampleBias({t}, {s}, {c}{l}, {}, {})", v[2], v[1])
                } else {
                    format!("textureSample({t}, {s}, {c}{l}, {})", v[1])
                }
            }
            "textureLodOffset" => {
                let (c, l) = coords(self, v[0].clone(), st.coord_dims());
                format!(
                    "textureSampleLevel({t}, {s}, {c}{}, {}, {})",
                    layer(&l),
                    v[1],
                    v[2]
                )
            }
            "texelFetch" | "texelFetchOffset" => {
                let p = if name == "texelFetchOffset" {
                    format!("({} + {})", v[0], v[2])
                } else {
                    v[0].clone()
                };
                if arr {
                    let p = self.hoist(p);
                    format!("textureLoad({t}, {p}.xy, {p}.z, {})", v[1])
                } else {
                    format!("textureLoad({t}, {p}, {})", v[1])
                }
            }
            "textureSize" => {
                let _ = rt;
                match st.dim {
                    SamplerDim::D2 | SamplerDim::Cube => {
                        format!("vec2<i32>(textureDimensions({t}, {}))", v[0])
                    }
                    SamplerDim::D3 => format!("vec3<i32>(textureDimensions({t}, {}))", v[0]),
                    SamplerDim::D2Array => format!(
                        "vec3<i32>(vec3<u32>(textureDimensions({t}, {}), textureNumLayers({t})))",
                        v[0]
                    ),
                }
            }
            _ => self.fail(&format!("unsupported texture function '{name}'")),
        }
    }
}

pub(crate) fn builtin_name(b: BuiltinVar) -> &'static str {
    match b {
        BuiltinVar::Position => "bi_Position",
        BuiltinVar::PointSize => "bi_PointSize",
        BuiltinVar::FragCoord => "bi_FragCoord",
        BuiltinVar::FrontFacing => "bi_FrontFacing",
        BuiltinVar::FragColor => "bi_FragColor",
        BuiltinVar::FragData => "bi_FragData",
        BuiltinVar::FragDepth => "bi_FragDepth",
        BuiltinVar::PointCoord => "bi_PointCoord",
        BuiltinVar::VertexId => "bi_VertexID",
        BuiltinVar::InstanceId => "bi_InstanceID",
    }
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn inverse_helper(n: u8) -> String {
    match n {
        2 => "fn _h_inverse2(m: mat2x2<f32>) -> mat2x2<f32> { let d = 1.0f / determinant(m); return mat2x2<f32>(vec2<f32>(m[1][1], -m[0][1]) * d, vec2<f32>(-m[1][0], m[0][0]) * d); }\n".into(),
        3 => "fn _h_inverse3(m: mat3x3<f32>) -> mat3x3<f32> {
    let a = m[0]; let b = m[1]; let c = m[2];
    let r0 = cross(b, c); let r1 = cross(c, a); let r2 = cross(a, b);
    let d = 1.0f / dot(r2, c);
    return transpose(mat3x3<f32>(r0 * d, r1 * d, r2 * d));
}\n"
        .into(),
        _ => "fn _h_inverse4(m: mat4x4<f32>) -> mat4x4<f32> {
    let a00 = m[0][0]; let a01 = m[0][1]; let a02 = m[0][2]; let a03 = m[0][3];
    let a10 = m[1][0]; let a11 = m[1][1]; let a12 = m[1][2]; let a13 = m[1][3];
    let a20 = m[2][0]; let a21 = m[2][1]; let a22 = m[2][2]; let a23 = m[2][3];
    let a30 = m[3][0]; let a31 = m[3][1]; let a32 = m[3][2]; let a33 = m[3][3];
    let b00 = a00 * a11 - a01 * a10; let b01 = a00 * a12 - a02 * a10;
    let b02 = a00 * a13 - a03 * a10; let b03 = a01 * a12 - a02 * a11;
    let b04 = a01 * a13 - a03 * a11; let b05 = a02 * a13 - a03 * a12;
    let b06 = a20 * a31 - a21 * a30; let b07 = a20 * a32 - a22 * a30;
    let b08 = a20 * a33 - a23 * a30; let b09 = a21 * a32 - a22 * a31;
    let b10 = a21 * a33 - a23 * a31; let b11 = a22 * a33 - a23 * a32;
    let det = b00 * b11 - b01 * b10 + b02 * b09 + b03 * b08 - b04 * b07 + b05 * b06;
    let d = 1.0f / det;
    return mat4x4<f32>(
        vec4<f32>(a11 * b11 - a12 * b10 + a13 * b09, a02 * b10 - a01 * b11 - a03 * b09, a31 * b05 - a32 * b04 + a33 * b03, a22 * b04 - a21 * b05 - a23 * b03) * d,
        vec4<f32>(a12 * b08 - a10 * b11 - a13 * b07, a00 * b11 - a02 * b08 + a03 * b07, a32 * b02 - a30 * b05 - a33 * b01, a20 * b05 - a22 * b02 + a23 * b01) * d,
        vec4<f32>(a10 * b10 - a11 * b08 + a13 * b06, a01 * b08 - a00 * b10 - a03 * b06, a30 * b04 - a31 * b02 + a33 * b00, a21 * b02 - a20 * b04 - a23 * b00) * d,
        vec4<f32>(a11 * b07 - a10 * b09 - a12 * b06, a00 * b09 - a01 * b07 + a02 * b06, a31 * b01 - a30 * b03 - a32 * b00, a20 * b03 - a21 * b01 + a22 * b00) * d);
}\n"
        .into(),
    }
}
