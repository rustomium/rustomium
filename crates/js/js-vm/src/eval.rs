//! Script evaluation, `eval` and dynamic functions
//! ([§16.1.6 ScriptEvaluation](https://tc39.es/ecma262/#sec-runtime-semantics-scriptevaluation),
//! [§19.2.1 eval](https://tc39.es/ecma262/#sec-eval-x),
//! [§20.2.1.1.1 CreateDynamicFunction](https://tc39.es/ecma262/#sec-createdynamicfunction)).

use std::rc::Rc;

use oxide_js_bytecode::code::{CodeBlock, EvalInfo};
use oxide_js_parser::ast::{ExprKind, StmtKind};
use oxide_js_parser::{EvalContext, Goal, ParseOptions};

use crate::imagestore;
use crate::interp::{Frame, Outcome};
use crate::object::{ObjectKind, RealmId};
use crate::value::{JsStr, ObjRef, Value};
use crate::vm::{CodeGeneration, ErrorType, JsResult, Throw, Vm};

/// Error from evaluating a script.
#[derive(Debug, Clone)]
pub enum ScriptError {
    /// Early SyntaxError (message with position).
    Syntax(String),
    /// Uncaught exception or halt.
    Throw(Throw),
}

/// Kinds of dynamic functions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DynamicFunctionKind {
    /// `Function`.
    Normal,
    /// `GeneratorFunction`.
    Generator,
    /// `AsyncFunction`.
    Async,
    /// `AsyncGeneratorFunction`.
    AsyncGenerator,
}

impl Vm {
    /// Parses, compiles and runs a classic script in `realm`. Returns the
    /// completion value.
    pub fn eval_script_in(&mut self, source: &str, realm: RealmId) -> Result<Value, ScriptError> {
        let logged = crate::evlog::enabled().then(std::time::Instant::now);
        let code = match self.code_cache.script(source) {
            Some(c) => {
                if let Some(t) = logged {
                    crate::evlog::source_reused("script", "cache", source.len(), t);
                }
                c
            }
            None => {
                let traced = crate::trace::active().map(|h| (h, std::time::Instant::now()));
                let code = match self.script_from_image(source) {
                    Some(c) => {
                        if let Some(t) = logged {
                            crate::evlog::source_reused("script", "image", source.len(), t);
                        }
                        c
                    }
                    None => self.compile_script(source)?,
                };
                if let Some((h, start)) = traced {
                    (h.record)(
                        crate::trace::EngineWork::CompileScript,
                        start,
                        std::time::Instant::now(),
                        &self.script_path,
                        source.len(),
                    );
                }
                code
            }
        };
        self.run_script_code(code, realm)
    }

    /// Parses and compiles a classic script, for the code cache.
    fn compile_script(&mut self, source: &str) -> Result<Rc<CodeBlock>, ScriptError> {
        let logged = crate::evlog::enabled().then(std::time::Instant::now);
        let program = match oxide_js_parser::parse_script(source) {
            Ok(p) => p,
            Err(e) => return Err(ScriptError::Syntax(e.describe(source))),
        };
        let parsed = logged.map(|t| (t, std::time::Instant::now(), program.ast.functions.len()));
        let text: Rc<str> = Rc::from(source);
        let cacheable = crate::codecache::cacheable(&program);
        let code = match oxide_js_bytecode::compile_script_lazy(program, text.clone()) {
            Ok(c) => c,
            Err(e) => return Err(ScriptError::Syntax(e.message)),
        };
        if let Some((t, p, funcs)) = parsed {
            crate::evlog::source_compiled("script", source.len(), funcs, code.insns.len(), t, p);
        }
        imagestore::compiled(imagestore::Kind::Script, source, cacheable);
        if cacheable {
            self.code_cache.insert_script(text, &code);
        } else {
            self.code_cache
                .not_cacheable(crate::codecache::Kind::Script, source.len());
        }
        Ok(code)
    }

    /// The code of classic script `source` from the image that an earlier
    /// VM of this process left ([`imagestore`]).
    fn script_from_image(&mut self, source: &str) -> Option<Rc<CodeBlock>> {
        let (image, cacheable) = imagestore::get(imagestore::Kind::Script, source)?;
        let code = oxide_js_bytecode::image::decode_script(image, source)?;
        if cacheable {
            self.code_cache.insert_script(code.source.clone(), &code);
        }
        Some(code)
    }

    /// Runs classic script `source` in `realm` from its code image `image`
    /// (made by [`oxide_js_bytecode::image::encode_script`] when the
    /// embedder was built), without parsing or compiling it; falls back to
    /// [`Vm::eval_script_in`] when the image is not for this source text or
    /// images are turned off (`OXJS_CODE_IMAGES=0`).
    pub fn eval_script_image(
        &mut self,
        source: &str,
        image: &'static [u8],
        realm: RealmId,
    ) -> Result<Value, ScriptError> {
        static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *OFF.get_or_init(|| std::env::var_os("OXJS_CODE_IMAGES").is_some_and(|v| v == "0")) {
            return self.eval_script_in(source, realm);
        }
        // The image's address identifies it (and its decoded code keeps
        // the source it was checked against).
        let addr = image.as_ptr() as usize;
        if let Some(code) = self.code_cache.image(addr)
            && *code.source == *source
        {
            return self.run_script_code(code, realm);
        }
        let traced = crate::trace::active().map(|h| (h, std::time::Instant::now()));
        let Some(code) = oxide_js_bytecode::image::decode_script(image, source) else {
            return self.eval_script_in(source, realm);
        };
        self.code_cache.insert_image(addr, &code);
        if let Some((h, start)) = traced {
            (h.record)(
                crate::trace::EngineWork::CompileScript,
                start,
                std::time::Instant::now(),
                &self.script_path,
                source.len(),
            );
        }
        self.run_script_code(code, realm)
    }

    /// Runs the top-level code of a classic script in `realm`.
    fn run_script_code(
        &mut self,
        code: Rc<oxide_js_bytecode::CodeBlock>,
        realm: RealmId,
    ) -> Result<Value, ScriptError> {
        let script_id = self.scripts.len() as u32;
        let path: Rc<str> = match self.scripts.last() {
            Some(last) if *last.path == *self.script_path => last.path.clone(),
            _ => Rc::from(self.script_path.as_str()),
        };
        let start = self.script_start.take().unwrap_or((1, 1));
        self.scripts
            .push(crate::module::ScriptRecord { realm, path, start });
        let r = &self.realms[realm as usize];
        let n = code.num_regs as usize;
        let frame = Frame {
            code,
            pc: 0,
            acc: Value::Undefined,
            regs: vec![Value::Undefined; n],
            env: r.global_env,
            env_depth: 0,
            args: Vec::new(),
            this: Value::Object(r.global_this),
            new_target: Value::Undefined,
            func: None,
            realm,
            construct: false,
            resume_return: false,
            script_or_module: Some(crate::module::script_ref(script_id)),
        };
        match self.run(frame, None) {
            Ok(Outcome::Return(v)) => Ok(v),
            Ok(_) => Ok(Value::Undefined),
            Err(t) => Err(ScriptError::Throw(t)),
        }
    }

    fn syntax_error_value(&mut self, msg: &str) -> Throw {
        self.throw_error(ErrorType::Syntax, msg)
    }

    /// PerformEval for a direct eval from frame `fi`.
    pub(crate) fn direct_eval(
        &mut self,
        fi: usize,
        src: Value,
        info: &Rc<EvalInfo>,
    ) -> JsResult<Value> {
        let (s, trusted) = match src {
            Value::String(s) => (s, false),
            _ => match self.code_like(&src) {
                Some(s) => (s, true),
                None => return Ok(src),
            },
        };
        self.check_stack()?;
        if let Some(allow) = self.code_generation_hook {
            let realm = self.frames[fi].realm;
            allow(self, realm, CodeGeneration::Eval(&s, trusted))?;
        }
        let site = crate::codecache::eval_site(Some(info));
        let code = match self.code_cache.eval(&s, site) {
            Some(c) => c,
            None => self.compile_direct_eval(&s, info)?,
        };
        let f = &self.frames[fi];
        let n = code.num_regs as usize;
        let frame = Frame {
            code,
            pc: 0,
            acc: Value::Undefined,
            regs: vec![Value::Undefined; n],
            env: f.env,
            env_depth: 0,
            args: Vec::new(),
            this: Value::Undefined,
            new_target: Value::Undefined,
            func: f.func,
            realm: f.realm,
            construct: false,
            resume_return: false,
            script_or_module: f.script_or_module,
        };
        match self.run(frame, None)? {
            Outcome::Return(v) => Ok(v),
            _ => Ok(Value::Undefined),
        }
    }

    /// Parses and compiles direct eval code for the call site `info` (and
    /// caches it).
    fn compile_direct_eval(
        &mut self,
        s: &JsStr,
        info: &Rc<EvalInfo>,
    ) -> JsResult<Rc<oxide_js_bytecode::CodeBlock>> {
        let text = s.to_rust_string();
        let opts = ParseOptions {
            eval: Some(EvalContext {
                strict: info.strict,
                new_target: info.new_target,
                super_prop: info.super_prop,
                super_call: info.super_call,
                in_field_init: info.in_field_init,
                private_names: info
                    .private_names
                    .iter()
                    .map(|n| n.to_rust_string().trim_start_matches('#').to_owned())
                    .collect(),
            }),
            ..ParseOptions::default()
        };
        let logged = crate::evlog::enabled().then(std::time::Instant::now);
        let program = match oxide_js_parser::parse(&text, Goal::Script, &opts) {
            Ok(p) => p,
            Err(e) => return Err(self.syntax_error_value(&e.describe(&text))),
        };
        let parsed = logged.map(|t| (t, std::time::Instant::now(), program.ast.functions.len()));
        let strict = program.strict;
        let cacheable = crate::codecache::cacheable(&program);
        let code = match oxide_js_bytecode::compile_eval_lazy(
            program,
            Rc::from(text.as_str()),
            strict,
            info.clone(),
            true,
        ) {
            Ok(c) => c,
            Err(e) => return Err(self.syntax_error_value(&e.message)),
        };
        if let Some((t, p, funcs)) = parsed {
            crate::evlog::source_compiled("eval", text.len(), funcs, code.insns.len(), t, p);
        }
        if cacheable {
            self.code_cache
                .insert_eval(s.clone(), Some(info.clone()), &code);
        }
        Ok(code)
    }

    /// PerformEval for an indirect eval (`%eval%` called normally).
    pub fn indirect_eval(&mut self, src: &Value) -> JsResult<Value> {
        let (s, trusted) = match src {
            Value::String(s) => (s.clone(), false),
            _ => match self.code_like(src) {
                Some(s) => (s, true),
                None => return Ok(src.clone()),
            },
        };
        if let Some(allow) = self.code_generation_hook {
            allow(self, self.realm, CodeGeneration::Eval(&s, trusted))?;
        }
        self.indirect_eval_unchecked(&s)
    }

    /// HostGetCodeForEval, of an object.
    fn code_like(&mut self, v: &Value) -> Option<JsStr> {
        let hook = self.code_like_hook?;
        matches!(v, Value::Object(_)).then(|| hook(self, v))?
    }

    /// [`Vm::indirect_eval`] of source the embedder vouches for:
    /// [`Vm::code_generation_hook`] is not asked.
    pub fn indirect_eval_unchecked(&mut self, src: &JsStr) -> JsResult<Value> {
        self.check_stack()?;
        let code = self.compile_indirect_eval(src)?;
        self.run_indirect_eval(code, self.realm)
    }

    /// PerformShadowRealmEval ([ShadowRealm proposal §3.1.1](https://tc39.es/proposal-shadowrealm/#sec-performshadowrealmeval)):
    /// evaluates `src` as an indirect eval in `realm`. A syntax error is the
    /// outer `Err` (a SyntaxError of the current realm); the outer `Ok`
    /// holds the completion of running the code.
    pub fn shadow_realm_eval(&mut self, src: &JsStr, realm: RealmId) -> JsResult<JsResult<Value>> {
        self.check_stack()?;
        if let Some(allow) = self.code_generation_hook {
            allow(self, self.realm, CodeGeneration::Eval(src, false))?;
        }
        let code = self.compile_indirect_eval(src)?;
        Ok(self.run_indirect_eval(code, realm))
    }

    fn compile_indirect_eval(&mut self, s: &JsStr) -> JsResult<Rc<CodeBlock>> {
        Ok(match self.code_cache.eval(s, 0) {
            Some(c) => c,
            None => {
                let text = s.to_rust_string();
                let logged = crate::evlog::enabled().then(std::time::Instant::now);
                let program = match oxide_js_parser::parse_script(&text) {
                    Ok(p) => p,
                    Err(e) => return Err(self.syntax_error_value(&e.describe(&text))),
                };
                let parsed =
                    logged.map(|t| (t, std::time::Instant::now(), program.ast.functions.len()));
                let strict = program.strict;
                let cacheable = crate::codecache::cacheable(&program);
                let code = match oxide_js_bytecode::compile_eval_lazy(
                    program,
                    Rc::from(text.as_str()),
                    strict,
                    Rc::new(EvalInfo::default()),
                    false,
                ) {
                    Ok(c) => c,
                    Err(e) => return Err(self.syntax_error_value(&e.message)),
                };
                if let Some((t, p, funcs)) = parsed {
                    crate::evlog::source_compiled(
                        "eval",
                        text.len(),
                        funcs,
                        code.insns.len(),
                        t,
                        p,
                    );
                }
                if cacheable {
                    self.code_cache.insert_eval(s.clone(), None, &code);
                }
                code
            }
        })
    }

    fn run_indirect_eval(&mut self, code: Rc<CodeBlock>, realm: RealmId) -> JsResult<Value> {
        let r = &self.realms[realm as usize];
        let n = code.num_regs as usize;
        let frame = Frame {
            code,
            pc: 0,
            acc: Value::Undefined,
            regs: vec![Value::Undefined; n],
            env: r.global_env,
            env_depth: 0,
            args: Vec::new(),
            this: Value::Object(r.global_this),
            new_target: Value::Undefined,
            func: None,
            realm,
            construct: false,
            resume_return: false,
            script_or_module: None,
        };
        let saved = std::mem::replace(&mut self.realm, realm);
        let r = self.run(frame, None);
        self.realm = saved;
        match r? {
            Outcome::Return(v) => Ok(v),
            _ => Ok(Value::Undefined),
        }
    }

    /// CreateDynamicFunction: `new Function(p1, …, body)` and friends.
    pub fn create_dynamic_function(
        &mut self,
        kind: DynamicFunctionKind,
        args: &[Value],
        new_target: Option<ObjRef>,
    ) -> JsResult<Value> {
        let mut params = Vec::new();
        // (Code-like arguments are taken for what they stand for.)
        let mut trusted = !args.is_empty();
        let mut texts = Vec::with_capacity(args.len());
        for a in args {
            texts.push(match self.code_like(a) {
                Some(s) => s,
                None => {
                    trusted = false;
                    self.to_string(a)?
                }
            });
        }
        let body = texts.pop().unwrap_or_else(JsStr::empty);
        for p in texts {
            params.push(p.to_rust_string());
        }
        let p = params.join(",");
        let body = body.to_rust_string();
        let prefix = match kind {
            DynamicFunctionKind::Normal => "function",
            DynamicFunctionKind::Generator => "function*",
            DynamicFunctionKind::Async => "async function",
            DynamicFunctionKind::AsyncGenerator => "async function*",
        };
        if let Some(allow) = self.code_generation_hook {
            let source = format!("({prefix} anonymous({p}\n) {{\n{body}\n}})");
            allow(self, self.realm, CodeGeneration::Function(&source, trusted))?;
        }
        // The parameters and body (not just the joined source: the checks
        // below depend on how it splits) identify the code.
        let key = format!("{prefix}:{}:{p}{body}", p.len());
        let code = match self.code_cache.function(&key) {
            Some(c) => c,
            None => {
                let (code, cacheable) = self.compile_dynamic_function(prefix, &p, &body)?;
                if cacheable {
                    self.code_cache.insert_function(Rc::from(key), &code);
                }
                code
            }
        };
        let env = self.current_realm().global_env;
        let f = self.create_closure(code, env, None);
        if let Some(nt) = new_target {
            let fallback: fn(&crate::realm::Intrinsics) -> ObjRef = match kind {
                DynamicFunctionKind::Normal => |i| i.function_prototype,
                DynamicFunctionKind::Generator => |i| i.generator_function_prototype,
                DynamicFunctionKind::Async => |i| i.async_function_prototype,
                DynamicFunctionKind::AsyncGenerator => |i| i.async_generator_function_prototype,
            };
            let proto = self.get_prototype_from_constructor(nt, fallback)?;
            self.set_proto_raw(f, Some(proto));
        }
        let _ = ObjectKind::Ordinary;
        Ok(Value::Object(f))
    }

    /// Parses and compiles the source of a dynamic function; also returns
    /// whether the code may be cached.
    fn compile_dynamic_function(
        &mut self,
        prefix: &str,
        p: &str,
        body: &str,
    ) -> JsResult<(Rc<oxide_js_bytecode::CodeBlock>, bool)> {
        // Parameters and body must each be valid on their own (prevents
        // injection through comments or unbalanced braces).
        let logged = crate::evlog::enabled().then(std::time::Instant::now);
        let check_params = format!("({prefix} anonymous({p}\n) {{}})");
        let check_body = format!("({prefix} anonymous() {{\n{body}\n}})");
        for src in [&check_params, &check_body] {
            match oxide_js_parser::parse_script(src) {
                Ok(prog) if prog.body.len() == 1 => {}
                Ok(_) => return Err(self.syntax_error_value("invalid function source")),
                Err(e) => return Err(self.syntax_error_value(&e.message)),
            }
        }
        let source = format!("({prefix} anonymous({p}\n) {{\n{body}\n}})");
        let program = match oxide_js_parser::parse_script(&source) {
            Ok(p) => p,
            Err(e) => return Err(self.syntax_error_value(&e.message)),
        };
        let fid = match program.body.first().map(|&s| &program.ast[s].kind) {
            Some(StmtKind::Expr(e)) if program.body.len() == 1 => match &program.ast[*e].kind {
                ExprKind::Paren(inner) => match &program.ast[*inner].kind {
                    ExprKind::Function(f) => Some(*f),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        };
        let Some(fid) = fid else {
            return Err(self.syntax_error_value("invalid function source"));
        };
        let cacheable = crate::codecache::cacheable(&program);
        let parsed = logged.map(|t| (t, std::time::Instant::now(), program.ast.functions.len()));
        match oxide_js_bytecode::compile_function_body_lazy(program, Rc::from(source.as_str()), fid)
        {
            Ok(c) => {
                if let Some((t, p, funcs)) = parsed {
                    crate::evlog::source_compiled(
                        "function",
                        source.len(),
                        funcs,
                        c.insns.len(),
                        t,
                        p,
                    );
                }
                Ok((c, cacheable))
            }
            Err(e) => Err(self.syntax_error_value(&e.message)),
        }
    }
}
