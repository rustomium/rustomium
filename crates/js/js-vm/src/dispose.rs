//! `using` and `await using` declarations: the DisposeCapability
//! operations of [`Insn::Dispose`](oxide_js_bytecode::code::Insn::Dispose)
//! ([§9.1 DisposeCapability records](https://tc39.es/ecma262/#sec-disposecapability-records)).
//!
//! A capability is an internal object of kind [`ObjectKind::Slots`] with
//! tag [`TAG`]: `[needsAwait, hasAwaited, hasError, error,
//! (value, method, hint)*]`. The compiler emits DisposeResources as a loop
//! of [`DisposeOp::Step`] (one resource per step, with an `Await` in
//! between when the step asks for one) so that awaiting works in async
//! functions without native continuations.

use oxide_js_bytecode::code::DisposeOp;

use crate::object::{JsObject, ObjectKind};
use crate::shape::attrs;
use crate::value::{ObjRef, PropertyKey, Value};
use crate::vm::{JsResult, Throw, Vm};

/// Slots tag of a DisposeCapability.
const TAG: u32 = 133;

const NEEDS_AWAIT: usize = 0;
const HAS_AWAITED: usize = 1;
const HAS_ERROR: usize = 2;
const ERROR: usize = 3;
const FIRST: usize = 4;

/// Resource hints: sync-dispose, async-dispose, and async-dispose with a
/// sync `@@dispose` method (GetDisposeMethod's wrapper closure, applied
/// when the resource is disposed).
const HINT_SYNC: f64 = 0.0;
const HINT_ASYNC: f64 = 1.0;
const HINT_WRAPPED: f64 = 2.0;

impl Vm {
    /// Executes `Dispose { op }` on the capability `stack` with `acc`;
    /// returns the new accumulator.
    pub(crate) fn dispose_op(
        &mut self,
        op: DisposeOp,
        stack: &Value,
        acc: Value,
    ) -> JsResult<Value> {
        if op == DisposeOp::Init {
            let slots = self.slot_values([
                Value::Bool(false),
                Value::Bool(false),
                Value::Bool(false),
                Value::Undefined,
            ]);
            let o = self.alloc(JsObject::new(None, ObjectKind::Slots(TAG, slots)));
            return Ok(Value::Object(o));
        }
        let Value::Object(o) = *stack else {
            return Err(self.type_error("invalid dispose capability"));
        };
        match op {
            DisposeOp::Init => unreachable!(),
            DisposeOp::AddSync | DisposeOp::AddAsync => {
                self.add_disposable_resource(o, &acc, op == DisposeOp::AddAsync)?;
                Ok(acc)
            }
            DisposeOp::Step => self.dispose_step(o),
            DisposeOp::Error => {
                let prev = self.slots_of(o).and_then(|s| {
                    matches!(s[HAS_ERROR], Value::Bool(true)).then(|| s[ERROR].clone())
                });
                let err = match prev {
                    Some(p) => self.new_suppressed_error(acc.clone(), p),
                    None => acc.clone(),
                };
                if let ObjectKind::Slots(_, s) = &mut self.obj_mut(o).kind {
                    s[HAS_ERROR] = Value::Bool(true);
                    s[ERROR] = err;
                }
                Ok(acc)
            }
            DisposeOp::Finish => {
                let err = self.slots_of(o).and_then(|s| {
                    matches!(s[HAS_ERROR], Value::Bool(true)).then(|| s[ERROR].clone())
                });
                match err {
                    Some(e) => Err(Throw::Value(e)),
                    None => Ok(acc),
                }
            }
        }
    }

    fn slots_of(&self, o: ObjRef) -> Option<&[Value]> {
        match &self.obj_for_kind(o).kind {
            ObjectKind::Slots(TAG, s) if s.len() >= FIRST => Some(s),
            _ => None,
        }
    }

    fn set_dispose_flag(&mut self, o: ObjRef, i: usize, v: bool) {
        if let ObjectKind::Slots(_, s) = &mut self.obj_mut(o).kind {
            s[i] = Value::Bool(v);
        }
    }

    /// A SuppressedError for DisposeResources (`error` thrown while
    /// `suppressed` was pending).
    fn new_suppressed_error(&mut self, error: Value, suppressed: Value) -> Value {
        let p = self
            .intrinsic("SuppressedErrorPrototype")
            .unwrap_or(self.intrinsics().error_prototype);
        let o = self.new_error_object(p);
        self.define_value(o, "error", error, attrs::WC);
        self.define_value(o, "suppressed", suppressed, attrs::WC);
        Value::Object(o)
    }

    /// AddDisposableResource(capability, value, hint).
    fn add_disposable_resource(
        &mut self,
        o: ObjRef,
        value: &Value,
        is_async: bool,
    ) -> JsResult<()> {
        let (value, method, hint) = if value.is_nullish() {
            if !is_async {
                return Ok(());
            }
            (Value::Undefined, Value::Undefined, HINT_ASYNC)
        } else {
            if !value.is_object() {
                return Err(self.type_error("using declaration value is not an object"));
            }
            let mut hint = if is_async { HINT_ASYNC } else { HINT_SYNC };
            let mut method = Value::Undefined;
            if is_async {
                let k = PropertyKey::Symbol(self.symbols.async_dispose.clone());
                method = self.get_method(value, &k)?;
            }
            if method.is_undefined() {
                let k = PropertyKey::Symbol(self.symbols.dispose.clone());
                method = self.get_method(value, &k)?;
                if is_async {
                    hint = HINT_WRAPPED;
                }
            }
            if method.is_undefined() {
                return Err(self.type_error(if is_async {
                    "using declaration value has no [Symbol.asyncDispose] or [Symbol.dispose] method"
                } else {
                    "using declaration value has no [Symbol.dispose] method"
                }));
            }
            (value.clone(), method, hint)
        };
        if let ObjectKind::Slots(_, s) = &mut self.obj_mut(o).kind {
            s.push(value);
            s.push(method);
            s.push(Value::Number(hint));
        }
        Ok(())
    }

    /// One step of DisposeResources: the empty marker when done, the
    /// capability when nothing is to be awaited, else the value to await.
    fn dispose_step(&mut self, o: ObjRef) -> JsResult<Value> {
        let Some(s) = self.slots_of(o) else {
            return Ok(Value::Empty);
        };
        let needs_await = matches!(s[NEEDS_AWAIT], Value::Bool(true));
        let has_awaited = matches!(s[HAS_AWAITED], Value::Bool(true));
        let len = s.len();
        if len < FIRST + 3 {
            if needs_await && !has_awaited {
                self.set_dispose_flag(o, NEEDS_AWAIT, false);
                return Ok(Value::Undefined);
            }
            return Ok(Value::Empty);
        }
        let top = len - 3;
        let (value, method) = (s[top].clone(), s[top + 1].clone());
        let hint = match s[top + 2] {
            Value::Number(h) => h,
            _ => HINT_SYNC,
        };
        if hint == HINT_SYNC && needs_await && !has_awaited {
            self.set_dispose_flag(o, NEEDS_AWAIT, false);
            return Ok(Value::Undefined);
        }
        if let ObjectKind::Slots(_, s) = &mut self.obj_mut(o).kind {
            s.truncate(top);
        }
        if method.is_undefined() {
            self.set_dispose_flag(o, NEEDS_AWAIT, true);
            return Ok(Value::Object(o));
        }
        self.root(&value);
        self.root(&method);
        if hint == HINT_SYNC {
            self.call(&method, value, &[])?;
            return Ok(Value::Object(o));
        }
        if hint == HINT_ASYNC {
            let r = self.call(&method, value, &[])?;
            self.set_dispose_flag(o, HAS_AWAITED, true);
            return Ok(r);
        }
        // The wrapper of a sync @@dispose: a promise for undefined, or
        // rejected with what the method throws.
        self.set_dispose_flag(o, HAS_AWAITED, true);
        match self.call(&method, value, &[]) {
            Ok(_) => Ok(Value::Undefined),
            Err(Throw::Value(e)) => {
                let (p, _, rej) = self.new_intrinsic_capability();
                self.root(&p);
                self.call(&rej, Value::Undefined, &[e])?;
                Ok(p)
            }
            Err(h) => Err(h),
        }
    }
}
