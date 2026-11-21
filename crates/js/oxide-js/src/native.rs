//! Native functions backed by Rust closures.

use std::rc::Rc;

use oxide_js_vm::object::{HostClass, HostData, HostPayload, JsObject};
use oxide_js_vm::{CallCtx, JsResult, ObjRef, ObjectKind, Value as RawValue, Vm};

use crate::context::{CallContext, Context, error_to_throw, to_raw};
use crate::error::JsError;
use crate::handle::Registry;
use crate::object::{Function, Object};
use crate::value::{IntoJs, Value};

/// The type-erased body of a native function.
pub(crate) type NativeImpl = dyn Fn(&mut CallContext<'_>) -> Result<Value, JsError>;

/// Holds a closure inside a host object referenced from the function's
/// slots.
struct NativeBox {
    f: Rc<NativeImpl>,
    reg: Rc<Registry>,
}

impl std::fmt::Debug for NativeBox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NativeBox")
    }
}

impl HostPayload for NativeBox {}

static CLOSURE_CLASS: HostClass = HostClass {
    name: "RustClosure",
    parent: None,
    exotic: None,
};

fn trampoline(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<RawValue> {
    let Some(RawValue::Object(holder)) = vm.native_slots(c.callee).first().cloned() else {
        return Ok(RawValue::Undefined);
    };
    let Some((f, reg)) = vm
        .host_data(holder)
        .and_then(|h| h.payload::<NativeBox>())
        .map(|b| (b.f.clone(), b.reg.clone()))
    else {
        return Ok(RawValue::Undefined);
    };
    let result = {
        let mut cx = CallContext {
            vm: &mut *vm,
            reg: reg.clone(),
            this: c.this.clone(),
            args: c.args,
            new_target: c.new_target,
        };
        f(&mut cx)
    };
    match result {
        // The returned handle's root is released lazily (at the next
        // operation), after the VM has rooted the return value.
        Ok(v) => Ok(to_raw(&reg, &v)),
        Err(e) => Err(error_to_throw(vm, &reg, e)),
    }
}

/// Creates a function object calling `f`. With `constructor`, the function
/// can be called with `new` (see [`CallContext::is_construct_call`]).
pub(crate) fn make_native(
    vm: &mut Vm,
    reg: &Rc<Registry>,
    name: &str,
    length: u32,
    constructor: bool,
    f: Rc<NativeImpl>,
) -> ObjRef {
    let mut data = HostData::new(&CLOSURE_CLASS);
    data.payload = Some(Box::new(NativeBox {
        f,
        reg: reg.clone(),
    }));
    let holder = vm.alloc(JsObject::new(None, ObjectKind::Host(Box::new(data))));
    vm.new_native_with_slots(
        name,
        length,
        trampoline,
        constructor,
        vec![RawValue::Object(holder)],
    )
}

/// Wraps a typed closure into a [`NativeImpl`].
pub(crate) fn erase<F, R>(f: F) -> Rc<NativeImpl>
where
    F: Fn(&mut CallContext<'_>) -> Result<R, JsError> + 'static,
    R: IntoJs,
{
    Rc::new(move |cx: &mut CallContext<'_>| f(cx)?.into_js(cx))
}

impl Function {
    /// A JavaScript function implemented by a Rust closure.
    ///
    /// The closure receives the [`CallContext`] (arguments, `this`, engine
    /// access) and returns any [`IntoJs`] value; returning `Err` throws the
    /// error into JavaScript (see [`JsError`]). Panics are not caught.
    ///
    /// ```
    /// use oxide_js::{Function, Runtime};
    ///
    /// let mut rt = Runtime::new();
    /// let greet = Function::new(&mut rt, "greet", |cx| {
    ///     let name: String = cx.arg(0)?;
    ///     Ok(format!("Hello, {name}!"))
    /// });
    /// rt.global().set(&mut rt, "greet", greet).unwrap();
    /// let s: String = rt.eval("greet('world')").unwrap().try_into().unwrap();
    /// assert_eq!(s, "Hello, world!");
    /// ```
    pub fn new<F, R>(cx: &mut impl Context, name: &str, f: F) -> Function
    where
        F: Fn(&mut CallContext<'_>) -> Result<R, JsError> + 'static,
        R: IntoJs,
    {
        Function::with_length(cx, name, 0, f)
    }

    /// Like [`Function::new`], with the function's `length` property (the
    /// number of declared parameters).
    pub fn with_length<F, R>(cx: &mut impl Context, name: &str, length: u32, f: F) -> Function
    where
        F: Fn(&mut CallContext<'_>) -> Result<R, JsError> + 'static,
        R: IntoJs,
    {
        let (vm, reg) = cx.parts();
        reg.drain(vm);
        let mark = vm.root_stack_mark();
        let o = make_native(vm, reg, name, length, false, erase(f));
        let h = Object::from_ref(vm, reg, o);
        vm.truncate_roots(mark);
        Function(h)
    }
}
