//! Script evaluation, `eval` and dynamic functions
//! ([§16.1.6 ScriptEvaluation](https://tc39.es/ecma262/#sec-runtime-semantics-scriptevaluation),
//! [§19.2.1 eval](https://tc39.es/ecma262/#sec-eval-x),
//! [§20.2.1.1.1 CreateDynamicFunction](https://tc39.es/ecma262/#sec-createdynamicfunction)).

use std::rc::Rc;

use oxide_js_bytecode::code::EvalInfo;
use oxide_js_parser::ast::{ExprKind, StmtKind};
use oxide_js_parser::{EvalContext, Goal, ParseOptions};

use crate::interp::{Frame, Outcome};
use crate::object::{ObjectKind, RealmId};
use crate::value::{JsStr, ObjRef, Value};
use crate::vm::{ErrorType, JsResult, Throw, Vm};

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
        let program = match oxide_js_parser::parse_script(source) {
            Ok(p) => p,
            Err(e) => return Err(ScriptError::Syntax(e.describe(source))),
        };
        let code = match oxide_js_bytecode::compile_script(&program, Rc::from(source)) {
            Ok(c) => c,
            Err(e) => return Err(ScriptError::Syntax(e.message)),
        };
        let script_id = self.scripts.len() as u32;
        let path: Rc<str> = match self.scripts.last() {
            Some(last) if *last.path == *self.script_path => last.path.clone(),
            _ => Rc::from(self.script_path.as_str()),
        };
        self.scripts
            .push(crate::module::ScriptRecord { realm, path });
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
        let Value::String(s) = src else {
            return Ok(src);
        };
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
        self.check_stack()?;
        let program = match oxide_js_parser::parse(&text, Goal::Script, &opts) {
            Ok(p) => p,
            Err(e) => return Err(self.syntax_error_value(&e.describe(&text))),
        };
        let strict = program.strict;
        let code = match oxide_js_bytecode::compile_eval(
            &program,
            Rc::from(text.as_str()),
            strict,
            info.clone(),
        ) {
            Ok(c) => c,
            Err(e) => return Err(self.syntax_error_value(&e.message)),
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

    /// PerformEval for an indirect eval (`%eval%` called normally).
    pub fn indirect_eval(&mut self, src: &Value) -> JsResult<Value> {
        let Value::String(s) = src else {
            return Ok(src.clone());
        };
        let text = s.to_rust_string();
        self.check_stack()?;
        let program = match oxide_js_parser::parse_script(&text) {
            Ok(p) => p,
            Err(e) => return Err(self.syntax_error_value(&e.describe(&text))),
        };
        let strict = program.strict;
        let code = match oxide_js_bytecode::compile_eval(
            &program,
            Rc::from(text.as_str()),
            strict,
            Rc::new(EvalInfo::default()),
        ) {
            Ok(c) => c,
            Err(e) => return Err(self.syntax_error_value(&e.message)),
        };
        let realm = self.realm;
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
        match self.run(frame, None)? {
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
        let (param_args, body) = match args.split_last() {
            Some((b, ps)) => (ps, self.to_string(b)?),
            None => (&[][..], JsStr::empty()),
        };
        for p in param_args {
            params.push(self.to_string(p)?.to_rust_string());
        }
        let p = params.join(",");
        let body = body.to_rust_string();
        let prefix = match kind {
            DynamicFunctionKind::Normal => "function",
            DynamicFunctionKind::Generator => "function*",
            DynamicFunctionKind::Async => "async function",
            DynamicFunctionKind::AsyncGenerator => "async function*",
        };
        // Parameters and body must each be valid on their own (prevents
        // injection through comments or unbalanced braces).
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
        let code = match oxide_js_bytecode::compile_function_body(
            &program,
            Rc::from(source.as_str()),
            fid,
        ) {
            Ok(c) => c,
            Err(e) => return Err(self.syntax_error_value(&e.message)),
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
            self.obj_mut(f).proto = Some(proto);
        }
        let _ = ObjectKind::Ordinary;
        Ok(Value::Object(f))
    }
}
