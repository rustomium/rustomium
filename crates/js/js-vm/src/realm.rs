//! Realms and intrinsics ([§9.3](https://tc39.es/ecma262/#sec-code-realms)).

use std::collections::HashMap;

use oxide_js_bytecode::hash::FastHashMap;
use oxide_js_gc::Tracer;

use crate::heap::trace_value;
use crate::value::{EnvRef, JsStr, ObjRef, Symbol, Value};

macro_rules! intrinsics {
    ($($(#[$m:meta])* $name:ident),* $(,)?) => {
        /// The well-known intrinsic objects of a realm.
        #[derive(Debug, Clone)]
        pub struct Intrinsics {
            $($(#[$m])* pub $name: ObjRef,)*
            /// Additional intrinsics registered by the built-ins by name
            /// (looked up on hot paths: `instanceof`, `RegExp` exec).
            pub extra: FastHashMap<&'static str, ObjRef>,
        }

        impl Intrinsics {
            /// All intrinsics set to `placeholder` (filled in during realm setup).
            pub fn new(placeholder: ObjRef) -> Intrinsics {
                Intrinsics { $($name: placeholder,)* extra: FastHashMap::default() }
            }

            pub(crate) fn trace(&self, t: &mut Tracer) {
                $(t.mark(self.$name.0);)*
                for o in self.extra.values() {
                    t.mark(o.0);
                }
            }
        }
    };
}

intrinsics! {
    /// %Object.prototype%
    object_prototype,
    /// %Function.prototype%
    function_prototype,
    /// %Object%
    object,
    /// %Function%
    function,
    /// %Array%
    array,
    /// %Array.prototype%
    array_prototype,
    /// %Array.prototype.values%
    array_proto_values,
    /// %String.prototype%
    string_prototype,
    /// %Number.prototype%
    number_prototype,
    /// %Boolean.prototype%
    boolean_prototype,
    /// %Symbol.prototype%
    symbol_prototype,
    /// %BigInt.prototype%
    bigint_prototype,
    /// %Error%
    error,
    /// %Error.prototype%
    error_prototype,
    /// %TypeError.prototype%
    type_error_prototype,
    /// %RangeError.prototype%
    range_error_prototype,
    /// %ReferenceError.prototype%
    reference_error_prototype,
    /// %SyntaxError.prototype%
    syntax_error_prototype,
    /// %EvalError.prototype%
    eval_error_prototype,
    /// %URIError.prototype%
    uri_error_prototype,
    /// %AggregateError.prototype%
    aggregate_error_prototype,
    /// The getter of the own `stack` accessor of error objects (V8: one
    /// function shared by all errors of a realm; `object_prototype` until
    /// the error built-ins are set up).
    error_stack_getter,
    /// The setter of the own `stack` accessor of error objects.
    error_stack_setter,
    /// %Iterator.prototype%
    iterator_prototype,
    /// %AsyncIteratorPrototype%
    async_iterator_prototype,
    /// %ArrayIteratorPrototype%
    array_iterator_prototype,
    /// %ArrayIteratorPrototype%.next
    array_iterator_next,
    /// %GeneratorFunction%
    generator_function,
    /// %GeneratorFunction.prototype%
    generator_function_prototype,
    /// %GeneratorPrototype%
    generator_prototype,
    /// %AsyncFunction%
    async_function,
    /// %AsyncFunction.prototype%
    async_function_prototype,
    /// %AsyncGeneratorFunction%
    async_generator_function,
    /// %AsyncGeneratorFunction.prototype%
    async_generator_function_prototype,
    /// %AsyncGeneratorPrototype%
    async_generator_prototype,
    /// %AsyncFromSyncIteratorPrototype%
    async_from_sync_iterator_prototype,
    /// %Promise%
    promise,
    /// %Promise.prototype%
    promise_prototype,
    /// %RegExp%
    regexp,
    /// %RegExp.prototype%
    regexp_prototype,
    /// %eval%
    eval,
    /// %ThrowTypeError%
    throw_type_error,
    /// %Proxy%
    proxy,
    /// %Map.prototype%
    map_prototype,
    /// %Set.prototype%
    set_prototype,
    /// %WeakMap.prototype%
    weakmap_prototype,
    /// %WeakSet.prototype%
    weakset_prototype,
    /// %Date.prototype%
    date_prototype,
    /// %ArrayBuffer.prototype%
    array_buffer_prototype,
    /// %SharedArrayBuffer.prototype%
    shared_array_buffer_prototype,
    /// %DataView.prototype%
    data_view_prototype,
    /// %TypedArray%
    typed_array,
    /// %TypedArray.prototype%
    typed_array_prototype,
    /// %ForInIteratorPrototype%
    for_in_iterator_prototype,
}

/// A global lexical binding (`let`/`const`/`class` at script top level).
#[derive(Debug, Clone)]
pub struct LexBinding {
    /// Value (raw: strings, symbols and BigInts are primitive table entries,
    /// marked escaped when stored; `RawValue::Empty` while in the TDZ).
    pub value: crate::value::RawValue,
    /// Immutable (`const`).
    pub is_const: bool,
}

/// A realm.
#[derive(Debug)]
pub struct Realm {
    /// Intrinsics.
    pub intrinsics: Intrinsics,
    /// The global object.
    pub global: ObjRef,
    /// The global `this` value.
    pub global_this: ObjRef,
    /// The global environment.
    pub global_env: EnvRef,
    /// Declarative part of the global environment: name → index in
    /// `global_lex_values` (bindings are never removed, so indices are
    /// stable and inline caches may keep them).
    pub global_lex: oxide_js_bytecode::hash::FastHashMap<JsStr, u32>,
    /// Values of the global lexical bindings.
    pub global_lex_values: Vec<LexBinding>,
    /// Var names declared by scripts (`[[VarNames]]`).
    pub var_names: oxide_js_bytecode::hash::FastHashSet<JsStr>,
    /// `[[TemplateMap]]`: site id → template object.
    pub templates: HashMap<u64, ObjRef>,
    /// Host-defined data (e.g. `$262` object).
    pub host: Vec<Value>,
    /// Property guards of the built-ins' fast paths (see [`crate::guard`]).
    pub guards: [crate::guard::PropGuard; crate::guard::COUNT],
    /// Released by the host ([`crate::vm::Vm::detach_realm`]): no longer a
    /// root of full collections, alive while something reachable belongs
    /// to it.
    pub detached: bool,
    /// Detached and found unreachable: its contents were dropped and it is
    /// never used again.
    pub dead: bool,
}

impl Realm {
    /// The global lexical binding `name`.
    pub fn lex(&self, name: &JsStr) -> Option<&LexBinding> {
        let i = *self.global_lex.get(name)?;
        self.global_lex_values.get(i as usize)
    }

    /// The global lexical binding `name`, mutably.
    pub fn lex_mut(&mut self, name: &JsStr) -> Option<&mut LexBinding> {
        let i = *self.global_lex.get(name)?;
        self.global_lex_values.get_mut(i as usize)
    }

    /// Whether a global lexical binding `name` exists.
    pub fn lex_contains(&self, name: &JsStr) -> bool {
        self.global_lex.contains_key(name)
    }

    /// Adds (or replaces) a global lexical binding.
    pub fn lex_insert(&mut self, name: JsStr, b: LexBinding) {
        if let Some(&i) = self.global_lex.get(&name) {
            self.global_lex_values[i as usize] = b;
            return;
        }
        self.global_lex
            .insert(name, self.global_lex_values.len() as u32);
        self.global_lex_values.push(b);
    }

    /// Cells whose reachability keeps a detached realm alive, besides the
    /// realm ids that marked cells report (functions, built-ins, global
    /// environments, suspended frames, module namespaces; see
    /// `heap::REFER_REALM`): objects inheriting from its prototypes.
    pub(crate) fn anchors(&self) -> [oxide_js_gc::Handle; 5] {
        [
            self.global.0,
            self.global_this.0,
            self.global_env.0,
            self.intrinsics.object_prototype.0,
            self.intrinsics.function_prototype.0,
        ]
    }

    /// Drops the contents of a dead realm.
    pub(crate) fn release(&mut self) {
        self.dead = true;
        self.intrinsics.extra = FastHashMap::default();
        self.global_lex = Default::default();
        self.global_lex_values = Vec::new();
        self.var_names = Default::default();
        self.templates = HashMap::new();
        self.host = Vec::new();
    }

    pub(crate) fn trace(&self, t: &mut Tracer) {
        self.intrinsics.trace(t);
        t.mark(self.global.0);
        t.mark(self.global_this.0);
        t.mark(self.global_env.0);
        for b in &self.global_lex_values {
            crate::heap::trace_raw_cell(&b.value, t);
        }
        for o in self.templates.values() {
            t.mark(o.0);
        }
        for v in &self.host {
            trace_value(v, t);
        }
        for g in &self.guards {
            g.trace(t);
        }
    }
}

/// The well-known symbols ([§6.1.5.1](https://tc39.es/ecma262/#sec-well-known-symbols)),
/// shared by all realms of an agent.
#[derive(Debug, Clone)]
pub struct WellKnownSymbols {
    /// @@asyncIterator
    pub async_iterator: Symbol,
    /// @@hasInstance
    pub has_instance: Symbol,
    /// @@isConcatSpreadable
    pub is_concat_spreadable: Symbol,
    /// @@iterator
    pub iterator: Symbol,
    /// @@match
    pub match_: Symbol,
    /// @@matchAll
    pub match_all: Symbol,
    /// @@replace
    pub replace: Symbol,
    /// @@search
    pub search: Symbol,
    /// @@species
    pub species: Symbol,
    /// @@split
    pub split: Symbol,
    /// @@toPrimitive
    pub to_primitive: Symbol,
    /// @@toStringTag
    pub to_string_tag: Symbol,
    /// @@unscopables
    pub unscopables: Symbol,
    /// @@dispose
    pub dispose: Symbol,
    /// @@asyncDispose
    pub async_dispose: Symbol,
}

impl Default for WellKnownSymbols {
    fn default() -> Self {
        let s = |d: &str| Symbol::new(Some(JsStr::from(d)));
        WellKnownSymbols {
            async_iterator: s("Symbol.asyncIterator"),
            has_instance: s("Symbol.hasInstance"),
            is_concat_spreadable: s("Symbol.isConcatSpreadable"),
            iterator: s("Symbol.iterator"),
            match_: s("Symbol.match"),
            match_all: s("Symbol.matchAll"),
            replace: s("Symbol.replace"),
            search: s("Symbol.search"),
            species: s("Symbol.species"),
            split: s("Symbol.split"),
            to_primitive: s("Symbol.toPrimitive"),
            to_string_tag: s("Symbol.toStringTag"),
            unscopables: s("Symbol.unscopables"),
            dispose: s("Symbol.dispose"),
            async_dispose: s("Symbol.asyncDispose"),
        }
    }
}
