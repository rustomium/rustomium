//! [`Runtime`]: one JavaScript engine instance.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use oxide_js_vm::eval::ScriptError;
use oxide_js_vm::object::{HostClass, HostData, HostPayload, JsObject, PromiseState};
use oxide_js_vm::vm::HostHooks;
use oxide_js_vm::{ObjectKind, RealmId, Throw, Value as RawValue, Vm};

use crate::context::sealed::Sealed;
use crate::context::{CallContext, Context, Fail, enter, throw_to_error};
use crate::error::JsError;
use crate::handle::Registry;
use crate::module::{ModuleLoader, into_vm_loader};
use crate::object::{Function, Object, Promise, PromiseState as FacadePromiseState};
use crate::value::{FromJs, IntoJs, Value};

type PrintFn = Box<dyn FnMut(&str)>;
type PrintHandler = Rc<RefCell<Option<PrintFn>>>;

/// Payload holding the `print` handler (reachable from `Vm::host_data`).
struct PrintBox(PrintHandler);

impl std::fmt::Debug for PrintBox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PrintBox")
    }
}

impl HostPayload for PrintBox {}

static PRINT_CLASS: HostClass = HostClass {
    name: "PrintHandler",
    parent: None,
    exotic: None,
};

const PRINT_KEY: &str = "oxide-js:print";

/// `print(…)` output: the installed handler, or the buffer read by
/// [`Runtime::take_printed`].
fn print_hook(vm: &mut Vm, line: &str) {
    let handler = vm
        .host_data
        .get(PRINT_KEY)
        .and_then(RawValue::as_object)
        .and_then(|o| vm.host_data(o))
        .and_then(|h| h.payload::<PrintBox>())
        .map(|p| p.0.clone());
    if let Some(h) = handler
        && let Ok(mut h) = h.try_borrow_mut()
        && let Some(f) = h.as_mut()
    {
        f(line);
        return;
    }
    vm.printed.push(line.to_owned());
}

fn init_realm_bare(vm: &mut Vm, realm: RealmId) {
    oxide_js_builtins::init_realm(vm, realm);
    install_wasm(vm);
}

fn init_realm_print(vm: &mut Vm, realm: RealmId) {
    oxide_js_builtins::init_realm(vm, realm);
    install_wasm(vm);
    crate::host::install_print(vm);
}

fn init_realm_test262(vm: &mut Vm, realm: RealmId) {
    oxide_js_builtins::init_realm(vm, realm);
    install_wasm(vm);
    crate::host::install_print(vm);
    crate::host::install_262(vm, realm);
}

/// Installs the `WebAssembly` namespace (feature `wasm`).
fn install_wasm(vm: &mut Vm) {
    #[cfg(feature = "wasm")]
    oxide_js_wasm::install(vm);
    #[cfg(not(feature = "wasm"))]
    let _ = vm;
}

/// Configures a [`Runtime`] before creating it; see [`Runtime::builder`].
#[must_use]
pub struct RuntimeBuilder {
    print: bool,
    test262: bool,
    step_limit: Option<u64>,
    heap_limit: Option<usize>,
    stack_limit: Option<usize>,
    loader: Option<Box<dyn ModuleLoader>>,
    jit: Option<bool>,
    jit_threshold: Option<u32>,
}

impl std::fmt::Debug for RuntimeBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeBuilder")
            .field("print", &self.print)
            .field("test262", &self.test262)
            .field("step_limit", &self.step_limit)
            .field("heap_limit", &self.heap_limit)
            .field("stack_limit", &self.stack_limit)
            .field("module_loader", &self.loader.is_some())
            .field("jit", &self.jit)
            .field("jit_threshold", &self.jit_threshold)
            .finish()
    }
}

impl RuntimeBuilder {
    /// Whether the global object gets a `print(...)` function (default:
    /// true). Its output goes to [`Runtime::set_print_handler`] or the buffer
    /// read by [`Runtime::take_printed`].
    pub fn print(mut self, on: bool) -> Self {
        self.print = on;
        self
    }

    /// Installs the test262 host object `$262` (`createRealm`,
    /// `detachArrayBuffer`, `gc`, …). Only for conformance testing: it gives
    /// scripts capabilities embedders normally do not want to expose.
    pub fn test262_host(mut self, on: bool) -> Self {
        self.test262 = on;
        if on {
            self.print = true;
        }
        self
    }

    /// See [`Runtime::set_step_limit`].
    pub fn step_limit(mut self, steps: Option<u64>) -> Self {
        self.step_limit = steps;
        self
    }

    /// See [`Runtime::set_heap_limit`].
    pub fn heap_limit(mut self, cells: Option<usize>) -> Self {
        self.heap_limit = cells;
        self
    }

    /// See [`Runtime::set_stack_limit`].
    pub fn stack_limit(mut self, bytes: usize) -> Self {
        self.stack_limit = Some(bytes);
        self
    }

    /// See [`Runtime::set_module_loader`].
    pub fn module_loader(mut self, loader: impl ModuleLoader + 'static) -> Self {
        self.loader = Some(Box::new(loader));
        self
    }

    /// Whether hot code is compiled to machine code by the baseline JIT
    /// (feature `jit`, on by default; x86-64 and AArch64). Without this
    /// call the environment decides: `OXJS_JIT=0` turns it off (default:
    /// on). Without the `jit` feature, on other hosts, or where the
    /// operating system does not allow executable memory, the runtime
    /// always interprets.
    pub fn jit(mut self, on: bool) -> Self {
        self.jit = Some(on);
        self
    }

    /// Calls plus loop iterations after which the JIT compiles a function
    /// (0: on first execution). Default: `OXJS_JIT_THRESHOLD` from the
    /// environment, else 500.
    pub fn jit_threshold(mut self, threshold: u32) -> Self {
        self.jit_threshold = Some(threshold);
        self
    }

    /// Creates the runtime.
    pub fn build(self) -> Runtime {
        let init_realm = match (self.test262, self.print) {
            (true, _) => init_realm_test262,
            (false, true) => init_realm_print,
            (false, false) => init_realm_bare,
        };
        let mut vm = Vm::new(HostHooks {
            init_realm,
            print: Some(print_hook),
        });
        #[cfg(feature = "jit")]
        {
            vm.shared_memory = Some(oxide_js_jit::shared_memory);
        }
        let mark = vm.root_stack_mark();
        let realm = vm.create_realm();
        vm.realm = realm;
        // The intrinsics are traced through the realm record.
        vm.truncate_roots(mark);
        let mut rt = Runtime {
            vm,
            realm,
            reg: Rc::new(Registry::default()),
        };
        rt.set_step_limit(self.step_limit);
        rt.set_heap_limit(self.heap_limit);
        if let Some(bytes) = self.stack_limit {
            rt.set_stack_limit(bytes);
        }
        if let Some(loader) = self.loader {
            rt.vm.module_loader = Some(into_vm_loader(loader));
        }
        let jit = self.jit.unwrap_or_else(|| !env_off("OXJS_JIT"));
        if jit {
            let threshold = self.jit_threshold.unwrap_or_else(|| {
                std::env::var("OXJS_JIT_THRESHOLD")
                    .ok()
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(oxide_js_vm::jit::DEFAULT_THRESHOLD)
            });
            rt.set_jit(true, threshold);
        }
        rt
    }
}

/// Whether environment variable `name` is set to a false value (`0`,
/// `off`, `false`, `no`).
fn env_off(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    })
}

/// Whether this build of the engine includes the baseline JIT and it
/// supports the host machine.
pub fn jit_available() -> bool {
    #[cfg(feature = "jit")]
    {
        oxide_js_jit::supported()
    }
    #[cfg(not(feature = "jit"))]
    {
        false
    }
}

/// One JavaScript engine instance: a heap, a main realm (global object and
/// built-ins) and a job queue.
///
/// ```
/// use oxide_js::Runtime;
///
/// let mut rt = Runtime::new();
/// let v = rt.eval("[1, 2, 3].map(x => x * 2).join()").unwrap();
/// assert_eq!(v.as_string().unwrap(), "2,4,6");
/// ```
///
/// # Threading
///
/// A `Runtime` and all its values are `!Send` and `!Sync`: create and use a
/// runtime on one thread (create one runtime per thread for parallelism).
/// Only the [`interrupt_handle`](Runtime::interrupt_handle) may be used from
/// other threads.
///
/// # Limits
///
/// Untrusted code can be bounded with a step budget
/// ([`set_step_limit`](Runtime::set_step_limit)), a heap limit
/// ([`set_heap_limit`](Runtime::set_heap_limit)), a native stack budget
/// ([`set_stack_limit`](Runtime::set_stack_limit)) and an interrupt flag. A
/// tripped limit ends execution with [`JsError::Halted`], which scripts
/// cannot catch.
pub struct Runtime {
    pub(crate) vm: Vm,
    realm: RealmId,
    reg: Rc<Registry>,
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runtime")
            .field("realm", &self.realm)
            .field("heap_live", &self.vm.heap_live())
            .finish_non_exhaustive()
    }
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new()
    }
}

impl Sealed for Runtime {
    fn parts(&mut self) -> (&mut Vm, &Rc<Registry>) {
        // Top-level entry: measure native stack use from here, run in the
        // main realm.
        self.vm.reset_stack_base();
        self.vm.realm = self.realm;
        (&mut self.vm, &self.reg)
    }
}

impl Context for Runtime {}

impl Runtime {
    /// A runtime with the ECMAScript built-ins and a host `print` function
    /// (see [`RuntimeBuilder::print`]). No module loader is installed.
    pub fn new() -> Self {
        Runtime::builder().build()
    }

    /// A runtime whose global object has only the ECMAScript built-ins (no
    /// `print`).
    pub fn new_bare() -> Self {
        Runtime::builder().print(false).build()
    }

    /// Configures a runtime (globals, limits, module loader).
    pub fn builder() -> RuntimeBuilder {
        RuntimeBuilder {
            print: true,
            test262: false,
            step_limit: None,
            heap_limit: None,
            stack_limit: None,
            loader: None,
            jit: None,
            jit_threshold: None,
        }
    }

    // ------------------------------------------------------------- eval

    /// Evaluates a classic script and returns its completion value.
    ///
    /// Equivalent to [`Context::eval`]; dynamic `import()` in the script
    /// resolves without a referrer.
    pub fn eval(&mut self, source: &str) -> Result<Value, JsError> {
        self.vm.script_path = String::new();
        Context::eval(self, source)
    }

    /// Evaluates a classic script and converts its completion value (see
    /// [`FromJs`]).
    ///
    /// ```
    /// let mut rt = oxide_js::Runtime::new();
    /// let v: Vec<i32> = rt.eval_as("[1, 2].concat(3)").unwrap();
    /// assert_eq!(v, [1, 2, 3]);
    /// ```
    pub fn eval_as<T: FromJs>(&mut self, source: &str) -> Result<T, JsError> {
        let v = self.eval(source)?;
        T::from_js(self, v)
    }

    /// Parses and evaluates a classic script, discarding the completion
    /// value. `file_name` is the referrer for dynamic `import()`.
    ///
    /// Like [`Runtime::eval`], the evaluation's temporary GC roots are
    /// dropped when it returns: values the embedder keeps afterwards must be
    /// held in handles ([`Value`], [`Object`]) or be reachable from the
    /// global object.
    pub fn eval_script(&mut self, source: &str, file_name: &str) -> Result<(), JsError> {
        self.vm.script_path = file_name.to_owned();
        enter(self, |vm, _| {
            let realm = vm.realm;
            match vm.eval_script_in(source, realm) {
                Ok(_) => Ok(()),
                Err(ScriptError::Syntax(msg)) => Err(Fail::Error(JsError::Syntax(msg))),
                Err(ScriptError::Throw(t)) => Err(Fail::Throw(t)),
            }
        })
    }

    /// Like [`Runtime::eval_script`] but returns the completion value
    /// formatted for a REPL (strings quoted).
    pub fn eval_to_string(&mut self, source: &str, file_name: &str) -> Result<String, JsError> {
        self.vm.script_path = file_name.to_owned();
        enter(self, |vm, _| {
            let realm = vm.realm;
            let v = match vm.eval_script_in(source, realm) {
                Ok(v) => v,
                Err(ScriptError::Syntax(msg)) => return Err(Fail::Error(JsError::Syntax(msg))),
                Err(ScriptError::Throw(t)) => return Err(Fail::Throw(t)),
            };
            Ok(match &v {
                RawValue::String(s) => format!("{:?}", s.to_rust_string()),
                RawValue::Object(_) => vm
                    .to_string(&v)
                    .map(|s| s.to_rust_string())
                    .unwrap_or_else(|_| "[object]".into()),
                other => vm
                    .to_string(other)
                    .map(|s| s.to_rust_string())
                    .unwrap_or_default(),
            })
        })
    }

    // ---------------------------------------------------------- modules

    /// Installs the loader used by `import` declarations and `import()`
    /// (replacing any previous one). Without a loader, imports fail.
    pub fn set_module_loader(&mut self, loader: impl ModuleLoader + 'static) {
        self.vm.module_loader = Some(into_vm_loader(Box::new(loader)));
    }

    /// Evaluates module `source` under the name `name` (its imports are
    /// resolved by the module loader relative to `name`), runs pending jobs
    /// (top-level `await`) and returns the module namespace object.
    pub fn load_module(&mut self, name: &str, source: &str) -> Result<Object, JsError> {
        crate::parse_module(source)?;
        enter(self, |vm, reg| {
            let m = vm.add_module(name.to_owned(), source)?;
            finish_module(vm, reg, m)
        })
    }

    /// Imports the module `specifier` through the module loader (resolved
    /// without a referrer), evaluates it if needed and returns its
    /// namespace object.
    pub fn import(&mut self, specifier: &str) -> Result<Object, JsError> {
        enter(self, |vm, reg| {
            let Some(loader) = vm.module_loader.as_mut() else {
                return Err(Fail::Throw(vm.type_error("no module loader")));
            };
            let (name, source) = match loader("", specifier, oxide_js_vm::module::MODULE_JS) {
                Ok(r) => r,
                Err(e) => {
                    let msg = format!("Cannot load module '{specifier}': {e}");
                    return Err(Fail::Throw(vm.type_error(&msg)));
                }
            };
            let realm = vm.realm;
            let m = match vm
                .modules
                .iter()
                .position(|m| m.path == name && m.realm == realm)
            {
                Some(i) => u32::try_from(i).unwrap_or(u32::MAX),
                None => vm.add_module(name, &source)?,
            };
            finish_module(vm, reg, m)
        })
    }

    /// Parses, links and evaluates a module read from `path` (its imports
    /// resolve relative to `path` through the module loader), and runs
    /// pending jobs.
    pub fn eval_module(&mut self, path: &Path, source: &str) -> Result<(), JsError> {
        crate::parse_module(source)?;
        let name = path.to_string_lossy().into_owned();
        enter(self, |vm, _| {
            let promise = vm.run_module(name, source)?;
            vm.run_jobs()?;
            if let RawValue::Object(p) = promise
                && let ObjectKind::Promise(d) = &vm.obj_for_kind(p).kind
                && let PromiseState::Rejected(e) = d.state.clone()
            {
                return Err(Fail::Throw(Throw::Value(e)));
            }
            Ok(())
        })
    }

    // ------------------------------------------------------------- jobs

    /// Runs pending promise jobs until the job queue is empty. Like
    /// [`Runtime::eval_script`], temporaries created by the jobs are
    /// unrooted when it returns.
    pub fn run_jobs(&mut self) -> Result<(), JsError> {
        enter(self, |vm, _| Ok(vm.run_jobs()?))
    }

    /// How many FinalizationRegistries wait for their cleanup task: the
    /// collector queues one for each registry whose targets it collected
    /// (HostEnqueueFinalizationRegistryCleanupJob). A host runs them as
    /// tasks of their own, after the promise jobs of the current task
    /// ([`Runtime::run_finalization_cleanup`]).
    pub fn pending_finalization_cleanups(&self) -> usize {
        self.vm.pending_finalization_cleanups()
    }

    /// Runs the first queued FinalizationRegistry cleanup task (the
    /// registry's callback for each of its collected targets), then the
    /// promise jobs it queued. Returns false if none was queued.
    pub fn run_finalization_cleanup(&mut self) -> Result<bool, JsError> {
        enter(self, |vm, _| {
            let ran = vm.run_finalization_cleanup()?;
            if ran {
                vm.run_jobs()?;
            }
            Ok(ran)
        })
    }

    /// Runs jobs until `promise` settles; returns its value or its rejection
    /// reason as an error. Fails if the promise is still pending once the
    /// job queue is empty (it waits for something outside the engine).
    pub fn await_promise(&mut self, promise: &Promise) -> Result<Value, JsError> {
        self.run_jobs()?;
        match promise.state(self) {
            FacadePromiseState::Fulfilled(v) => Ok(v),
            FacadePromiseState::Rejected(reason) => {
                let (vm, reg) = self.parts();
                let raw = crate::context::to_raw(reg, &reason);
                Err(throw_to_error(vm, reg, Throw::Value(raw)))
            }
            FacadePromiseState::Pending => Err(JsError::error(
                "promise is still pending after the job queue was drained",
            )),
        }
    }

    // ---------------------------------------------------- host functions

    /// The main realm's global object.
    pub fn global(&mut self) -> Object {
        Context::global(self)
    }

    /// Defines a global function implemented in Rust (see
    /// [`Function::new`]).
    ///
    /// ```
    /// let mut rt = oxide_js::Runtime::new();
    /// rt.register_function("add", |cx| Ok(cx.arg::<f64>(0)? + cx.arg::<f64>(1)?))
    ///     .unwrap();
    /// assert_eq!(rt.eval("add(2, 3)").unwrap().as_number(), Some(5.0));
    /// ```
    pub fn register_function<F, R>(&mut self, name: &str, f: F) -> Result<(), JsError>
    where
        F: Fn(&mut CallContext<'_>) -> Result<R, JsError> + 'static,
        R: IntoJs,
    {
        let func = Function::new(self, name, f);
        let g = self.global();
        g.set(self, name, func)
    }

    /// Defines a global value.
    pub fn set_global(&mut self, name: &str, value: impl IntoJs) -> Result<(), JsError> {
        let g = self.global();
        g.set(self, name, value)
    }

    /// The JavaScript value behind `error` (see [`Context::exception_value`]).
    pub fn exception_value(&mut self, error: &JsError) -> Option<Value> {
        Context::exception_value(self, error)
    }

    /// Sends `print(...)` output to `handler` instead of the buffer read by
    /// [`Runtime::take_printed`].
    ///
    /// ```
    /// use std::cell::RefCell;
    /// use std::rc::Rc;
    ///
    /// let mut rt = oxide_js::Runtime::new();
    /// let lines = Rc::new(RefCell::new(Vec::new()));
    /// let sink = lines.clone();
    /// rt.set_print_handler(move |line| sink.borrow_mut().push(line.to_owned()));
    /// rt.eval("print('hi', 1 + 1)").unwrap();
    /// assert_eq!(*lines.borrow(), ["hi 2"]);
    /// ```
    pub fn set_print_handler(&mut self, handler: impl FnMut(&str) + 'static) {
        self.install_print_handler(Some(Box::new(handler)));
    }

    /// Removes the print handler: `print` output goes to the buffer again.
    pub fn clear_print_handler(&mut self) {
        self.install_print_handler(None);
    }

    fn install_print_handler(&mut self, handler: Option<PrintFn>) {
        let mark = self.vm.root_stack_mark();
        let mut data = HostData::new(&PRINT_CLASS);
        data.payload = Some(Box::new(PrintBox(Rc::new(RefCell::new(handler)))));
        let holder = self
            .vm
            .alloc(JsObject::new(None, ObjectKind::Host(Box::new(data))));
        self.vm
            .host_data
            .insert(PRINT_KEY, RawValue::Object(holder));
        self.vm.truncate_roots(mark);
    }

    /// Returns and clears the lines written by `print` (when no print
    /// handler is installed).
    pub fn take_printed(&mut self) -> Vec<String> {
        std::mem::take(&mut self.vm.printed)
    }

    // ----------------------------------------------------------- limits

    /// Sets the interpreter step budget (`None` = unlimited). The budget is
    /// shared by all following execution until it is set again; when it
    /// runs out, execution fails with [`JsError::Halted`].
    pub fn set_step_limit(&mut self, steps: Option<u64>) {
        self.vm.steps_left = steps.unwrap_or(u64::MAX);
    }

    /// Whether `Atomics.wait` may suspend this agent (ECMA-262
    /// \[\[CanBlock]]): with false it throws a TypeError, as on a browser's
    /// main thread. By default a wait blocks for at most a second (a minute
    /// with the test262 host); true lifts the bound.
    pub fn set_agent_can_block(&mut self, on: bool) {
        let v = if on {
            RawValue::Number(f64::INFINITY)
        } else {
            RawValue::Bool(false)
        };
        self.vm
            .host_data
            .insert(oxide_js_builtins::atomics::CAN_BLOCK_KEY, v);
    }

    /// The remaining step budget (`None` = unlimited).
    pub fn steps_left(&self) -> Option<u64> {
        (self.vm.steps_left != u64::MAX).then_some(self.vm.steps_left)
    }

    /// Limits the number of live heap cells (`None` = unlimited); exceeding
    /// it (after a collection) fails with [`JsError::Halted`].
    pub fn set_heap_limit(&mut self, cells: Option<usize>) {
        self.vm.set_heap_limit(cells);
    }

    /// Native stack budget (bytes) for nested calls; exceeding it throws a
    /// `RangeError`. Keep it well below the size of the thread's stack
    /// (default: 4 MiB, which needs an 8 MiB thread stack).
    pub fn set_stack_limit(&mut self, bytes: usize) {
        self.vm.stack_limit = bytes;
    }

    /// Turns the baseline JIT on or off (see [`RuntimeBuilder::jit`]);
    /// returns whether it is on. Code compiled so far is kept while the JIT
    /// is on and dropped when it is turned off.
    pub fn set_jit(&mut self, on: bool, threshold: u32) -> bool {
        #[cfg(feature = "jit")]
        {
            if on && !self.vm.jit_enabled() {
                let ok = oxide_js_jit::install(&mut self.vm, threshold);
                self.set_wasm_compiled(ok && !env_off("OXJS_WASM_JIT"));
                return ok;
            }
            if on {
                return true;
            }
        }
        let _ = (on, threshold);
        self.vm.set_jit(None, 0);
        self.set_wasm_compiled(false);
        false
    }

    /// Whether WebAssembly modules created from now on are compiled to
    /// machine code (features `wasm` and `jit`; by default they are while
    /// the JIT is on, unless `OXJS_WASM_JIT=0`) or interpreted. Returns
    /// whether they are compiled.
    pub fn set_wasm_compiled(&mut self, on: bool) -> bool {
        #[cfg(all(feature = "wasm", feature = "jit"))]
        {
            let backend = if on {
                oxide_js_jit::wasm::backend()
            } else {
                None
            };
            let compiled = backend.is_some();
            let mark = self.vm.root_stack_mark();
            oxide_js_wasm::set_backend(&mut self.vm, backend);
            self.vm.truncate_roots(mark);
            compiled
        }
        #[cfg(not(all(feature = "wasm", feature = "jit")))]
        {
            let _ = on;
            false
        }
    }

    /// Whether the baseline JIT is on.
    pub fn jit_enabled(&self) -> bool {
        self.vm.jit_enabled()
    }

    /// A flag that stops execution with [`JsError::Halted`] when set (from
    /// any thread). Reset it to `false` before running code again.
    pub fn interrupt_handle(&self) -> Arc<AtomicBool> {
        self.vm.interrupt_handle()
    }

    /// Collects garbage at every safepoint (for testing embedders' rooting).
    pub fn set_gc_stress(&mut self, on: bool) {
        self.vm.set_gc_stress(on);
    }

    /// Runs a garbage collection now.
    pub fn collect_garbage(&mut self) {
        self.reg.drain(&mut self.vm);
        self.vm.collect_garbage();
    }

    /// Releases memory the engine can rebuild on demand (syntax trees kept
    /// for lazily compiled functions, the compiled code cache); see
    /// [`Vm::trim_memory`]. Returns the approximate bytes released and
    /// the number of syntax trees kept.
    pub fn trim_memory(&mut self, only_unused: bool, keep_code: bool) -> (usize, usize) {
        let r = self.vm.trim_memory(only_unused, keep_code);
        (r.bytes, r.kept)
    }

    /// Number of live heap cells.
    pub fn heap_live(&self) -> usize {
        self.vm.heap_live()
    }

    // -------------------------------------------------------------- raw

    /// **Unstable.** The VM (see [`raw`](crate::raw)).
    pub fn vm(&self) -> &Vm {
        &self.vm
    }

    /// **Unstable.** The VM, mutably (see [`raw`](crate::raw)). Values
    /// created through it are only rooted until the next facade call; root
    /// them yourself (`Vm::persistent`) or wrap them with
    /// [`Object::from_raw`].
    pub fn vm_mut(&mut self) -> &mut Vm {
        &mut self.vm
    }

    /// **Unstable.** The main realm's index.
    pub fn realm(&self) -> RealmId {
        self.realm
    }

    /// **Unstable.** Converts an engine throw completion into a [`JsError`].
    pub fn describe_throw(&mut self, t: Throw) -> JsError {
        throw_to_error(&mut self.vm, &self.reg, t)
    }
}

/// Links and evaluates module `m`, drains jobs and returns its namespace.
fn finish_module(vm: &mut Vm, reg: &Rc<Registry>, m: u32) -> Result<Object, Fail> {
    vm.link_module(m)?;
    let promise = vm.evaluate_module(m)?;
    vm.run_jobs()?;
    if let RawValue::Object(p) = promise
        && let ObjectKind::Promise(d) = &vm.obj_for_kind(p).kind
        && let PromiseState::Rejected(e) = d.state.clone()
    {
        return Err(Fail::Throw(Throw::Value(e)));
    }
    let ns = vm.module_namespace(m);
    Ok(Object::from_ref(vm, reg, ns))
}
