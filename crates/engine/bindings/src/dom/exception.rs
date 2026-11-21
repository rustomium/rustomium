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
    let proto = proto.unwrap_or_else(|| rt::interface_proto(vm, &DOM_EXCEPTION_SPEC));
    let mut hd = HostData::new(&DOM_EXCEPTION_CLASS);
    hd.payload = Some(Box::new(ExceptionData {
        name: name.to_owned(),
        message: message.to_owned(),
    }));
    Value::Object(vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd))))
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
