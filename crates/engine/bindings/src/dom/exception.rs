//! `DOMException` (<https://webidl.spec.whatwg.org/#idl-DOMException>).

use crate::Imp;
use crate::generated::{DOM_EXCEPTION_CLASS, DOM_EXCEPTION_SPEC, DOMExceptionMethods};
use crate::rt::{self, HostData, HostPayload, JsResult, ObjRef, ObjectKind, Value, Vm};

/// Payload of `DOMException` objects.
#[derive(Debug)]
pub struct ExceptionData {
    name: String,
    message: String,
}

impl HostPayload for ExceptionData {}

/// Creates a `DOMException` (with the realm's prototype unless `proto`).
pub fn create(vm: &mut Vm, proto: Option<ObjRef>, message: &str, name: &str) -> Value {
    // Exceptions thrown by the platform (no `proto`: not `new DOMException`)
    // get an own `stack` like errors; constructed ones have none (V8).
    let thrown = proto.is_none();
    let proto = proto.unwrap_or_else(|| rt::interface_proto(vm, &DOM_EXCEPTION_SPEC));
    let mut hd = HostData::new(&DOM_EXCEPTION_CLASS);
    hd.payload = Some(Box::new(ExceptionData {
        name: name.to_owned(),
        message: message.to_owned(),
    }));
    let o = vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd)));
    if !thrown {
        return Value::Object(o);
    }
    let header = match (name.is_empty(), message.is_empty()) {
        (true, _) => message.to_owned(),
        (_, true) => name.to_owned(),
        _ => format!("{name}: {message}"),
    };
    vm.attach_stack_trace(o, header.as_str().into());
    Value::Object(o)
}

/// Whether `v` is a `DOMException` (of any realm).
pub fn is_dom_exception(vm: &Vm, v: &Value) -> bool {
    v.as_object().is_some_and(|o| data(vm, o).is_some())
}

fn data(vm: &Vm, o: ObjRef) -> Option<&ExceptionData> {
    vm.host_data(o)?.payload::<ExceptionData>()
}

impl DOMExceptionMethods for Imp {
    fn constructor(vm: &mut Vm, proto: ObjRef, message: String, name: String) -> JsResult<ObjRef> {
        match create(vm, Some(proto), &message, &name) {
            Value::Object(o) => Ok(o),
            _ => Err(vm.type_error("cannot create DOMException")),
        }
    }
    fn name(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        Ok(data(vm, this).map(|d| d.name.clone()).unwrap_or_default())
    }
    fn message(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        Ok(data(vm, this)
            .map(|d| d.message.clone())
            .unwrap_or_default())
    }
    fn code(vm: &mut Vm, this: ObjRef) -> JsResult<u16> {
        Ok(data(vm, this).map_or(0, |d| rt::dom_exception_code(&d.name)))
    }
}
