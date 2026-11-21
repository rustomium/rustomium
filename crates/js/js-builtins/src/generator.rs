//! Generator, async function and async generator intrinsics
//! ([§27.3](https://tc39.es/ecma262/#sec-generatorfunction-objects)–[§27.7](https://tc39.es/ecma262/#sec-async-function-objects)).

use oxide_js_vm::eval::DynamicFunctionKind;
use oxide_js_vm::object::ResumeKind;
use oxide_js_vm::shape::attrs;
use oxide_js_vm::{ObjRef, ObjectKind, Value, Vm};

use crate::util::to_string_tag;

fn fn_ctor(vm: &mut Vm, name: &str, kind: DynamicFunctionKind, fproto: ObjRef) -> ObjRef {
    let f: oxide_js_vm::NativeFn = match kind {
        DynamicFunctionKind::Normal => {
            |vm, c| vm.create_dynamic_function(DynamicFunctionKind::Normal, c.args, c.new_target)
        }
        DynamicFunctionKind::Generator => {
            |vm, c| vm.create_dynamic_function(DynamicFunctionKind::Generator, c.args, c.new_target)
        }
        DynamicFunctionKind::Async => {
            |vm, c| vm.create_dynamic_function(DynamicFunctionKind::Async, c.args, c.new_target)
        }
        DynamicFunctionKind::AsyncGenerator => |vm, c| {
            vm.create_dynamic_function(DynamicFunctionKind::AsyncGenerator, c.args, c.new_target)
        },
    };
    let c = vm.new_native(name, 1, f, true);
    let function = vm.intrinsics().function;
    vm.obj_mut(c).proto = Some(function);
    vm.define_value(c, "prototype", Value::Object(fproto), 0);
    vm.define_value(fproto, "constructor", Value::Object(c), attrs::CONFIGURABLE);
    to_string_tag(vm, fproto, name);
    c
}

pub(crate) fn init(vm: &mut Vm) {
    let fp = vm.intrinsics().function_prototype;
    let ip = vm.intrinsics().iterator_prototype;
    let aip = vm.intrinsics().async_iterator_prototype;

    // Generators.
    let gfp = vm.new_object_with(Some(fp), ObjectKind::Ordinary);
    let gf = fn_ctor(vm, "GeneratorFunction", DynamicFunctionKind::Generator, gfp);
    let gp = vm.new_object_with(Some(ip), ObjectKind::Ordinary);
    vm.define_value(gfp, "prototype", Value::Object(gp), attrs::CONFIGURABLE);
    vm.define_value(gp, "constructor", Value::Object(gfp), attrs::CONFIGURABLE);
    to_string_tag(vm, gp, "Generator");
    vm.define_method(gp, "next", 1, |vm, c| {
        vm.generator_resume(&c.this, ResumeKind::Next, c.arg(0))
    });
    vm.define_method(gp, "return", 1, |vm, c| {
        vm.generator_resume(&c.this, ResumeKind::Return, c.arg(0))
    });
    vm.define_method(gp, "throw", 1, |vm, c| {
        vm.generator_resume(&c.this, ResumeKind::Throw, c.arg(0))
    });
    {
        let i = vm.intrinsics_mut();
        i.generator_function = gf;
        i.generator_function_prototype = gfp;
        i.generator_prototype = gp;
    }

    // Async generators.
    let agfp = vm.new_object_with(Some(fp), ObjectKind::Ordinary);
    let agf = fn_ctor(
        vm,
        "AsyncGeneratorFunction",
        DynamicFunctionKind::AsyncGenerator,
        agfp,
    );
    let agp = vm.new_object_with(Some(aip), ObjectKind::Ordinary);
    vm.define_value(agfp, "prototype", Value::Object(agp), attrs::CONFIGURABLE);
    vm.define_value(agp, "constructor", Value::Object(agfp), attrs::CONFIGURABLE);
    to_string_tag(vm, agp, "AsyncGenerator");
    vm.define_method(agp, "next", 1, |vm, c| {
        vm.async_generator_enqueue(&c.this, ResumeKind::Next, c.arg(0))
    });
    vm.define_method(agp, "return", 1, |vm, c| {
        vm.async_generator_enqueue(&c.this, ResumeKind::Return, c.arg(0))
    });
    vm.define_method(agp, "throw", 1, |vm, c| {
        vm.async_generator_enqueue(&c.this, ResumeKind::Throw, c.arg(0))
    });
    {
        let i = vm.intrinsics_mut();
        i.async_generator_function = agf;
        i.async_generator_function_prototype = agfp;
        i.async_generator_prototype = agp;
    }

    // Async functions.
    let afp = vm.new_object_with(Some(fp), ObjectKind::Ordinary);
    let af = fn_ctor(vm, "AsyncFunction", DynamicFunctionKind::Async, afp);
    {
        let i = vm.intrinsics_mut();
        i.async_function = af;
        i.async_function_prototype = afp;
    }
}
