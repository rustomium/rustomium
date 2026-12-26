//! Module records, linking and evaluation
//! ([§16.2.1](https://tc39.es/ecma262/#sec-module-semantics)), namespace
//! objects ([§10.4.6](https://tc39.es/ecma262/#sec-module-namespace-exotic-objects)),
//! dynamic `import()` and `import.meta`.
//!
//! Modules are loaded synchronously through [`Vm::module_loader`]; an
//! `import()` may wait for its graph first ([`Vm::import_gate`]). Graph
//! evaluation runs modules in post-order; a module with top-level `await`
//! is run as an async coroutine and the remaining modules continue when
//! its promise settles.

use std::rc::Rc;

use oxide_js_bytecode::code::CodeBlock;
use oxide_js_bytecode::{ModuleExport, ModuleInfo};
use oxide_js_gc::Tracer;
use oxide_js_parser::ast::ImportPhase;

use crate::heap::{EnvKind, trace_value};
use crate::imagestore;
use crate::interp::{Frame, Outcome};
use crate::object::{CallCtx, JsObject, NamespaceData, ObjectKind, RealmId};
use crate::props::PropertyDescriptor;
use crate::shape::attrs;
use crate::value::{EnvRef, JsStr, ObjRef, PropertyKey, Value};
use crate::vm::{ErrorType, JsResult, Throw, Vm};

/// A script record (for `[[ScriptOrModule]]`).
#[derive(Debug, Clone)]
pub struct ScriptRecord {
    /// Realm.
    pub realm: RealmId,
    /// Script URL or file name (for stack traces).
    pub path: std::rc::Rc<str>,
    /// The line and column (from 1) in that file at which its text starts.
    pub start: (u32, u32),
}

/// Encodes a script index in a `script_or_module` value.
pub fn script_ref(id: u32) -> u32 {
    id | 0x8000_0000
}

/// Host module loader: `(referrer path, specifier, type)` → `(resolved path,
/// source)`. The type is [`MODULE_JS`], [`MODULE_JSON`] or [`MODULE_TEXT`].
pub type ModuleLoader = Box<dyn FnMut(&str, &str, u8) -> Result<(String, String), String>>;

/// Asked with the arguments of a [`ModuleLoader`] and a number before an
/// `import()` loads its module. `true`: the host is still fetching the module
/// or what it imports; it calls [`Vm::continue_import`] with the number when
/// that is over.
pub type ImportGate = Box<dyn FnMut(&str, &str, u8, u64) -> bool>;

/// An `import()` that waits for the host.
#[derive(Debug)]
pub(crate) struct WaitingImport {
    id: u64,
    pub(crate) job: Value,
    pub(crate) context: Value,
}

/// Module status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleStatus {
    /// Loaded, not linked.
    Unlinked,
    /// Being linked.
    Linking,
    /// Linked.
    Linked,
    /// Being evaluated.
    Evaluating,
    /// Evaluated (possibly with an error).
    Evaluated,
}

/// A source text module record.
#[derive(Debug)]
pub struct ModuleRecord {
    /// Resolved path (cache key and import base).
    pub path: String,
    /// Realm.
    pub realm: RealmId,
    /// Status.
    pub status: ModuleStatus,
    /// Body code.
    pub code: Option<Rc<CodeBlock>>,
    /// Static information.
    pub info: ModuleInfo,
    /// Module environment.
    pub env: Option<EnvRef>,
    /// Module index of each request.
    pub requested: Vec<u32>,
    /// The request (an index in `info.requests`) that could not be loaded:
    /// the module cannot be used.
    pub failed_request: Option<usize>,
    /// Namespace object.
    pub namespace: Option<ObjRef>,
    /// Deferred namespace object (`import defer`).
    pub deferred_namespace: Option<ObjRef>,
    /// Evaluation error.
    pub error: Option<Value>,
    /// `import.meta`.
    pub meta: Option<ObjRef>,
    /// Pending evaluation promise (async modules).
    pub promise: Option<Value>,
    /// Synthetic default export (JSON modules).
    pub synthetic: Option<Value>,
}

impl ModuleRecord {
    /// Drops the contents of a module of a dead realm (see
    /// [`crate::vm::Vm::detach_realm`]).
    pub(crate) fn release(&mut self) {
        self.code = None;
        self.env = None;
        self.namespace = None;
        self.deferred_namespace = None;
        self.error = None;
        self.meta = None;
        self.promise = None;
        self.synthetic = None;
    }

    pub(crate) fn trace(&self, t: &mut Tracer) {
        if let Some(e) = self.env {
            t.mark(e.0);
        }
        if let Some(n) = self.namespace {
            t.mark(n.0);
        }
        if let Some(n) = self.deferred_namespace {
            t.mark(n.0);
        }
        if let Some(m) = self.meta {
            t.mark(m.0);
        }
        if let Some(e) = &self.error {
            trace_value(e, t);
        }
        if let Some(p) = &self.promise {
            trace_value(p, t);
        }
        if let Some(s) = &self.synthetic {
            trace_value(s, t);
        }
    }
}

/// A JavaScript module (no `type` import attribute).
pub const MODULE_JS: u8 = 0;
/// A JSON module (`with { type: "json" }`).
pub const MODULE_JSON: u8 = 1;
/// A text module (`with { type: "text" }`).
pub const MODULE_TEXT: u8 = 2;

fn module_kind(t: &JsStr) -> Option<u8> {
    if t.eq_str("json") {
        Some(MODULE_JSON)
    } else if t.eq_str("text") {
        Some(MODULE_TEXT)
    } else {
        None
    }
}

/// Where an export resolves.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Resolved {
    Binding(u32, u32),
    Namespace(u32),
}

#[derive(Debug)]
enum Resolution {
    Found(Resolved),
    NotFound,
    Ambiguous,
}

impl Vm {
    fn referrer_path(&self, sm: Option<u32>) -> String {
        match sm {
            Some(i) if i & 0x8000_0000 == 0 => self
                .modules
                .get(i as usize)
                .map(|m| m.path.clone())
                .unwrap_or_default(),
            _ => self.script_path.clone(),
        }
    }

    /// Loads (or finds) the module at `specifier` relative to `referrer` and
    /// all of its dependencies.
    /// `kind`: [`MODULE_JS`], [`MODULE_JSON`] or [`MODULE_TEXT`] (the
    /// `type` import attribute).
    fn load_module(&mut self, referrer: &str, specifier: &str, kind: u8) -> JsResult<u32> {
        let Some(loader) = self.module_loader.as_mut() else {
            return Err(self.type_error("no module loader"));
        };
        let (path, source) = match loader(referrer, specifier, kind) {
            Ok(r) => r,
            Err(e) => {
                return Err(self.type_error(&format!("Cannot load module '{specifier}': {e}")));
            }
        };
        // A JSON or text module is a different module than the JavaScript
        // module of the same file.
        let path = match kind {
            MODULE_JSON => format!("{path}\0json"),
            MODULE_TEXT => format!("{path}\0text"),
            _ => path,
        };
        // The module map is per realm: another window (a frame's next
        // document) imports its own instance of the same URL.
        let realm = self.realm;
        if let Some(i) = self
            .modules
            .iter()
            .position(|m| m.path == path && m.realm == realm)
        {
            self.module_loaded(i as u32)?;
            return Ok(i as u32);
        }
        if kind != MODULE_JS {
            let v = if kind == MODULE_TEXT {
                Value::str(&source)
            } else {
                self.parse_json_module(&source)?
            };
            let idx = self.modules.len() as u32;
            let info = ModuleInfo {
                requests: Vec::new(),
                imports: Vec::new(),
                exports: vec![ModuleExport::Local {
                    name: JsStr::from("default"),
                    slot: 0,
                }],
                functions: Vec::new(),
                env: Rc::new(oxide_js_bytecode::code::ScopeInfo {
                    names: vec![JsStr::from("*default*")],
                    kinds: vec![oxide_js_bytecode::code::BindKind::Var],
                    is_var_scope: true,
                    is_function_scope: false,
                }),
                has_tla: false,
            };
            self.modules.push(ModuleRecord {
                path,
                realm: self.realm,
                status: ModuleStatus::Unlinked,
                code: None,
                info,
                env: None,
                requested: Vec::new(),
                failed_request: None,
                namespace: None,
                deferred_namespace: None,
                error: None,
                meta: None,
                promise: None,
                synthetic: Some(v),
            });
            return Ok(idx);
        }
        self.add_module(path, &source)
    }

    /// Fails if a dependency of module `m` could not be loaded, for the
    /// reason that one has (the loader is asked for it again).
    pub fn module_loaded(&mut self, m: u32) -> JsResult<()> {
        let rec = &self.modules[m as usize];
        let Some(request) = rec.failed_request.and_then(|i| rec.info.requests.get(i)) else {
            return Ok(());
        };
        let (path, request) = (rec.path.clone(), request.clone());
        self.load_request(&path, &request)?;
        Err(self.type_error(&format!(
            "Cannot load module '{path}': a dependency failed to load"
        )))
    }

    /// Loads a module another one (at `path`) requests.
    fn load_request(
        &mut self,
        path: &str,
        request: &oxide_js_bytecode::ModuleRequest,
    ) -> JsResult<u32> {
        let mut kind = MODULE_JS;
        for (k, v) in &request.attributes {
            if k.eq_str("type") {
                kind = match module_kind(v) {
                    Some(kind) => kind,
                    None => return Err(self.type_error("unsupported import attribute")),
                };
            }
        }
        self.load_module(path, &request.specifier.to_rust_string(), kind)
    }

    fn parse_json_module(&mut self, source: &str) -> JsResult<Value> {
        let json = self
            .intrinsic("JSON")
            .map(Value::Object)
            .unwrap_or_default();
        let parse = self.get_v(&json, &PropertyKey::from_static("parse"))?;
        self.call(&parse, json, &[Value::str(source)])
    }

    /// The code of module `source` from the image that an earlier VM of
    /// this process left ([`imagestore`]).
    fn module_from_image(&mut self, source: &str) -> Option<(Rc<CodeBlock>, ModuleInfo)> {
        let (image, cacheable) = imagestore::get(imagestore::Kind::Module, source)?;
        let (code, info) = oxide_js_bytecode::image::decode_module(image, source)?;
        if cacheable {
            self.code_cache
                .insert_module(code.source.clone(), &code, &info);
        }
        Some((code, info))
    }

    /// Parses and registers a module and loads its dependencies.
    pub fn add_module(&mut self, path: String, source: &str) -> JsResult<u32> {
        let logged = crate::evlog::enabled().then(std::time::Instant::now);
        let (code, info) = match self.code_cache.module(source) {
            Some(cached) => {
                if let Some(t) = logged {
                    crate::evlog::source_reused("module", "cache", source.len(), t);
                }
                cached
            }
            None => match self.module_from_image(source) {
                Some(kept) => {
                    if let Some(t) = logged {
                        crate::evlog::source_reused("module", "image", source.len(), t);
                    }
                    kept
                }
                None => {
                    let program = match oxide_js_parser::parse_module(source) {
                        Ok(p) => p,
                        Err(e) => {
                            return Err(self.throw_error(ErrorType::Syntax, &e.describe(source)));
                        }
                    };
                    let parsed =
                        logged.map(|t| (t, std::time::Instant::now(), program.ast.functions.len()));
                    let cacheable = crate::codecache::cacheable(&program);
                    let text: Rc<str> = Rc::from(source);
                    let (code, info) =
                        match oxide_js_bytecode::compile_module_lazy(program, text.clone()) {
                            Ok(r) => r,
                            Err(e) => return Err(self.throw_error(ErrorType::Syntax, &e.message)),
                        };
                    if let Some((t, p, funcs)) = parsed {
                        crate::evlog::source_compiled(
                            "module",
                            source.len(),
                            funcs,
                            code.insns.len(),
                            t,
                            p,
                        );
                    }
                    imagestore::compiled(imagestore::Kind::Module, source, cacheable);
                    if cacheable {
                        self.code_cache.insert_module(text, &code, &info);
                    } else {
                        self.code_cache
                            .not_cacheable(crate::codecache::Kind::Module, source.len());
                    }
                    (code, info)
                }
            },
        };
        let idx = self.modules.len() as u32;
        let requests = info.requests.clone();
        self.modules.push(ModuleRecord {
            path: path.clone(),
            realm: self.realm,
            status: ModuleStatus::Unlinked,
            code: Some(code),
            info,
            env: None,
            requested: Vec::new(),
            failed_request: None,
            namespace: None,
            deferred_namespace: None,
            error: None,
            meta: None,
            promise: None,
            synthetic: None,
        });
        let mut requested = Vec::new();
        for (i, r) in requests.iter().enumerate() {
            let m = match self.load_request(&path, r) {
                Ok(m) => m,
                Err(t) => {
                    // Keep the record (indices of later modules must not
                    // shift) but mark it as failed.
                    let rec = &mut self.modules[idx as usize];
                    rec.status = ModuleStatus::Evaluated;
                    rec.failed_request = Some(i);
                    rec.error = Some(match &t {
                        Throw::Value(v) => v.clone(),
                        Throw::Halt(_) => Value::Undefined,
                    });
                    return Err(t);
                }
            };
            requested.push(m);
        }
        self.modules[idx as usize].requested = requested;
        Ok(idx)
    }

    fn resolve_export(&self, m: u32, name: &JsStr, set: &mut Vec<(u32, JsStr)>) -> Resolution {
        if set.iter().any(|(sm, sn)| *sm == m && sn == name) {
            return Resolution::NotFound;
        }
        set.push((m, name.clone()));
        let rec = &self.modules[m as usize];
        for e in &rec.info.exports {
            if let ModuleExport::Local { name: n, slot } = e
                && n == name
            {
                return Resolution::Found(Resolved::Binding(m, *slot));
            }
        }
        for e in &rec.info.exports {
            if let ModuleExport::Indirect {
                name: n,
                request,
                import_name,
            } = e
                && n == name
            {
                let Some(&target) = rec.requested.get(*request as usize) else {
                    return Resolution::NotFound;
                };
                return match import_name {
                    None => Resolution::Found(Resolved::Namespace(target)),
                    Some(imp) => self.resolve_export(target, imp, set),
                };
            }
        }
        if name.eq_str("default") {
            return Resolution::NotFound;
        }
        let mut star: Option<Resolved> = None;
        for e in &rec.info.exports {
            if let ModuleExport::Star { request } = e {
                let Some(&target) = rec.requested.get(*request as usize) else {
                    continue;
                };
                match self.resolve_export(target, name, set) {
                    Resolution::Ambiguous => return Resolution::Ambiguous,
                    Resolution::NotFound => {}
                    Resolution::Found(r) => match &star {
                        None => star = Some(r),
                        Some(s) if *s != r => return Resolution::Ambiguous,
                        Some(_) => {}
                    },
                }
            }
        }
        match star {
            Some(r) => Resolution::Found(r),
            None => Resolution::NotFound,
        }
    }

    fn exported_names(&self, m: u32, visited: &mut Vec<u32>) -> Vec<JsStr> {
        if visited.contains(&m) {
            return Vec::new();
        }
        visited.push(m);
        let rec = &self.modules[m as usize];
        let mut names = Vec::new();
        for e in &rec.info.exports {
            match e {
                ModuleExport::Local { name, .. } | ModuleExport::Indirect { name, .. } => {
                    names.push(name.clone());
                }
                ModuleExport::Star { .. } => {}
            }
        }
        for e in &rec.info.exports {
            if let ModuleExport::Star { request } = e {
                let Some(&target) = rec.requested.get(*request as usize) else {
                    continue;
                };
                for n in self.exported_names(target, visited) {
                    if !n.eq_str("default") && !names.contains(&n) {
                        names.push(n);
                    }
                }
            }
        }
        names
    }

    /// Link(): InitializeEnvironment for the module graph rooted at `m`.
    pub fn link_module(&mut self, m: u32) -> JsResult<()> {
        let mut order = Vec::new();
        self.post_order(m, &mut Vec::new(), &mut order);
        for &i in &order {
            if self.modules[i as usize].status != ModuleStatus::Unlinked {
                continue;
            }
            self.modules[i as usize].status = ModuleStatus::Linking;
            let realm = self.modules[i as usize].realm;
            let global_env = self.realms[realm as usize].global_env;
            let scope = self.modules[i as usize].info.env.clone();
            let env = self.new_decl_env(Some(global_env), scope);
            self.modules[i as usize].env = Some(env);
            if let Some(v) = self.modules[i as usize].synthetic.clone() {
                self.env_slot_set(env, 0, v);
            }
        }
        for &i in &order {
            if self.modules[i as usize].status != ModuleStatus::Linking {
                continue;
            }
            // Indirect exports must resolve.
            let exports = self.modules[i as usize].info.exports.clone();
            for e in &exports {
                if let ModuleExport::Indirect { name, .. } = e
                    && !matches!(
                        self.resolve_export(i, name, &mut Vec::new()),
                        Resolution::Found(_)
                    )
                {
                    self.reset_linking(&order);
                    return Err(self.throw_error(
                        ErrorType::Syntax,
                        &format!("The requested module does not provide an export named '{name}'"),
                    ));
                }
            }
            let imports = self.modules[i as usize].info.imports.clone();
            let env = self.modules[i as usize].env.expect("env created");
            let mut links: Vec<Option<(EnvRef, u32)>> =
                vec![None; self.modules[i as usize].info.env.names.len()];
            for imp in &imports {
                let Some(&target) = self.modules[i as usize].requested.get(imp.request as usize)
                else {
                    self.reset_linking(&order);
                    return Err(
                        self.throw_error(ErrorType::Syntax, "A module dependency failed to load")
                    );
                };
                let phase = self.modules[i as usize]
                    .info
                    .requests
                    .get(imp.request as usize)
                    .map_or(ImportPhase::Evaluation, |r| r.phase);
                if phase == ImportPhase::Source {
                    // GetModuleSource of a Source Text Module Record.
                    self.reset_linking(&order);
                    return Err(self.throw_error(
                        ErrorType::Syntax,
                        "a source phase import is not available for this module",
                    ));
                }
                match &imp.import_name {
                    None => {
                        let ns = self.module_namespace_phase(target, phase == ImportPhase::Defer);
                        self.env_slot_set(env, imp.slot, Value::Object(ns));
                    }
                    Some(name) => {
                        match self.resolve_export(target, name, &mut Vec::new()) {
                            Resolution::Found(Resolved::Binding(tm, slot)) => {
                                let tenv = self.modules[tm as usize].env.expect("linked env");
                                if let Some(l) = links.get_mut(imp.slot as usize) {
                                    *l = Some((tenv, slot));
                                }
                            }
                            Resolution::Found(Resolved::Namespace(tm)) => {
                                let ns = self.module_namespace(tm);
                                self.env_slot_set(env, imp.slot, Value::Object(ns));
                            }
                            _ => {
                                self.reset_linking(&order);
                                return Err(self.throw_error(
                                ErrorType::Syntax,
                                &format!("The requested module does not provide an export named '{name}'"),
                            ));
                            }
                        }
                    }
                }
            }
            if let EnvKind::Decl(d) = &mut self.env_mut(env).kind {
                d.imports = links;
            }
            // Hoisted functions.
            let funcs = self.modules[i as usize].info.functions.clone();
            let saved = self.realm;
            self.realm = self.modules[i as usize].realm;
            for (slot, code) in funcs {
                let f = self.create_closure(code, env, Some(i));
                self.env_slot_set(env, slot, Value::Object(f));
            }
            self.realm = saved;
        }
        for &i in &order {
            if self.modules[i as usize].status == ModuleStatus::Linking {
                self.modules[i as usize].status = ModuleStatus::Linked;
            }
        }
        Ok(())
    }

    fn reset_linking(&mut self, order: &[u32]) {
        for &i in order {
            if self.modules[i as usize].status == ModuleStatus::Linking {
                self.modules[i as usize].status = ModuleStatus::Unlinked;
                self.modules[i as usize].env = None;
            }
        }
    }

    fn post_order(&self, m: u32, visiting: &mut Vec<u32>, out: &mut Vec<u32>) {
        if visiting.contains(&m) || out.contains(&m) {
            return;
        }
        visiting.push(m);
        for &r in &self.modules[m as usize].requested {
            self.post_order(r, visiting, out);
        }
        out.push(m);
    }

    /// GetModuleNamespace.
    pub fn module_namespace(&mut self, m: u32) -> ObjRef {
        self.module_namespace_phase(m, false)
    }

    /// GetModuleNamespace(module, phase): the eager or the deferred
    /// (`import defer`) namespace object.
    pub fn module_namespace_phase(&mut self, m: u32, deferred: bool) -> ObjRef {
        let cached = if deferred {
            self.modules[m as usize].deferred_namespace
        } else {
            self.modules[m as usize].namespace
        };
        if let Some(ns) = cached {
            return ns;
        }
        let names = self.exported_names(m, &mut Vec::new());
        let mut exports: Vec<JsStr> = names
            .into_iter()
            .filter(|n| {
                matches!(
                    self.resolve_export(m, n, &mut Vec::new()),
                    Resolution::Found(_)
                )
            })
            .collect();
        exports.sort_by(|a, b| a.units().cmp(b.units()));
        exports.dedup();
        let o = self.alloc(JsObject::new(
            None,
            ObjectKind::Namespace(Box::new(NamespaceData {
                module: m,
                deferred,
                exports,
            })),
        ));
        let tag = PropertyKey::Symbol(self.symbols.to_string_tag.clone());
        let tag_value = if deferred {
            "Deferred Module"
        } else {
            "Module"
        };
        self.define_value(o, tag, Value::str(tag_value), 0);
        self.obj_mut(o).extensible = false;
        if deferred {
            self.modules[m as usize].deferred_namespace = Some(o);
        } else {
            self.modules[m as usize].namespace = Some(o);
        }
        o
    }

    /// IsSymbolLikeNamespaceKey: keys whose access never evaluates a
    /// deferred namespace's module (symbols, and `then` of a deferred
    /// namespace).
    pub(crate) fn namespace_symbol_like(&self, o: ObjRef, key: &PropertyKey) -> bool {
        key.is_symbol()
            || (key.is_str("then")
                && matches!(&self.obj_for_kind(o).kind, ObjectKind::Namespace(ns) if ns.deferred))
    }

    /// GetModuleExportsList: the export names, after evaluating the module
    /// of a deferred namespace.
    pub(crate) fn namespace_exports(&mut self, o: ObjRef) -> JsResult<Vec<JsStr>> {
        let (m, deferred) = match &self.obj_for_kind(o).kind {
            ObjectKind::Namespace(ns) => (ns.module, ns.deferred),
            _ => return Ok(Vec::new()),
        };
        if deferred {
            self.evaluate_sync(m)?;
        }
        match &self.obj_for_kind(o).kind {
            ObjectKind::Namespace(ns) => Ok(ns.exports.clone()),
            _ => Ok(Vec::new()),
        }
    }

    /// Namespace [[HasProperty]].
    pub(crate) fn namespace_has(&mut self, o: ObjRef, key: &PropertyKey) -> JsResult<bool> {
        if self.namespace_symbol_like(o, key) {
            return Ok(self.ordinary_get_own(o, key).is_some());
        }
        Ok(self.namespace_exports(o)?.contains(&key.to_js_string()))
    }

    /// ReadyForSyncExecution(module, seen).
    fn ready_for_sync_execution(&self, m: u32, seen: &mut Vec<u32>) -> bool {
        if seen.contains(&m) {
            return true;
        }
        seen.push(m);
        let rec = &self.modules[m as usize];
        match rec.status {
            ModuleStatus::Evaluated => return true,
            ModuleStatus::Evaluating => return false,
            _ => {}
        }
        if rec.info.has_tla {
            return false;
        }
        rec.requested
            .iter()
            .all(|&r| self.ready_for_sync_execution(r, seen))
    }

    /// EvaluateSync(module) of a deferred namespace's module.
    fn evaluate_sync(&mut self, m: u32) -> JsResult<()> {
        let rec = &self.modules[m as usize];
        if rec.status == ModuleStatus::Evaluated {
            return match rec.error.clone() {
                Some(e) => Err(Throw::Value(e)),
                None => Ok(()),
            };
        }
        if !self.ready_for_sync_execution(m, &mut Vec::new()) {
            return Err(self.type_error(
                "a deferred module cannot be evaluated while it or a dependency is being evaluated or uses top-level await",
            ));
        }
        let p = self.evaluate_modules(&[m], true)?;
        let state = match p {
            Value::Object(po) => match &self.obj_for_kind(po).kind {
                ObjectKind::Promise(d) => Some(d.state.clone()),
                _ => None,
            },
            _ => None,
        };
        if let Some(crate::object::PromiseState::Rejected(e)) = state {
            let rec = &mut self.modules[m as usize];
            rec.status = ModuleStatus::Evaluated;
            if rec.error.is_none() {
                rec.error = Some(e.clone());
            }
            return Err(Throw::Value(e));
        }
        Ok(())
    }

    /// The modules whose evaluation an `import defer` of `m` starts
    /// eagerly: GatherAsynchronousTransitiveDependencies.
    fn gather_async_dependencies(&self, m: u32, seen: &mut Vec<u32>, out: &mut Vec<u32>) {
        if seen.contains(&m) {
            return;
        }
        seen.push(m);
        let rec = &self.modules[m as usize];
        if rec.status == ModuleStatus::Evaluated {
            return;
        }
        if rec.info.has_tla {
            if !out.contains(&m) {
                out.push(m);
            }
            return;
        }
        for &r in &rec.requested {
            self.gather_async_dependencies(r, seen, out);
        }
    }

    /// Evaluation post-order: deferred imports are skipped (except for
    /// their asynchronous dependencies), source phase imports too.
    fn eval_order(&self, m: u32, visiting: &mut Vec<u32>, out: &mut Vec<u32>) {
        if visiting.contains(&m) || out.contains(&m) {
            return;
        }
        visiting.push(m);
        let rec = &self.modules[m as usize];
        for (i, &r) in rec.requested.iter().enumerate() {
            match rec.info.requests.get(i).map(|q| q.phase) {
                Some(ImportPhase::Source) => {}
                Some(ImportPhase::Defer) => {
                    let mut asyncs = Vec::new();
                    self.gather_async_dependencies(r, &mut Vec::new(), &mut asyncs);
                    for a in asyncs {
                        self.eval_order(a, visiting, out);
                    }
                }
                _ => self.eval_order(r, visiting, out),
            }
        }
        out.push(m);
    }

    fn namespace_lookup(&mut self, o: ObjRef, key: &PropertyKey) -> JsResult<Option<Value>> {
        if let ObjectKind::Namespace(ns) = &self.obj_for_kind(o).kind
            && ns.deferred
        {
            let m = ns.module;
            self.evaluate_sync(m)?;
        }
        let (m, has) = match &self.obj_for_kind(o).kind {
            ObjectKind::Namespace(ns) => {
                let k = key.to_js_string();
                (ns.module, !key.is_symbol() && ns.exports.contains(&k))
            }
            _ => return Ok(None),
        };
        if !has {
            return Ok(None);
        }
        let name = key.to_js_string();
        match self.resolve_export(m, &name, &mut Vec::new()) {
            Resolution::Found(Resolved::Binding(tm, slot)) => {
                let Some(env) = self.modules[tm as usize].env else {
                    return Err(self.throw_error(ErrorType::Reference, "module not linked"));
                };
                let v = self.env_slot_get(env, slot);
                if matches!(v, Value::Empty) {
                    return Err(self.throw_error(
                        ErrorType::Reference,
                        &format!("Cannot access '{name}' before initialization"),
                    ));
                }
                Ok(Some(v))
            }
            Resolution::Found(Resolved::Namespace(tm)) => {
                Ok(Some(Value::Object(self.module_namespace(tm))))
            }
            _ => Ok(None),
        }
    }

    pub(crate) fn namespace_get_own_property(
        &mut self,
        o: ObjRef,
        key: &PropertyKey,
    ) -> JsResult<Option<PropertyDescriptor>> {
        if self.namespace_symbol_like(o, key) {
            return Ok(self.ordinary_get_own(o, key));
        }
        Ok(self
            .namespace_lookup(o, key)?
            .map(|v| PropertyDescriptor::data(v, attrs::WRITABLE | attrs::ENUMERABLE)))
    }

    pub(crate) fn namespace_define_own_property(
        &mut self,
        o: ObjRef,
        key: PropertyKey,
        desc: PropertyDescriptor,
    ) -> JsResult<bool> {
        if self.namespace_symbol_like(o, &key) {
            return Ok(self.ordinary_define_own_property(o, key, desc));
        }
        let Some(cur) = self.namespace_get_own_property(o, &key)? else {
            return Ok(false);
        };
        if desc.configurable == Some(true)
            || desc.enumerable == Some(false)
            || desc.is_accessor()
            || desc.writable == Some(false)
        {
            return Ok(false);
        }
        if let Some(v) = desc.value {
            return Ok(crate::conv::same_value(
                &v,
                cur.value.as_ref().unwrap_or(&Value::Undefined),
            ));
        }
        Ok(true)
    }

    pub(crate) fn namespace_get(&mut self, o: ObjRef, key: &PropertyKey) -> JsResult<Value> {
        Ok(self.namespace_lookup(o, key)?.unwrap_or(Value::Undefined))
    }

    /// Evaluates the module graph rooted at `m`. Returns a promise that
    /// settles when evaluation finishes.
    pub fn evaluate_module(&mut self, m: u32) -> JsResult<Value> {
        self.evaluate_modules(&[m], false)
    }

    /// Evaluates the module graphs rooted at `roots` in order. `quiet`:
    /// the promise is marked handled (a synchronous evaluation reads its
    /// state).
    fn evaluate_modules(&mut self, roots: &[u32], quiet: bool) -> JsResult<Value> {
        let mut order = Vec::new();
        let mut visiting = Vec::new();
        for &m in roots {
            self.eval_order(m, &mut visiting, &mut order);
        }
        let cap = self.new_intrinsic_capability();
        let promise = cap.0.clone();
        if quiet
            && let Value::Object(p) = &promise
            && let ObjectKind::Promise(d) = &mut self.obj_mut(*p).kind
        {
            d.handled = true;
        }
        let list: Vec<Value> = order.iter().map(|&i| Value::Number(f64::from(i))).collect();
        let list = self.new_array(list);
        self.root(&promise);
        self.continue_module_evaluation(list, 0, cap)?;
        Ok(promise)
    }

    fn continue_module_evaluation(
        &mut self,
        list: ObjRef,
        mut pos: usize,
        cap: (Value, Value, Value),
    ) -> JsResult<()> {
        let order: Vec<u32> = self
            .array_values(&Value::Object(list))
            .iter()
            .map(|v| match v {
                Value::Number(n) => *n as u32,
                _ => 0,
            })
            .collect();
        while pos < order.len() {
            let i = order[pos];
            pos += 1;
            let rec = &self.modules[i as usize];
            if let Some(e) = rec.error.clone() {
                self.call(&cap.2, Value::Undefined, &[e])?;
                return Ok(());
            }
            match rec.status {
                ModuleStatus::Evaluated => continue,
                ModuleStatus::Evaluating => {
                    // An async module still running: wait for it.
                    if let Some(p) = rec.promise.clone() {
                        return self.wait_module_promise(p, list, pos, cap);
                    }
                    continue;
                }
                _ => {}
            }
            let Some(code) = rec.code.clone() else {
                self.modules[i as usize].status = ModuleStatus::Evaluated;
                continue;
            };
            let env = rec.env.expect("linked module");
            let realm = rec.realm;
            self.modules[i as usize].status = ModuleStatus::Evaluating;
            let n = code.num_regs as usize;
            let has_tla = code.is_async;
            let frame = Frame {
                code,
                pc: 0,
                acc: Value::Undefined,
                regs: vec![Value::Undefined; n],
                env,
                env_depth: 0,
                args: Vec::new(),
                this: Value::Undefined,
                new_target: Value::Undefined,
                func: None,
                realm,
                construct: false,
                resume_return: false,
                script_or_module: Some(i),
            };
            if has_tla {
                let p = self.start_async_frame(frame, Some(i))?;
                self.modules[i as usize].promise = Some(p.clone());
                // Mark evaluated/errored when it settles.
                let done = self.new_native_closure(
                    module_async_done,
                    vec![Value::Number(f64::from(i))],
                    1,
                );
                let fail = self.new_native_closure(
                    module_async_fail,
                    vec![Value::Number(f64::from(i))],
                    1,
                );
                if let Value::Object(po) = p.clone() {
                    self.perform_promise_then(po, Value::Object(done), Value::Object(fail), None);
                }
                return self.wait_module_promise(p, list, pos, cap);
            }
            match self.run(frame, None) {
                Ok(Outcome::Return(_)) | Ok(_) => {
                    self.modules[i as usize].status = ModuleStatus::Evaluated;
                }
                Err(Throw::Value(e)) => {
                    self.modules[i as usize].status = ModuleStatus::Evaluated;
                    self.modules[i as usize].error = Some(e.clone());
                    self.call(&cap.2, Value::Undefined, &[e])?;
                    return Ok(());
                }
                Err(h) => return Err(h),
            }
        }
        self.call(&cap.1, Value::Undefined, &[Value::Undefined])?;
        Ok(())
    }

    fn wait_module_promise(
        &mut self,
        p: Value,
        list: ObjRef,
        pos: usize,
        cap: (Value, Value, Value),
    ) -> JsResult<()> {
        let slots = vec![
            Value::Object(list),
            Value::Number(pos as f64),
            cap.0,
            cap.1,
            cap.2,
        ];
        let cont = self.new_native_closure(module_continue, slots.clone(), 1);
        let fail = self.new_native_closure(module_fail, slots, 1);
        if let Value::Object(po) = p {
            self.perform_promise_then(po, Value::Object(cont), Value::Object(fail), None);
        }
        Ok(())
    }

    /// Loads, links and evaluates a module from source. Returns the
    /// evaluation promise.
    pub fn run_module(&mut self, path: String, source: &str) -> JsResult<Value> {
        let m = self.add_module(path, source)?;
        self.link_module(m)?;
        self.evaluate_module(m)
    }

    /// `import(specifier)` evaluated in `realm` (ShadowRealm.prototype.importValue),
    /// relative to the innermost running script or module. Returns a
    /// promise of `realm` for the module namespace.
    pub fn import_in_realm(&mut self, spec: Value, realm: RealmId) -> JsResult<Value> {
        let sm = self.frames.iter().rev().find_map(|f| f.script_or_module);
        let saved = std::mem::replace(&mut self.realm, realm);
        let r = self.dynamic_import(sm, spec, Value::Undefined, 0);
        self.realm = saved;
        r
    }

    /// `import(specifier, options)`.
    pub(crate) fn dynamic_import(
        &mut self,
        sm: Option<u32>,
        spec: Value,
        options: Value,
        phase: u8,
    ) -> JsResult<Value> {
        let cap = self.new_intrinsic_capability();
        let promise = cap.0.clone();
        let reject = |vm: &mut Vm, e: Value, cap: &(Value, Value, Value)| -> JsResult<Value> {
            vm.call(&cap.2, Value::Undefined, &[e])?;
            Ok(cap.0.clone())
        };
        let s = match self.to_string(&spec) {
            Ok(s) => s,
            Err(Throw::Value(e)) => return reject(self, e, &cap),
            Err(h) => return Err(h),
        };
        let mut kind = MODULE_JS;
        if !options.is_undefined() {
            let Value::Object(oo) = options else {
                let e = self.make_error(
                    ErrorType::Type,
                    "The second argument of import() must be an object",
                );
                return reject(self, e, &cap);
            };
            let with = match self.get(oo, &PropertyKey::from_static("with"), &options) {
                Ok(w) => w,
                Err(Throw::Value(e)) => return reject(self, e, &cap),
                Err(h) => return Err(h),
            };
            if !with.is_undefined() {
                let Value::Object(wo) = with else {
                    let e = self.make_error(ErrorType::Type, "The 'with' option must be an object");
                    return reject(self, e, &cap);
                };
                let keys = match self.own_property_keys(wo) {
                    Ok(k) => k,
                    Err(Throw::Value(e)) => return reject(self, e, &cap),
                    Err(h) => return Err(h),
                };
                for k in keys {
                    if k.is_symbol() {
                        continue;
                    }
                    let enumerable = match self.get_own_property(wo, &k) {
                        Ok(d) => d.is_some_and(|d| d.enumerable == Some(true)),
                        Err(Throw::Value(e)) => return reject(self, e, &cap),
                        Err(h) => return Err(h),
                    };
                    if !enumerable {
                        continue;
                    }
                    let v = match self.get(wo, &k, &with) {
                        Ok(v) => v,
                        Err(Throw::Value(e)) => return reject(self, e, &cap),
                        Err(h) => return Err(h),
                    };
                    let Value::String(vs) = v else {
                        let e = self
                            .make_error(ErrorType::Type, "Import attribute values must be strings");
                        return reject(self, e, &cap);
                    };
                    if k.is_str("type") {
                        if let Some(t) = module_kind(&vs) {
                            kind = t;
                        } else {
                            let e =
                                self.make_error(ErrorType::Type, "Unsupported import attribute");
                            return reject(self, e, &cap);
                        }
                    }
                }
            }
        }
        let referrer = self.referrer_path(sm);
        let f = self.new_native_closure(
            dynamic_import_job,
            vec![
                Value::String(JsStr::from(referrer)),
                Value::String(s),
                Value::Number(f64::from(kind)),
                cap.0,
                cap.1,
                cap.2,
                Value::Number(f64::from(phase)),
            ],
            0,
        );
        self.enqueue_job(crate::vm::Job::Callback {
            f: Value::Object(f),
            args: Vec::new(),
        });
        Ok(promise)
    }

    /// Goes on with the `import()` that waits under `id` (see
    /// [`Vm::import_gate`]): its module is loaded and evaluated in the next
    /// microtask checkpoint.
    pub fn continue_import(&mut self, id: u64) {
        let Some(i) = self.waiting_imports.iter().position(|w| w.id == id) else {
            return;
        };
        let w = self.waiting_imports.remove(i);
        let saved = std::mem::replace(&mut self.continuation_data, w.context);
        self.enqueue_job(crate::vm::Job::Callback {
            f: w.job,
            args: vec![Value::Bool(true)],
        });
        self.continuation_data = saved;
    }

    /// Whether the host fetches the graph of the `import()` whose job is
    /// `job` first.
    fn import_waits(&mut self, job: ObjRef, referrer: &str, spec: &str, kind: u8) -> bool {
        let Some(gate) = self.import_gate.as_mut() else {
            return false;
        };
        self.import_seq += 1;
        let id = self.import_seq;
        if !gate(referrer, spec, kind, id) {
            return false;
        }
        self.waiting_imports.push(WaitingImport {
            id,
            job: Value::Object(job),
            context: self.continuation_data.clone(),
        });
        true
    }

    /// `import.meta` of the current module.
    pub(crate) fn import_meta(&mut self, sm: Option<u32>) -> Value {
        let Some(m) = sm.filter(|i| i & 0x8000_0000 == 0) else {
            return Value::Undefined;
        };
        if let Some(o) = self.modules.get(m as usize).and_then(|r| r.meta) {
            return Value::Object(o);
        }
        let o = self.alloc(JsObject::new(None, ObjectKind::Ordinary));
        // HostGetImportMetaProperties: modules loaded by URL (browser
        // embedders) get `import.meta.url`; an embedder may tag inline
        // modules with an `#inline-module-…` fragment, which is removed.
        let url = self.modules.get(m as usize).and_then(|r| {
            let p = r.path.as_str();
            (p.contains("://") || p.starts_with("data:") || p.starts_with("blob:"))
                .then(|| p.split("#inline-module-").next().unwrap_or(p).to_owned())
        });
        if let Some(url) = url {
            self.define_value(o, "url", Value::str(&url), crate::shape::attrs::WEC);
        }
        if let Some(r) = self.modules.get_mut(m as usize) {
            r.meta = Some(o);
        }
        Value::Object(o)
    }
}

fn module_async_done(vm: &mut Vm, ctx: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(Value::Number(i)) = vm.native_slots(ctx.callee).first() {
        let i = *i as usize;
        if let Some(m) = vm.modules.get_mut(i) {
            m.status = ModuleStatus::Evaluated;
        }
    }
    Ok(Value::Undefined)
}

fn module_async_fail(vm: &mut Vm, ctx: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(Value::Number(i)) = vm.native_slots(ctx.callee).first() {
        let i = *i as usize;
        if let Some(m) = vm.modules.get_mut(i) {
            m.status = ModuleStatus::Evaluated;
            m.error = Some(ctx.arg(0));
        }
    }
    Ok(Value::Undefined)
}

fn module_continue(vm: &mut Vm, ctx: &CallCtx<'_>) -> JsResult<Value> {
    let s = vm.native_slots(ctx.callee).to_vec();
    if let (Value::Object(list), Value::Number(pos)) = (&s[0], &s[1]) {
        vm.continue_module_evaluation(
            *list,
            *pos as usize,
            (s[2].clone(), s[3].clone(), s[4].clone()),
        )?;
    }
    Ok(Value::Undefined)
}

fn module_fail(vm: &mut Vm, ctx: &CallCtx<'_>) -> JsResult<Value> {
    let s = vm.native_slots(ctx.callee).to_vec();
    vm.call(&s[4], Value::Undefined, &[ctx.arg(0)])?;
    Ok(Value::Undefined)
}

fn dynamic_import_job(vm: &mut Vm, ctx: &CallCtx<'_>) -> JsResult<Value> {
    let s = vm.native_slots(ctx.callee).to_vec();
    let referrer = s[0].as_str().map(JsStr::to_rust_string).unwrap_or_default();
    let spec = s[1].as_str().map(JsStr::to_rust_string).unwrap_or_default();
    let kind = match s[2] {
        Value::Number(n) => n as u8,
        _ => MODULE_JS,
    };
    let cap = (s[3].clone(), s[4].clone(), s[5].clone());
    let phase = match s.get(6) {
        Some(Value::Number(n)) => *n as u8,
        _ => 0,
    };
    // (An argument: it waited already.)
    if !vm.no_dynamic_import
        && ctx.arg(0).is_undefined()
        && vm.import_waits(ctx.callee, &referrer, &spec, kind)
    {
        return Ok(Value::Undefined);
    }
    let r = (|| -> JsResult<(Value, ObjRef)> {
        if vm.no_dynamic_import {
            return Err(vm.throw_error(ErrorType::Type, "import() is not allowed here"));
        }
        let m = vm.load_module(&referrer, &spec, kind)?;
        if phase == 1 {
            // import.source(): GetModuleSource of a Source Text Module
            // Record (or a JSON module) always throws.
            return Err(vm.throw_error(
                ErrorType::Syntax,
                "a source phase import is not available for this module",
            ));
        }
        vm.link_module(m)?;
        if phase == 2 {
            // import.defer(): only the asynchronous dependencies are
            // evaluated now.
            let mut asyncs = Vec::new();
            vm.gather_async_dependencies(m, &mut Vec::new(), &mut asyncs);
            let p = vm.evaluate_modules(&asyncs, false)?;
            let ns = vm.module_namespace_phase(m, true);
            return Ok((p, ns));
        }
        let p = vm.evaluate_module(m)?;
        let ns = vm.module_namespace(m);
        Ok((p, ns))
    })();
    match r {
        Ok((p, ns)) => {
            let ok =
                vm.new_native_closure(import_resolve_ns, vec![Value::Object(ns), cap.1.clone()], 1);
            let fail = vm.new_native_closure(import_reject, vec![cap.2.clone()], 1);
            if let Value::Object(po) = p {
                vm.perform_promise_then(po, Value::Object(ok), Value::Object(fail), None);
            }
        }
        Err(Throw::Value(e)) => {
            vm.call(&cap.2, Value::Undefined, &[e])?;
        }
        Err(h) => return Err(h),
    }
    Ok(Value::Undefined)
}

fn import_resolve_ns(vm: &mut Vm, ctx: &CallCtx<'_>) -> JsResult<Value> {
    let s = vm.native_slots(ctx.callee).to_vec();
    vm.call(&s[1], Value::Undefined, &[s[0].clone()])?;
    Ok(Value::Undefined)
}

fn import_reject(vm: &mut Vm, ctx: &CallCtx<'_>) -> JsResult<Value> {
    let s = vm.native_slots(ctx.callee).to_vec();
    vm.call(&s[0], Value::Undefined, &[ctx.arg(0)])?;
    Ok(Value::Undefined)
}
