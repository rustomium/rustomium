//! Environment record operations: slots, global bindings, dynamic (by
//! name) resolution for `with`/`eval`, and declaration instantiation
//! ([§9.1](https://tc39.es/ecma262/#sec-environment-records),
//! [§16.1.7](https://tc39.es/ecma262/#sec-globaldeclarationinstantiation),
//! [§19.2.1.3](https://tc39.es/ecma262/#sec-evaldeclarationinstantiation)).

use oxide_js_bytecode::code::{BindKind, GlobalDecls};

use crate::heap::{Cell, DeclEnv, DynBinding, Env, EnvKind};
use crate::props::PropertyDescriptor;
use crate::realm::LexBinding;
use crate::shape::attrs;
use crate::value::{EnvRef, JsStr, ObjRef, PropertyKey, RawValue, Value};
use crate::vm::{ErrorType, JsResult, Vm};

/// A dynamically resolved binding.
enum DynRef {
    Slot(EnvRef, usize, BindKind),
    Dyn(EnvRef, usize),
    Object(ObjRef),
    GlobalLex(u32),
    GlobalObj(u32),
    Unresolvable(u32),
}

impl Vm {
    /// The raw value of slot `slot` of declarative environment `e`
    /// (following module import links).
    #[inline]
    pub(crate) fn env_slot_raw(&self, e: EnvRef, slot: u32) -> RawValue {
        match &self.env(e).kind {
            EnvKind::Decl(d) => {
                if let Some(Some((target, ts))) = d.imports.get(slot as usize) {
                    return self.env_slot_raw(*target, *ts);
                }
                d.slots.get(slot as usize).copied().unwrap_or_default()
            }
            _ => RawValue::Undefined,
        }
    }

    pub(crate) fn env_slot_get(&self, e: EnvRef, slot: u32) -> Value {
        self.shapes.prims.val(&self.env_slot_raw(e, slot))
    }

    /// Stores raw value `r` (valid: from raw storage or just entered) into
    /// slot `slot` of declarative environment `e`.
    #[inline]
    pub(crate) fn env_slot_set_raw(&mut self, e: EnvRef, slot: u32, r: RawValue) {
        if let Cell::Env(Env {
            kind: EnvKind::Decl(d),
            ..
        }) = self.cell_mut_storing_raw(e.0, &r)
            && let Some(s) = d.slots.get_mut(slot as usize)
        {
            *s = r;
        }
    }

    pub(crate) fn env_slot_set(&mut self, e: EnvRef, slot: u32, v: Value) {
        let r = self.shapes.prims.raw(&v);
        self.env_slot_set_raw(e, slot, r);
    }

    pub(crate) fn copy_env(&mut self, e: EnvRef) -> EnvRef {
        let env = self.env(e);
        let parent = env.parent;
        let EnvKind::Decl(d) = &env.kind else {
            return e;
        };
        let copy = DeclEnv {
            scope: d.scope.clone(),
            slots: d.slots.clone(),
            dynamic: d.dynamic.clone(),
            imports: Vec::new(),
        };
        self.alloc_env(Env {
            parent,
            kind: EnvKind::Decl(copy),
        })
    }

    // ------------------------------------------------------------ globals

    fn global_obj(&self, realm: u32) -> ObjRef {
        self.realms[realm as usize].global
    }

    pub(crate) fn global_get(
        &mut self,
        fi: usize,
        name: &JsStr,
        or_undef: bool,
    ) -> JsResult<Value> {
        let realm = self.frames[fi].realm;
        if let Some(b) = self.realms[realm as usize].lex(name) {
            if matches!(b.value, RawValue::Empty) {
                return Err(self.throw_error(
                    ErrorType::Reference,
                    &format!("Cannot access '{name}' before initialization"),
                ));
            }
            return Ok(self.shapes.prims.val(&b.value));
        }
        let g = self.global_obj(realm);
        let key = PropertyKey::from_str_value(name.clone());
        // Fast path: own data property of an ordinary global.
        if let Some(d) = self.ordinary_get_own(g, &key)
            && !matches!(
                self.obj_for_kind(g).kind,
                crate::object::ObjectKind::Proxy(_)
            )
        {
            if let Some(v) = d.value {
                return Ok(v);
            }
            return self.get(g, &key, &Value::Object(g));
        }
        if self.has_property(g, &key)? {
            return self.get(g, &key, &Value::Object(g));
        }
        if or_undef {
            return Ok(Value::Undefined);
        }
        Err(self.throw_error(ErrorType::Reference, &format!("{name} is not defined")))
    }

    pub(crate) fn global_set(
        &mut self,
        fi: usize,
        name: &JsStr,
        v: Value,
        strict: bool,
    ) -> JsResult<()> {
        let realm = self.frames[fi].realm;
        if let Some(b) = self.realms[realm as usize].lex(name) {
            if matches!(b.value, RawValue::Empty) {
                return Err(self.throw_error(
                    ErrorType::Reference,
                    &format!("Cannot access '{name}' before initialization"),
                ));
            }
            if b.is_const {
                return Err(self.type_error(&format!("Assignment to constant variable '{name}'")));
            }
            let r = self.shapes.prims.raw_heap(&v);
            if let Some(b) = self.realms[realm as usize].lex_mut(name) {
                b.value = r;
            }
            return Ok(());
        }
        let g = self.global_obj(realm);
        let key = PropertyKey::from_str_value(name.clone());
        if strict && !self.has_property(g, &key)? {
            return Err(self.throw_error(ErrorType::Reference, &format!("{name} is not defined")));
        }
        let ok = self.set(g, key, v, &Value::Object(g))?;
        if !ok && strict {
            return Err(self.type_error(&format!("Cannot assign to read only property '{name}'")));
        }
        Ok(())
    }

    fn has_restricted_global(&mut self, realm: u32, name: &JsStr) -> JsResult<bool> {
        let g = self.global_obj(realm);
        let d = self.get_own_property(g, &PropertyKey::from_str_value(name.clone()))?;
        Ok(d.is_some_and(|d| d.configurable != Some(true)))
    }

    fn can_declare_global_var(&mut self, realm: u32, name: &JsStr) -> JsResult<bool> {
        let g = self.global_obj(realm);
        let key = PropertyKey::from_str_value(name.clone());
        if self.get_own_property(g, &key)?.is_some() {
            return Ok(true);
        }
        self.is_extensible(g)
    }

    fn can_declare_global_function(&mut self, realm: u32, name: &JsStr) -> JsResult<bool> {
        let g = self.global_obj(realm);
        let key = PropertyKey::from_str_value(name.clone());
        match self.get_own_property(g, &key)? {
            None => self.is_extensible(g),
            Some(d) => Ok(d.configurable == Some(true)
                || (d.is_data() && d.writable == Some(true) && d.enumerable == Some(true))),
        }
    }

    fn create_global_var_binding(
        &mut self,
        realm: u32,
        name: &JsStr,
        deletable: bool,
    ) -> JsResult<()> {
        let g = self.global_obj(realm);
        let key = PropertyKey::from_str_value(name.clone());
        let has = self.get_own_property(g, &key)?.is_some();
        if !has && self.is_extensible(g)? {
            let a = if deletable {
                attrs::WEC
            } else {
                attrs::WRITABLE | attrs::ENUMERABLE
            };
            self.define_property_or_throw(g, key, PropertyDescriptor::data(Value::Undefined, a))?;
        }
        self.realms[realm as usize].var_names.insert(name.clone());
        Ok(())
    }

    pub(crate) fn create_global_function_binding(
        &mut self,
        fi: usize,
        name: JsStr,
        v: Value,
        deletable: bool,
    ) -> JsResult<()> {
        let realm = self.frames[fi].realm;
        let g = self.global_obj(realm);
        let key = PropertyKey::from_str_value(name.clone());
        let existing = self.get_own_property(g, &key)?;
        let desc = if existing.is_none() || existing.is_some_and(|d| d.configurable == Some(true)) {
            let a = if deletable {
                attrs::WEC
            } else {
                attrs::WRITABLE | attrs::ENUMERABLE
            };
            PropertyDescriptor::data(v.clone(), a)
        } else {
            PropertyDescriptor {
                value: Some(v.clone()),
                ..Default::default()
            }
        };
        self.define_property_or_throw(g, key.clone(), desc)?;
        self.set(g, key, v, &Value::Object(g))?;
        self.realms[realm as usize].var_names.insert(name);
        Ok(())
    }

    pub(crate) fn global_declaration_instantiation(
        &mut self,
        fi: usize,
        d: &GlobalDecls,
    ) -> JsResult<()> {
        let realm = self.frames[fi].realm;
        for (name, _) in &d.lexicals {
            if self.realms[realm as usize].lex_contains(name) {
                return Err(self.throw_error(
                    ErrorType::Syntax,
                    &format!("Identifier '{name}' has already been declared"),
                ));
            }
            if self.has_restricted_global(realm, name)? {
                return Err(self.throw_error(
                    ErrorType::Syntax,
                    &format!("Identifier '{name}' has already been declared"),
                ));
            }
        }
        for name in d.vars.iter().chain(&d.functions) {
            if self.realms[realm as usize].lex_contains(name) {
                return Err(self.throw_error(
                    ErrorType::Syntax,
                    &format!("Identifier '{name}' has already been declared"),
                ));
            }
        }
        for name in &d.functions {
            if !self.can_declare_global_function(realm, name)? {
                return Err(self.type_error(&format!("Cannot declare global function '{name}'")));
            }
        }
        for name in &d.vars {
            if !self.can_declare_global_var(realm, name)? {
                return Err(self.type_error(&format!("Cannot declare global variable '{name}'")));
            }
        }
        // Annex B.3.2.2.
        for name in &d.annex_b_functions {
            if d.lexicals.iter().any(|(n, _)| n == name) || d.functions.contains(name) {
                continue;
            }
            if self.realms[realm as usize].lex_contains(name) {
                continue;
            }
            if self.can_declare_global_var(realm, name)? {
                self.create_global_var_binding(realm, name, false)?;
            }
        }
        for (name, is_const) in &d.lexicals {
            self.realms[realm as usize].lex_insert(
                name.clone(),
                LexBinding {
                    value: RawValue::Empty,
                    is_const: *is_const,
                },
            );
        }
        for name in &d.vars {
            self.create_global_var_binding(realm, name, false)?;
        }
        Ok(())
    }

    /// The variable environment for sloppy eval declarations.
    fn var_env_from(&self, start: EnvRef) -> EnvRef {
        let mut e = start;
        loop {
            let env = self.env(e);
            match &env.kind {
                EnvKind::Decl(d) if d.scope.is_var_scope => return e,
                EnvKind::Global(_) => return e,
                _ => {}
            }
            match env.parent {
                Some(p) => e = p,
                None => return e,
            }
        }
    }

    pub(crate) fn eval_declaration_instantiation(
        &mut self,
        fi: usize,
        d: &GlobalDecls,
    ) -> JsResult<()> {
        let start = self.frames[fi].env;
        let var_env = self.var_env_from(start);
        let names: Vec<JsStr> = d.vars.iter().chain(&d.functions).cloned().collect();
        let realm = self.frames[fi].realm;
        let is_global = matches!(self.env(var_env).kind, EnvKind::Global(_));
        if is_global {
            for n in &names {
                if self.realms[realm as usize].lex_contains(n) {
                    return Err(self.throw_error(
                        ErrorType::Syntax,
                        &format!("Identifier '{n}' has already been declared"),
                    ));
                }
            }
        }
        // Lexical conflicts between the eval and its variable environment.
        let mut e = start;
        loop {
            let env = self.env(e);
            if let EnvKind::Decl(decl) = &env.kind {
                for n in &names {
                    if let Some(i) = decl.scope.slot_of(n) {
                        let k = decl.scope.kinds[i];
                        let conflict = if e == var_env {
                            k.is_lexical()
                        } else {
                            k != BindKind::Catch
                                && !matches!(k, BindKind::Special | BindKind::Hidden)
                        };
                        if conflict {
                            return Err(self.throw_error(
                                ErrorType::Syntax,
                                &format!("Identifier '{n}' has already been declared"),
                            ));
                        }
                    }
                }
            }
            if e == var_env {
                break;
            }
            match env.parent {
                Some(p) => e = p,
                None => break,
            }
        }
        // Annex B.3.2.3: block functions that can become vars.
        let mut annex = Vec::new();
        'names: for n in &d.annex_b_functions {
            if d.functions.contains(n) || d.lexicals.iter().any(|(l, _)| l == n) {
                continue;
            }
            let mut e = start;
            while e != var_env {
                let env = self.env(e);
                if let EnvKind::Decl(decl) = &env.kind
                    && (decl.scope.slot_of(n).is_some()
                        || decl.dynamic.iter().any(|b| b.name == *n))
                {
                    continue 'names;
                }
                match env.parent {
                    Some(p) => e = p,
                    None => break,
                }
            }
            if is_global {
                if self.realms[realm as usize].lex_contains(n)
                    || !self.can_declare_global_var(realm, n)?
                {
                    continue;
                }
            } else if let EnvKind::Decl(decl) = &self.env(var_env).kind
                && decl
                    .scope
                    .slot_of(n)
                    .is_some_and(|i| decl.scope.kinds[i].is_lexical())
            {
                continue;
            }
            annex.push(n.clone());
        }
        if is_global {
            for n in &annex {
                self.create_global_var_binding(realm, n, true)?;
            }
        } else {
            for n in &annex {
                self.ensure_decl_binding(var_env, n);
            }
        }
        if is_global {
            for n in &d.functions {
                if !self.can_declare_global_function(realm, n)? {
                    return Err(self.type_error(&format!("Cannot declare global function '{n}'")));
                }
            }
            for n in &d.vars {
                if !self.can_declare_global_var(realm, n)? {
                    return Err(self.type_error(&format!("Cannot declare global variable '{n}'")));
                }
            }
            for n in &d.vars {
                self.create_global_var_binding(realm, n, true)?;
            }
        } else {
            for n in &names {
                self.ensure_decl_binding(var_env, n);
            }
        }
        Ok(())
    }

    fn ensure_decl_binding(&mut self, e: EnvRef, name: &JsStr) {
        if let EnvKind::Decl(d) = &mut self.env_mut(e).kind
            && d.scope.slot_of(name).is_none()
            && !d.dynamic.iter().any(|b| b.name == *name)
        {
            d.dynamic.push(DynBinding {
                name: name.clone(),
                value: Value::Undefined,
            });
        }
    }

    /// Annex B.3.2.3 evaluation-time copy into the variable environment.
    pub(crate) fn eval_annex_b_set(&mut self, fi: usize, name: JsStr, v: Value) -> JsResult<()> {
        let start = self.frames[fi].env;
        let var_env = self.var_env_from(start);
        if let EnvKind::Global(r) = self.env(var_env).kind {
            if !self.realms[r as usize].var_names.contains(&name) {
                return Ok(());
            }
            let g = self.global_obj(r);
            self.set(g, PropertyKey::from_str_value(name), v, &Value::Object(g))?;
            return Ok(());
        }
        self.decl_env_set_by_name(var_env, &name, v);
        Ok(())
    }

    pub(crate) fn eval_declare_function(
        &mut self,
        fi: usize,
        name: JsStr,
        v: Value,
    ) -> JsResult<()> {
        let start = self.frames[fi].env;
        let var_env = self.var_env_from(start);
        if matches!(self.env(var_env).kind, EnvKind::Global(_)) {
            return self.create_global_function_binding(fi, name, v, true);
        }
        self.ensure_decl_binding(var_env, &name);
        self.decl_env_set_by_name(var_env, &name, v);
        Ok(())
    }

    /// Sets the binding `name` (a slot or a dynamic binding) of
    /// declarative environment `e`, if it has one.
    fn decl_env_set_by_name(&mut self, e: EnvRef, name: &JsStr, v: Value) {
        let slot = match &self.env(e).kind {
            EnvKind::Decl(d) => d.scope.slot_of(name),
            _ => return,
        };
        match slot {
            Some(i) => self.env_slot_set(e, i as u32, v),
            None => {
                if let EnvKind::Decl(d) = &mut self.env_mut(e).kind
                    && let Some(b) = d.dynamic.iter_mut().find(|b| b.name == *name)
                {
                    b.value = v;
                }
            }
        }
    }

    // ------------------------------------------------- dynamic resolution

    fn resolve_dyn(&mut self, fi: usize, name: &JsStr) -> JsResult<DynRef> {
        let mut e = self.frames[fi].env;
        let key = PropertyKey::from_str_value(name.clone());
        loop {
            let (parent, found) = {
                let env = self.env(e);
                let found = match &env.kind {
                    EnvKind::Decl(d) => {
                        if let Some(i) = d.scope.slot_of(name) {
                            Some(DynRef::Slot(e, i, d.scope.kinds[i]))
                        } else {
                            d.dynamic
                                .iter()
                                .position(|b| b.name == *name)
                                .map(|i| DynRef::Dyn(e, i))
                        }
                    }
                    EnvKind::Object(_) => None,
                    EnvKind::Global(r) => {
                        let r = *r;
                        if self.realms[r as usize].lex_contains(name) {
                            Some(DynRef::GlobalLex(r))
                        } else {
                            Some(DynRef::GlobalObj(r))
                        }
                    }
                };
                (env.parent, found)
            };
            if let Some(DynRef::GlobalObj(r)) = found {
                let g = self.global_obj(r);
                if self.has_property(g, &key)? {
                    return Ok(DynRef::GlobalObj(r));
                }
                return Ok(DynRef::Unresolvable(r));
            }
            if let Some(f) = found {
                return Ok(f);
            }
            if let EnvKind::Object(o) = self.env(e).kind
                && self.has_property(o, &key)?
            {
                {
                    let unscopables = PropertyKey::Symbol(self.symbols.unscopables.clone());
                    let u = self.get(o, &unscopables, &Value::Object(o))?;
                    let blocked = match u {
                        Value::Object(uo) => {
                            let b = self.get(uo, &key, &Value::Object(uo))?;
                            self.truthy(&b)
                        }
                        _ => false,
                    };
                    if !blocked {
                        return Ok(DynRef::Object(o));
                    }
                }
            }
            match parent {
                Some(p) => e = p,
                None => {
                    let r = self.frames[fi].realm;
                    return Ok(DynRef::Unresolvable(r));
                }
            }
        }
    }

    /// Looks up a binding by name; returns (value, reference `this`).
    pub(crate) fn dyn_get(
        &mut self,
        fi: usize,
        name: &JsStr,
        or_undef: bool,
    ) -> JsResult<(Value, Value)> {
        let key = PropertyKey::from_str_value(name.clone());
        match self.resolve_dyn(fi, name)? {
            DynRef::Slot(e, i, _) => {
                let v = self.env_slot_get(e, i as u32);
                if matches!(v, Value::Empty) {
                    return Err(self.throw_error(
                        ErrorType::Reference,
                        &format!("Cannot access '{name}' before initialization"),
                    ));
                }
                Ok((v, Value::Undefined))
            }
            DynRef::Dyn(e, i) => {
                let v = match &self.env(e).kind {
                    EnvKind::Decl(d) => d.dynamic[i].value.clone(),
                    _ => Value::Undefined,
                };
                Ok((v, Value::Undefined))
            }
            DynRef::Object(o) => {
                if !self.has_property(o, &key)? {
                    if self.frames[fi].code.strict && !or_undef {
                        return Err(self
                            .throw_error(ErrorType::Reference, &format!("{name} is not defined")));
                    }
                    return Ok((Value::Undefined, Value::Object(o)));
                }
                let v = self.get(o, &key, &Value::Object(o))?;
                Ok((v, Value::Object(o)))
            }
            DynRef::GlobalLex(r) => {
                let b = self.realms[r as usize].lex(name).map(|b| b.value);
                match b {
                    Some(v) if !matches!(v, RawValue::Empty) => {
                        Ok((self.shapes.prims.val(&v), Value::Undefined))
                    }
                    _ => Err(self.throw_error(
                        ErrorType::Reference,
                        &format!("Cannot access '{name}' before initialization"),
                    )),
                }
            }
            DynRef::GlobalObj(r) => {
                let g = self.global_obj(r);
                let v = self.get(g, &key, &Value::Object(g))?;
                Ok((v, Value::Undefined))
            }
            DynRef::Unresolvable(_) => {
                if or_undef {
                    Ok((Value::Undefined, Value::Undefined))
                } else {
                    Err(self.throw_error(ErrorType::Reference, &format!("{name} is not defined")))
                }
            }
        }
    }

    /// PutValue on a dynamically resolved name.
    pub(crate) fn dyn_set(&mut self, fi: usize, name: &JsStr, v: Value) -> JsResult<()> {
        let strict = self.frames[fi].code.strict;
        let key = PropertyKey::from_str_value(name.clone());
        match self.resolve_dyn(fi, name)? {
            DynRef::Slot(e, i, kind) => {
                let cur = self.env_slot_get(e, i as u32);
                // `this` (derived constructors) may be initialized via StaName.
                if name.eq_str("this") {
                    self.env_slot_set(e, i as u32, v);
                    return Ok(());
                }
                if matches!(cur, Value::Empty) {
                    return Err(self.throw_error(
                        ErrorType::Reference,
                        &format!("Cannot access '{name}' before initialization"),
                    ));
                }
                if kind.is_immutable() {
                    if kind == BindKind::FuncName && !strict {
                        return Ok(());
                    }
                    return Err(
                        self.type_error(&format!("Assignment to constant variable '{name}'"))
                    );
                }
                self.env_slot_set(e, i as u32, v);
                Ok(())
            }
            DynRef::Dyn(e, i) => {
                if let EnvKind::Decl(d) = &mut self.env_mut(e).kind {
                    d.dynamic[i].value = v;
                }
                Ok(())
            }
            DynRef::Object(o) => {
                let still = self.has_property(o, &key)?;
                if !still && strict {
                    return Err(
                        self.throw_error(ErrorType::Reference, &format!("{name} is not defined"))
                    );
                }
                let ok = self.set(o, key, v, &Value::Object(o))?;
                if !ok && strict {
                    return Err(
                        self.type_error(&format!("Cannot assign to read only property '{name}'"))
                    );
                }
                Ok(())
            }
            DynRef::GlobalLex(_) | DynRef::GlobalObj(_) => self.global_set(fi, name, v, strict),
            DynRef::Unresolvable(r) => {
                if strict {
                    return Err(
                        self.throw_error(ErrorType::Reference, &format!("{name} is not defined"))
                    );
                }
                let g = self.global_obj(r);
                self.set(g, key, v, &Value::Object(g))?;
                Ok(())
            }
        }
    }

    fn env_depth_of(&self, fi: usize, target: Option<EnvRef>) -> Option<u32> {
        let mut e = self.frames[fi].env;
        let mut d = 0;
        loop {
            let env = self.env(e);
            let hit = match target {
                Some(t) => t == e,
                None => matches!(env.kind, EnvKind::Global(_)),
            };
            if hit {
                return Some(d);
            }
            e = env.parent?;
            d += 1;
        }
    }

    /// Resolves a name now: the `with` object holding it, the environment
    /// depth (Number) of a declarative/global binding, or the hole if
    /// unresolvable.
    pub(crate) fn dyn_resolve_base(&mut self, fi: usize, name: &JsStr) -> JsResult<Value> {
        let r = self.resolve_dyn(fi, name)?;
        let depth = match r {
            DynRef::Object(o) => return Ok(Value::Object(o)),
            DynRef::Slot(e, ..) | DynRef::Dyn(e, _) => self.env_depth_of(fi, Some(e)),
            DynRef::GlobalLex(_) | DynRef::GlobalObj(_) => self.env_depth_of(fi, None),
            DynRef::Unresolvable(_) => None,
        };
        Ok(depth.map_or(Value::Empty, |d| Value::Number(f64::from(d))))
    }

    fn ref_env(&self, fi: usize, d: f64) -> EnvRef {
        let mut e = self.frames[fi].env;
        for _ in 0..d as u32 {
            e = self.env(e).parent.unwrap_or(e);
        }
        e
    }

    /// GetValue through a pre-resolved reference.
    pub(crate) fn dyn_get_ref(&mut self, fi: usize, name: &JsStr, base: &Value) -> JsResult<Value> {
        match base {
            Value::Object(o) => {
                let key = PropertyKey::from_str_value(name.clone());
                if !self.has_property(*o, &key)? {
                    if self.frames[fi].code.strict {
                        return Err(self
                            .throw_error(ErrorType::Reference, &format!("{name} is not defined")));
                    }
                    return Ok(Value::Undefined);
                }
                self.get(*o, &key, base)
            }
            Value::Number(d) => {
                let e = self.ref_env(fi, *d);
                let found = match &self.env(e).kind {
                    EnvKind::Decl(decl) => {
                        if let Some(i) = decl.scope.slot_of(name) {
                            Some(self.env_slot_get(e, i as u32))
                        } else {
                            decl.dynamic
                                .iter()
                                .find(|b| b.name == *name)
                                .map(|b| b.value.clone())
                        }
                    }
                    EnvKind::Global(_) => return self.global_get(fi, name, false),
                    EnvKind::Object(_) => None,
                };
                match found {
                    Some(Value::Empty) => Err(self.throw_error(
                        ErrorType::Reference,
                        &format!("Cannot access '{name}' before initialization"),
                    )),
                    Some(v) => Ok(v),
                    None => Ok(self.dyn_get(fi, name, false)?.0),
                }
            }
            _ => Ok(self.dyn_get(fi, name, false)?.0),
        }
    }

    /// PutValue through a pre-resolved reference.
    pub(crate) fn dyn_set_ref(
        &mut self,
        fi: usize,
        name: &JsStr,
        base: &Value,
        v: Value,
    ) -> JsResult<()> {
        let strict = self.frames[fi].code.strict;
        match base {
            Value::Object(o) => {
                let key = PropertyKey::from_str_value(name.clone());
                let still = self.has_property(*o, &key)?;
                if !still && strict {
                    return Err(
                        self.throw_error(ErrorType::Reference, &format!("{name} is not defined"))
                    );
                }
                let ok = self.set(*o, key, v, base)?;
                if !ok && strict {
                    return Err(
                        self.type_error(&format!("Cannot assign to read only property '{name}'"))
                    );
                }
                Ok(())
            }
            Value::Number(d) => {
                let e = self.ref_env(fi, *d);
                enum Target {
                    Slot(usize, oxide_js_bytecode::code::BindKind),
                    Dyn(usize),
                    Global,
                    Other,
                }
                let t = match &self.env(e).kind {
                    EnvKind::Decl(decl) => match decl.scope.slot_of(name) {
                        Some(i) => Target::Slot(i, decl.scope.kinds[i]),
                        None => match decl.dynamic.iter().position(|b| b.name == *name) {
                            Some(i) => Target::Dyn(i),
                            None => Target::Other,
                        },
                    },
                    EnvKind::Global(_) => Target::Global,
                    EnvKind::Object(_) => Target::Other,
                };
                match t {
                    Target::Slot(i, kind) => {
                        if matches!(self.env_slot_get(e, i as u32), Value::Empty) {
                            return Err(self.throw_error(
                                ErrorType::Reference,
                                &format!("Cannot access '{name}' before initialization"),
                            ));
                        }
                        if kind.is_immutable() {
                            if kind == BindKind::FuncName && !strict {
                                return Ok(());
                            }
                            return Err(self
                                .type_error(&format!("Assignment to constant variable '{name}'")));
                        }
                        self.env_slot_set(e, i as u32, v);
                        Ok(())
                    }
                    Target::Dyn(i) => {
                        if let EnvKind::Decl(d) = &mut self.env_mut(e).kind {
                            d.dynamic[i].value = v;
                        }
                        Ok(())
                    }
                    Target::Global => self.global_set(fi, name, v, strict),
                    Target::Other => self.dyn_set(fi, name, v),
                }
            }
            _ => self.dyn_set(fi, name, v),
        }
    }

    pub(crate) fn dyn_delete(&mut self, fi: usize, name: &JsStr) -> JsResult<bool> {
        let key = PropertyKey::from_str_value(name.clone());
        match self.resolve_dyn(fi, name)? {
            DynRef::Slot(..) | DynRef::GlobalLex(_) => Ok(false),
            DynRef::Dyn(e, i) => {
                if let EnvKind::Decl(d) = &mut self.env_mut(e).kind {
                    d.dynamic.remove(i);
                }
                Ok(true)
            }
            DynRef::Object(o) => self.delete(o, &key),
            DynRef::GlobalObj(r) => {
                let g = self.global_obj(r);
                let ok = self.delete(g, &key)?;
                if ok {
                    self.realms[r as usize].var_names.remove(name);
                }
                Ok(ok)
            }
            DynRef::Unresolvable(_) => Ok(true),
        }
    }

    /// Finds a function-level special binding (`this`, `new.target`, `%fn`).
    pub(crate) fn dyn_special(&self, fi: usize, name: &JsStr) -> Value {
        let mut e = self.frames[fi].env;
        loop {
            let env = self.env(e);
            match &env.kind {
                EnvKind::Decl(d) if d.scope.is_function_scope => {
                    if let Some(i) = d.scope.slot_of(name) {
                        return self.shapes.prims.val(&d.slots[i]);
                    }
                }
                EnvKind::Global(r) => {
                    if name.eq_str("this") {
                        return Value::Object(self.realms[*r as usize].global_this);
                    }
                    return Value::Undefined;
                }
                _ => {}
            }
            match env.parent {
                Some(p) => e = p,
                None => return Value::Undefined,
            }
        }
    }
}
