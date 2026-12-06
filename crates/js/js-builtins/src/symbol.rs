//! Symbol objects ([§20.4](https://tc39.es/ecma262/#sec-symbol-objects)).

use oxide_js_vm::shape::attrs;
use oxide_js_vm::{CallCtx, JsResult, ObjectKind, PropertyKey, Symbol, Value, Vm};

use crate::util::{make_ctor, to_string_tag};

fn this_symbol(vm: &mut Vm, v: &Value) -> JsResult<Symbol> {
    match v {
        Value::Symbol(s) => Ok(s.clone()),
        Value::Object(o) => match &vm.obj_for_kind(*o).kind {
            ObjectKind::Symbol(s) => Ok(s.clone()),
            _ => Err(vm.type_error("not a Symbol")),
        },
        _ => Err(vm.type_error("not a Symbol")),
    }
}

pub(crate) fn init(vm: &mut Vm) {
    let proto = vm.new_object();
    vm.intrinsics_mut().symbol_prototype = proto;
    let ctor = make_ctor(
        vm,
        "Symbol",
        0,
        |vm, c: &CallCtx<'_>| {
            if c.new_target.is_some() {
                return Err(vm.type_error("Symbol is not a constructor"));
            }
            let d = c.arg(0);
            let desc = if d.is_undefined() {
                None
            } else {
                Some(vm.to_string(&d)?)
            };
            Ok(Value::Symbol(Symbol::new(desc)))
        },
        proto,
    );
    let wk = vm.symbols.clone();
    for (name, s) in [
        ("asyncIterator", wk.async_iterator),
        ("hasInstance", wk.has_instance),
        ("isConcatSpreadable", wk.is_concat_spreadable),
        ("iterator", wk.iterator),
        ("match", wk.match_),
        ("matchAll", wk.match_all),
        ("replace", wk.replace),
        ("search", wk.search),
        ("species", wk.species),
        ("split", wk.split),
        ("toPrimitive", wk.to_primitive.clone()),
        ("toStringTag", wk.to_string_tag),
        ("unscopables", wk.unscopables),
        ("dispose", wk.dispose),
        ("asyncDispose", wk.async_dispose),
    ] {
        vm.define_value(ctor, name, Value::Symbol(s), 0);
    }
    vm.define_method(ctor, "for", 1, |vm, c| {
        let k = vm.to_string(&c.arg(0))?;
        if let Some(s) = vm.symbol_registry.get(&k) {
            return Ok(Value::Symbol(s.clone()));
        }
        let s = Symbol(std::rc::Rc::new(oxide_js_vm::value::SymbolData {
            description: Some(k.clone()),
            id: Symbol::new(None).0.id,
            private: false,
            registered: true,
            gc: Default::default(),
        }));
        vm.symbol_registry.insert(k, s.clone());
        Ok(Value::Symbol(s))
    });
    vm.define_method(ctor, "keyFor", 1, |vm, c| match c.arg(0) {
        Value::Symbol(s) => Ok(if s.0.registered {
            s.description()
                .cloned()
                .map_or(Value::Undefined, Value::String)
        } else {
            Value::Undefined
        }),
        _ => Err(vm.type_error("Symbol.keyFor requires a symbol")),
    });
    vm.define_method(proto, "toString", 0, |vm, c| {
        let s = this_symbol(vm, &c.this)?;
        Ok(Value::String(s.descriptive_string()))
    });
    vm.define_method(proto, "valueOf", 0, |vm, c| {
        Ok(Value::Symbol(this_symbol(vm, &c.this)?))
    });
    vm.define_getter(
        proto,
        "description",
        |vm, c| {
            let s = this_symbol(vm, &c.this)?;
            Ok(s.description()
                .cloned()
                .map_or(Value::Undefined, Value::String))
        },
        None,
    );
    let tp = PropertyKey::Symbol(wk.to_primitive);
    let f = vm.new_native(
        tp.clone(),
        1,
        |vm, c| Ok(Value::Symbol(this_symbol(vm, &c.this)?)),
        false,
    );
    vm.define_value(proto, tp, Value::Object(f), attrs::CONFIGURABLE);
    to_string_tag(vm, proto, "Symbol");
}
