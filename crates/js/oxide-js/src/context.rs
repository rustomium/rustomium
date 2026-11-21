//! The [`Context`] trait (anything that can run JavaScript operations) and
//! [`CallContext`] (the context of a native function call).

use std::rc::Rc;

use oxide_js_vm::eval::ScriptError;
use oxide_js_vm::{ErrorType, Halt, ObjRef, PropertyKey, Throw, Value as RawValue, Vm};

use crate::error::{ExceptionId, JsError};
use crate::handle::Registry;
use crate::value::{FromJs, IntoJs, Value};
use crate::{Array, Object};

pub(crate) mod sealed {
    use std::rc::Rc;

    use oxide_js_vm::Vm;

    use crate::handle::Registry;

    /// Access to the VM behind a context (not implementable outside this
    /// crate).
    pub trait Sealed {
        /// The VM and the runtime's handle registry.
        #[doc(hidden)]
        fn parts(&mut self) -> (&mut Vm, &Rc<Registry>);
    }
}

/// Something that can run JavaScript operations: a [`Runtime`](crate::Runtime)
/// or, inside a native function, its [`CallContext`].
///
/// Handle methods take `cx: &mut impl Context`, so the same code works at the
/// top level (`&mut rt`) and inside native functions (`cx`).
///
/// ```
/// use oxide_js::{Context, Object, Runtime};
///
/// fn make_point(cx: &mut impl Context, x: f64, y: f64) -> Result<Object, oxide_js::JsError> {
///     let p = Object::new(cx);
///     p.set(cx, "x", x)?;
///     p.set(cx, "y", y)?;
///     Ok(p)
/// }
///
/// let mut rt = Runtime::new();
/// let p = make_point(&mut rt, 1.0, 2.0).unwrap();
/// rt.global().set(&mut rt, "p", p).unwrap();
/// assert_eq!(rt.eval("p.x + p.y").unwrap().as_number(), Some(3.0));
/// ```
pub trait Context: sealed::Sealed {
    /// The global object of the current realm.
    fn global(&mut self) -> Object {
        let (vm, reg) = self.parts();
        reg.drain(vm);
        let g = vm.current_realm().global;
        Object::from_ref(vm, reg, g)
    }

    /// Evaluates `source` as a classic script in the global scope and returns
    /// its completion value.
    fn eval(&mut self, source: &str) -> Result<Value, JsError> {
        enter(self, |vm, reg| {
            let realm = vm.realm;
            match vm.eval_script_in(source, realm) {
                Ok(v) => Ok(from_raw(vm, reg, v)),
                Err(ScriptError::Syntax(msg)) => Err(Fail::Error(JsError::Syntax(msg))),
                Err(ScriptError::Throw(t)) => Err(Fail::Throw(t)),
            }
        })
    }

    /// Converts a Rust value to a JavaScript value (see [`IntoJs`]).
    fn to_js<T: IntoJs>(&mut self, value: T) -> Result<Value, JsError>
    where
        Self: Sized,
    {
        value.into_js(self)
    }

    /// Converts a JavaScript value to a Rust value (see [`FromJs`]).
    fn to_rust<T: FromJs>(&mut self, value: Value) -> Result<T, JsError>
    where
        Self: Sized,
    {
        T::from_js(self, value)
    }

    /// The JavaScript value thrown for `error`, if it came from the engine
    /// and the runtime still remembers it (the most recent few exceptions
    /// are kept).
    fn exception_value(&mut self, error: &JsError) -> Option<Value> {
        let id = error.exception_id()?;
        let (vm, reg) = self.parts();
        let v = reg.exception(vm, id.0)?;
        Some(from_raw(vm, reg, v))
    }
}

/// The failure of an operation inside [`enter`]: an engine completion or an
/// already-converted error.
pub(crate) enum Fail {
    Throw(Throw),
    Error(JsError),
}

impl From<Throw> for Fail {
    fn from(t: Throw) -> Fail {
        Fail::Throw(t)
    }
}

impl From<JsError> for Fail {
    fn from(e: JsError) -> Fail {
        Fail::Error(e)
    }
}

/// Runs `f` against the VM of `cx`: drains dropped handles, pops the
/// temporary roots `f` created and converts failures to [`JsError`].
pub(crate) fn enter<C, R>(
    cx: &mut C,
    f: impl FnOnce(&mut Vm, &Rc<Registry>) -> Result<R, Fail>,
) -> Result<R, JsError>
where
    C: Context + ?Sized,
{
    let (vm, reg) = cx.parts();
    reg.drain(vm);
    let mark = vm.root_stack_mark();
    let r = match f(vm, reg) {
        Ok(v) => Ok(v),
        Err(Fail::Error(e)) => Err(e),
        Err(Fail::Throw(t)) => Err(throw_to_error(vm, reg, t)),
    };
    vm.truncate_roots(mark);
    r
}

/// Like [`enter`] but leaves the temporary roots created by `f` on the root
/// stack (the historical behaviour of `Runtime::eval_script`,
/// `eval_module`, `eval_to_string` and `run_jobs`). The browser's bindings
/// currently depend on it: some objects they keep are only reachable from
/// those roots.
pub(crate) fn enter_keep_roots<C, R>(
    cx: &mut C,
    f: impl FnOnce(&mut Vm, &Rc<Registry>) -> Result<R, Fail>,
) -> Result<R, JsError>
where
    C: Context + ?Sized,
{
    let (vm, reg) = cx.parts();
    reg.drain(vm);
    match f(vm, reg) {
        Ok(v) => Ok(v),
        Err(Fail::Error(e)) => Err(e),
        Err(Fail::Throw(t)) => Err(throw_to_error(vm, reg, t)),
    }
}

/// Converts an engine value to a facade value (rooting objects).
pub(crate) fn from_raw(vm: &mut Vm, reg: &Rc<Registry>, v: RawValue) -> Value {
    match v {
        RawValue::Undefined | RawValue::Empty => Value::Undefined,
        RawValue::Null => Value::Null,
        RawValue::Bool(b) => Value::Bool(b),
        RawValue::Number(n) => Value::Number(n),
        RawValue::String(s) => Value::String(crate::JsString(s)),
        RawValue::Symbol(s) => Value::Symbol(crate::Symbol(s)),
        RawValue::BigInt(b) => Value::BigInt(crate::BigInt(b)),
        RawValue::Object(o) => Value::Object(Object::from_ref(vm, reg, o)),
    }
}

/// Converts a facade value to an engine value.
///
/// # Panics
///
/// If `v` is an object handle of a different runtime.
pub(crate) fn to_raw(reg: &Rc<Registry>, v: &Value) -> RawValue {
    match v {
        Value::Undefined => RawValue::Undefined,
        Value::Null => RawValue::Null,
        Value::Bool(b) => RawValue::Bool(*b),
        Value::Number(n) => RawValue::Number(*n),
        Value::String(s) => RawValue::String(s.0.clone()),
        Value::Symbol(s) => RawValue::Symbol(s.0.clone()),
        Value::BigInt(b) => RawValue::BigInt(b.0.clone()),
        Value::Object(o) => RawValue::Object(o.raw(reg)),
    }
}

fn halt_reason(h: Halt) -> &'static str {
    match h {
        Halt::StepLimit => "step limit exceeded (timeout)",
        Halt::HeapLimit => "heap limit exceeded",
        Halt::Interrupted => "interrupted",
    }
}

/// Converts an abrupt completion to a [`JsError`], remembering the thrown
/// value.
pub(crate) fn throw_to_error(vm: &mut Vm, reg: &Rc<Registry>, t: Throw) -> JsError {
    match t {
        Throw::Halt(h) => JsError::Halted(halt_reason(h).to_owned()),
        Throw::Value(v) => {
            let (name, message) = describe_exception(vm, &v);
            let stack = vm.thrown_value_frames(&v);
            let id = reg.remember_exception(vm, &v);
            JsError::Thrown {
                name,
                message,
                stack,
                exception: Some(ExceptionId(id)),
            }
        }
    }
}

/// The constructor name and message of a thrown value (bounded: getters
/// run with a small step budget).
pub(crate) fn describe_exception(vm: &mut Vm, v: &RawValue) -> (String, String) {
    let saved_steps = vm.steps_left;
    vm.steps_left = 100_000;
    let get_str = |vm: &mut Vm, o: &RawValue, k: &str| -> Option<String> {
        let r = vm.get_v(o, &PropertyKey::from_static(k)).ok()?;
        match r {
            RawValue::String(s) => Some(s.to_rust_string()),
            RawValue::Undefined => None,
            other => vm.to_string(&other).ok().map(|s| s.to_rust_string()),
        }
    };
    let result = match v {
        RawValue::Object(_) => {
            let ctor = vm
                .get_v(v, &PropertyKey::from_static("constructor"))
                .unwrap_or_default();
            let name = get_str(vm, &ctor, "name").unwrap_or_default();
            let message = get_str(vm, v, "message").unwrap_or_default();
            (name, message)
        }
        other => {
            let s = vm
                .to_string(other)
                .map(|s| s.to_rust_string())
                .unwrap_or_default();
            (String::new(), s)
        }
    };
    vm.steps_left = saved_steps;
    result
}

/// Converts a [`JsError`] returned by Rust code into a JS throw completion.
pub(crate) fn error_to_throw(vm: &mut Vm, reg: &Rc<Registry>, e: JsError) -> Throw {
    if let Some(id) = e.exception_id()
        && let Some(v) = reg.exception(vm, id.0)
    {
        return Throw::Value(v);
    }
    match e {
        JsError::Syntax(msg) => vm.throw_error(ErrorType::Syntax, &msg),
        JsError::Halted(why) => Throw::Halt(if why.contains("step") {
            Halt::StepLimit
        } else if why.contains("heap") {
            Halt::HeapLimit
        } else {
            Halt::Interrupted
        }),
        JsError::Unimplemented(what) => {
            vm.throw_error(ErrorType::Error, &format!("not implemented: {what}"))
        }
        JsError::Thrown { name, message, .. } => {
            let ty = match name.as_str() {
                "TypeError" => Some(ErrorType::Type),
                "RangeError" => Some(ErrorType::Range),
                "ReferenceError" => Some(ErrorType::Reference),
                "SyntaxError" => Some(ErrorType::Syntax),
                "EvalError" => Some(ErrorType::Eval),
                "URIError" => Some(ErrorType::Uri),
                "Error" | "" => Some(ErrorType::Error),
                _ => None,
            };
            let err = vm.make_error(ty.unwrap_or(ErrorType::Error), &message);
            if ty.is_none()
                && let RawValue::Object(o) = &err
            {
                vm.define_value(
                    *o,
                    "name",
                    RawValue::str(&name),
                    oxide_js_vm::shape::attrs::WC,
                );
            }
            Throw::Value(err)
        }
    }
}

/// The context of a native function call: `this`, the arguments, and access
/// to the engine (it implements [`Context`]).
///
/// Arguments are converted on access with [`CallContext::arg`]; a failed
/// conversion is a `TypeError` naming the argument, which `?` propagates as
/// a JavaScript exception.
pub struct CallContext<'a> {
    pub(crate) vm: &'a mut Vm,
    pub(crate) reg: Rc<Registry>,
    pub(crate) this: RawValue,
    pub(crate) args: &'a [RawValue],
    pub(crate) new_target: Option<ObjRef>,
}

impl std::fmt::Debug for CallContext<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallContext")
            .field("this", &self.this)
            .field("args", &self.args)
            .finish_non_exhaustive()
    }
}

impl CallContext<'_> {
    /// Number of arguments passed.
    pub fn len(&self) -> usize {
        self.args.len()
    }

    /// Whether no arguments were passed.
    pub fn is_empty(&self) -> bool {
        self.args.is_empty()
    }

    /// Whether the function was called with `new`.
    pub fn is_construct_call(&self) -> bool {
        self.new_target.is_some()
    }

    /// The `this` value.
    pub fn this(&mut self) -> Value {
        let v = self.this.clone();
        from_raw(self.vm, &self.reg, v)
    }

    /// Argument `index` (`undefined` when missing) as a [`Value`].
    pub fn arg_value(&mut self, index: usize) -> Value {
        let v = self.args.get(index).cloned().unwrap_or_default();
        from_raw(self.vm, &self.reg, v)
    }

    /// Argument `index` converted to `T` (see [`FromJs`]). Missing
    /// arguments are `undefined` (so `Option<T>` makes an argument
    /// optional).
    pub fn arg<T: FromJs>(&mut self, index: usize) -> Result<T, JsError> {
        let v = self.arg_value(index);
        T::from_js(self, v).map_err(|e| match e {
            JsError::Thrown {
                name,
                message,
                stack,
                exception: None,
            } => JsError::Thrown {
                name,
                message: format!("argument {}: {message}", index + 1),
                stack,
                exception: None,
            },
            e => e,
        })
    }

    /// All arguments.
    pub fn args(&mut self) -> Vec<Value> {
        (0..self.args.len()).map(|i| self.arg_value(i)).collect()
    }

    /// The arguments from `start` on, as a JavaScript array (rest
    /// parameters).
    pub fn rest(&mut self, start: usize) -> Array {
        let items: Vec<RawValue> = self.args.iter().skip(start).cloned().collect();
        let a = self.vm.new_array(items);
        Array(Object::from_ref(self.vm, &self.reg, a))
    }
}

impl sealed::Sealed for CallContext<'_> {
    fn parts(&mut self) -> (&mut Vm, &Rc<Registry>) {
        (&mut *self.vm, &self.reg)
    }
}

impl Context for CallContext<'_> {}

/// Builds the JavaScript error object that throwing `error` would produce.
pub(crate) fn error_value<C: Context + ?Sized>(cx: &mut C, error: JsError) -> Value {
    let (vm, reg) = cx.parts();
    reg.drain(vm);
    let mark = vm.root_stack_mark();
    let v = match error_to_throw(vm, reg, error) {
        Throw::Value(v) => v,
        Throw::Halt(_) => RawValue::Undefined,
    };
    let v = from_raw(vm, reg, v);
    vm.truncate_roots(mark);
    v
}
