//! Tests of the embedding API.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crate::*;

#[test]
fn values_round_trip() {
    let mut rt = Runtime::new();
    let v = rt
        .eval("({ a: 1, b: 'x', c: [1, 2], d: null, e: 10n })")
        .unwrap();
    let o = Object::try_from(v).unwrap();
    assert_eq!(o.get_as::<i32>(&mut rt, "a").unwrap(), 1);
    assert_eq!(o.get_as::<String>(&mut rt, "b").unwrap(), "x");
    assert_eq!(o.get_as::<Vec<u8>>(&mut rt, "c").unwrap(), [1, 2]);
    assert_eq!(o.get_as::<Option<f64>>(&mut rt, "d").unwrap(), None);
    let e = o.get_as::<BigInt>(&mut rt, "e").unwrap();
    assert_eq!(e.to_i64(), Some(10));
    assert_eq!(o.keys(&mut rt).unwrap(), ["a", "b", "c", "d", "e"]);
    assert!(o.delete(&mut rt, "a").unwrap());
    assert!(!o.has(&mut rt, "a").unwrap());
    assert!(o.has(&mut rt, "toString").unwrap());
    assert!(!o.has_own(&mut rt, "toString").unwrap());
    // Strict conversions.
    let err = o.get_as::<String>(&mut rt, "c").unwrap_err();
    assert_eq!(err.name(), "TypeError");
    let err = i32::try_from(Value::from(1.5)).unwrap_err();
    assert_eq!(err.name(), "RangeError");
    assert_eq!(Value::from(3u8).type_of(&mut rt), "number");
    let f = rt.eval("(function () {})").unwrap();
    assert_eq!(f.type_of(&mut rt), "function");
    assert!(Function::try_from(f).is_ok());
    assert!(Function::try_from(Value::Object(o)).is_err());
}

#[test]
fn native_functions_and_errors() {
    let mut rt = Runtime::new();
    rt.register_function("sum", |cx| {
        let xs: Vec<f64> = cx.arg(0)?;
        Ok(xs.iter().sum::<f64>())
    })
    .unwrap();
    assert_eq!(rt.eval_as::<f64>("sum([1, 2, 3.5])").unwrap(), 6.5);
    // Argument conversion errors name the argument.
    let err = rt.eval("sum('nope')").unwrap_err();
    assert_eq!(err.name(), "TypeError");
    assert!(err.message().contains("argument 1"), "{err}");

    // Custom error names.
    rt.register_function("custom", |_cx| -> Result<(), JsError> {
        Err(JsError::new("ValidationError", "bad"))
    })
    .unwrap();
    let r: String = rt
        .eval_as(
            "try { custom() } catch (e) { e.name + ':' + e.message + ':' + (e instanceof Error) }",
        )
        .unwrap();
    assert_eq!(r, "ValidationError:bad:true");

    // A JS exception passing through Rust keeps its identity.
    rt.register_function("callIt", |cx| {
        let f: Function = cx.arg(0)?;
        f.call(cx, Value::Undefined, &[])
    })
    .unwrap();
    let same: bool = rt
        .eval_as(
            "const tag = { t: 1 }; try { callIt(() => { throw tag; }) } catch (e) { e === tag }",
        )
        .unwrap();
    assert!(same);

    // The thrown value is available to Rust.
    let err = rt.eval("throw { code: 42 }").unwrap_err();
    let v = rt.exception_value(&err).unwrap();
    let code: i32 = Object::try_from(v)
        .unwrap()
        .get_as(&mut rt, "code")
        .unwrap();
    assert_eq!(code, 42);

    // `this` and rest arguments.
    let f = Function::new(&mut rt, "count", |cx| {
        let this = cx.this();
        let n = cx.rest(0).len(cx)?;
        Ok(format!("{}:{n}", this.type_of(cx)))
    });
    let r = f.call(&mut rt, Value::Null, &[1.into(), 2.into()]).unwrap();
    assert_eq!(r.as_string().unwrap(), "object:2");
}

#[test]
fn closures_keep_state() {
    let mut rt = Runtime::new();
    let calls = Rc::new(Cell::new(0));
    let c = calls.clone();
    rt.register_function("tick", move |_cx| {
        c.set(c.get() + 1);
        Ok(c.get())
    })
    .unwrap();
    rt.eval("for (let i = 0; i < 5; i++) tick()").unwrap();
    assert_eq!(calls.get(), 5);
}

#[test]
fn handles_survive_gc_and_release() {
    let mut rt = Runtime::new();
    rt.set_gc_stress(true);
    let o = Object::new(&mut rt);
    o.set(&mut rt, "x", "kept").unwrap();
    rt.eval("let junk = []; for (let i = 0; i < 200; i++) junk.push({ i });")
        .unwrap();
    rt.collect_garbage();
    assert_eq!(o.get_as::<String>(&mut rt, "x").unwrap(), "kept");
    rt.set_gc_stress(false);

    // Dropped handles are released.
    rt.collect_garbage();
    let base = rt.heap_live();
    let many: Vec<Object> = (0..1000).map(|_| Object::new(&mut rt)).collect();
    rt.collect_garbage();
    assert!(rt.heap_live() >= base + 1000);
    drop(many);
    rt.collect_garbage();
    assert!(rt.heap_live() < base + 100, "{} vs {base}", rt.heap_live());
}

#[test]
fn top_level_calls_do_not_leak_roots() {
    let mut rt = Runtime::new();
    let f: Function = rt
        .eval("() => ({ big: new Array(100).fill(0) })")
        .unwrap()
        .try_into()
        .unwrap();
    rt.collect_garbage();
    let base = rt.heap_live();
    for _ in 0..200 {
        f.call(&mut rt, Value::Undefined, &[]).unwrap();
        rt.eval("({})").unwrap();
    }
    rt.collect_garbage();
    assert!(rt.heap_live() < base + 50, "{} vs {base}", rt.heap_live());
}

#[test]
#[should_panic(expected = "another Runtime")]
fn foreign_handles_panic() {
    let mut a = Runtime::new();
    let mut b = Runtime::new();
    let o = Object::new(&mut a);
    let _ = b.global().set(&mut b, "o", o);
}

#[derive(Debug)]
struct Point {
    x: f64,
    y: f64,
}

#[test]
fn host_classes() {
    let mut rt = Runtime::new();
    let class = Class::<Point>::builder("Point")
        .length(2)
        .constructor(|cx| {
            Ok(Point {
                x: cx.arg(0)?,
                y: cx.arg(1)?,
            })
        })
        .method("norm", |_cx, p| Ok((p.x * p.x + p.y * p.y).sqrt()))
        .getter("x", |_cx, p| Ok(p.x))
        .setter("x", |cx, p, v| {
            p.x = f64::from_js(cx, v)?;
            Ok(())
        })
        .static_method("origin", |cx| {
            let class = Class::<Point>::lookup(cx).expect("registered");
            Ok(class.instance(cx, Point { x: 0.0, y: 0.0 }))
        })
        .build(&mut rt)
        .unwrap();
    rt.set_global("Point", class.constructor()).unwrap();
    assert_eq!(rt.eval_as::<f64>("new Point(3, 4).norm()").unwrap(), 5.0);
    assert_eq!(
        rt.eval_as::<f64>("const p = new Point(1, 1); p.x = 6; p.x")
            .unwrap(),
        6.0
    );
    assert_eq!(rt.eval_as::<f64>("Point.origin().norm()").unwrap(), 0.0);
    assert_eq!(rt.eval_as::<u32>("Point.length").unwrap(), 2);
    assert!(rt.eval_as::<bool>("p instanceof Point").unwrap());
    assert_eq!(
        rt.eval_as::<String>("Object.prototype.toString.call(p)")
            .unwrap(),
        "[object Point]"
    );
    // Brand checks and `new` requirement.
    assert_eq!(
        rt.eval("Point.prototype.norm.call({})").unwrap_err().name(),
        "TypeError"
    );
    assert_eq!(rt.eval("Point(1, 2)").unwrap_err().name(), "TypeError");
    assert_eq!(
        rt.eval("new Point('a', 2)").unwrap_err().name(),
        "TypeError"
    );
    // Subclassing.
    let r: f64 = rt
        .eval_as(
            "class P3 extends Point { twice() { return this.norm() * 2 } }; new P3(3, 4).twice()",
        )
        .unwrap();
    assert_eq!(r, 10.0);
    // Rust-side access.
    let p = class.instance(&mut rt, Point { x: 2.0, y: 0.0 });
    p.host_data::<Point>(&mut rt).unwrap().borrow_mut().y = 2.0;
    let n: f64 = p
        .call_method(&mut rt, "norm", &[])
        .unwrap()
        .try_into()
        .unwrap();
    assert!((n - 8f64.sqrt()).abs() < 1e-12);
    assert!(p.host_data::<String>(&mut rt).is_none());
}

#[test]
fn promises() {
    let mut rt = Runtime::new();
    let (p, r) = Promise::new(&mut rt);
    rt.set_global("p", &p).unwrap();
    let chained: Promise = rt.eval_as("p.then(v => v + 1)").unwrap();
    assert!(matches!(chained.state(&mut rt), PromiseState::Pending));
    let err = rt.await_promise(&chained).unwrap_err();
    assert!(err.message().contains("pending"));
    r.resolve(&mut rt, 41).unwrap();
    assert_eq!(rt.await_promise(&chained).unwrap().as_number(), Some(42.0));

    let rejected: Promise = rt.eval_as("Promise.reject(new RangeError('no'))").unwrap();
    let err = rt.await_promise(&rejected).unwrap_err();
    assert_eq!((err.name(), err.message()), ("RangeError", "no"));

    let (p2, r2) = Promise::new(&mut rt);
    r2.reject_error(&mut rt, JsError::type_error("failed"))
        .unwrap();
    assert_eq!(rt.await_promise(&p2).unwrap_err().name(), "TypeError");

    // async functions driven from Rust.
    let f: Function = rt
        .eval_as("async (x) => { await null; return x * 2 }")
        .unwrap();
    let out: Promise = f
        .call(&mut rt, Value::Undefined, &[5.into()])
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(rt.await_promise(&out).unwrap().as_number(), Some(10.0));
}

#[test]
fn modules_with_loaders() {
    let mut rt = Runtime::new();
    assert!(
        rt.load_module("m", "import 'x';").is_err(),
        "no loader by default"
    );
    let mut loader = MemoryLoader::new();
    loader
        .insert("dep", "export let n = 1; export function inc() { n++; }")
        .insert(
            "main",
            "import { n, inc } from './dep'; inc(); export default n * 10;",
        );
    rt.set_module_loader(loader);
    let ns = rt.import("main").unwrap();
    assert_eq!(ns.get_as::<i32>(&mut rt, "default").unwrap(), 20);
    // Modules are instantiated once.
    let dep = rt.import("dep").unwrap();
    assert_eq!(dep.get_as::<i32>(&mut rt, "n").unwrap(), 2);
    // Top-level await and dynamic import.
    let ns = rt
        .load_module(
            "tla",
            "const m = await import('dep'); export const v = m.n + 1;",
        )
        .unwrap();
    assert_eq!(ns.get_as::<i32>(&mut rt, "v").unwrap(), 3);
    assert_eq!(rt.import("missing").unwrap_err().name(), "TypeError");
}

#[test]
fn fs_loader_sandbox() {
    let dir = std::env::temp_dir().join(format!("oxide-js-fsloader-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("lib")).unwrap();
    std::fs::write(dir.join("lib/a.js"), "export { b } from './b.js';").unwrap();
    std::fs::write(dir.join("lib/b.js"), "export const b = 'bee';").unwrap();
    let mut rt = Runtime::new();
    rt.set_module_loader(FsLoader::sandboxed(&dir));
    let ns = rt.import("lib/a.js").unwrap();
    assert_eq!(ns.get_as::<String>(&mut rt, "b").unwrap(), "bee");
    let err = rt.import("../outside.js").unwrap_err();
    assert!(err.message().contains("outside"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn limits() {
    let mut rt = Runtime::new_bare();
    assert!(rt.eval("typeof print").unwrap().as_string().unwrap() == "undefined");
    rt.set_step_limit(Some(10_000));
    let err = rt.eval("for (;;) {}").unwrap_err();
    assert!(err.is_halted());
    // Not catchable.
    rt.set_step_limit(Some(10_000));
    assert!(
        rt.eval("try { for (;;) {} } catch (e) {}")
            .unwrap_err()
            .is_halted()
    );
    rt.set_step_limit(None);

    rt.set_heap_limit(Some(50_000));
    assert!(
        rt.eval("const a = []; for (;;) a.push({})")
            .unwrap_err()
            .is_halted()
    );
    rt.set_heap_limit(None);

    let flag = rt.interrupt_handle();
    flag.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(rt.eval("for (;;) {}").unwrap_err().is_halted());
    flag.store(false, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(rt.eval_as::<i32>("1 + 1").unwrap(), 2);

    // A halt raised inside a native callback propagates as a halt.
    rt.register_function("spin", |cx| cx.eval("for (;;) {}"))
        .unwrap();
    rt.set_step_limit(Some(10_000));
    assert!(
        rt.eval("try { spin() } catch (e) { 'caught' }")
            .unwrap_err()
            .is_halted()
    );
}

#[test]
fn print_handler_and_builder() {
    let lines = Rc::new(RefCell::new(Vec::new()));
    let sink = lines.clone();
    let mut rt = Runtime::builder().step_limit(Some(1_000_000)).build();
    rt.set_print_handler(move |l| sink.borrow_mut().push(l.to_owned()));
    rt.eval("print('a'); print('b', 2)").unwrap();
    assert_eq!(*lines.borrow(), ["a", "b 2"]);
    rt.clear_print_handler();
    rt.eval("print('c')").unwrap();
    assert_eq!(rt.take_printed(), ["c"]);
    assert!(rt.steps_left().is_some());
    assert!(rt.eval("typeof $262").unwrap().as_string().unwrap() == "undefined");
    let mut t = Runtime::builder().test262_host(true).build();
    assert_eq!(
        t.eval_as::<String>("typeof $262.createRealm").unwrap(),
        "function"
    );
}

#[test]
fn properties_and_arrays() {
    let mut rt = Runtime::new();
    let o = Object::new(&mut rt);
    let getter = Function::new(&mut rt, "get", |_cx| Ok(7));
    o.define_property(
        &mut rt,
        "seven",
        Property::accessor(Some(getter), None).enumerable(true),
    )
    .unwrap();
    o.define_property(&mut rt, "fixed", Property::value(1))
        .unwrap();
    assert_eq!(o.get_as::<i32>(&mut rt, "seven").unwrap(), 7);
    assert_eq!(o.set(&mut rt, "fixed", 2).unwrap_err().name(), "TypeError");
    assert_eq!(o.keys(&mut rt).unwrap(), ["seven"]);
    let sym = Symbol::new(Some("tag"));
    o.set(&mut rt, sym.clone(), true).unwrap();
    assert!(o.get_as::<bool>(&mut rt, sym).unwrap());
    assert_eq!(o.own_keys(&mut rt).unwrap().len(), 3);

    let a: Array = rt.to_js(vec![1, 2, 3]).unwrap().try_into().unwrap();
    a.push(&mut rt, "four").unwrap();
    assert_eq!(a.len(&mut rt).unwrap(), 4);
    assert_eq!(a.get_as::<String>(&mut rt, 3u32).unwrap(), "four");
    let proto = a.prototype(&mut rt).unwrap().unwrap();
    assert!(proto.has_own(&mut rt, "map").unwrap());
    let joined: String = a
        .call_method(&mut rt, "join", &["-".into()])
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(joined, "1-2-3-four");
    let ctor: Function = rt.eval_as("Map").unwrap();
    let m = ctor.construct(&mut rt, &[]).unwrap();
    assert_eq!(m.get_as::<i32>(&mut rt, "size").unwrap(), 0);
}

#[test]
fn syntax_errors() {
    let mut rt = Runtime::new();
    let err = rt.eval("let = ;").unwrap_err();
    assert!(matches!(err, JsError::Syntax(_)));
    assert_eq!(err.name(), "SyntaxError");
    // Inside a callback, eval errors are catchable SyntaxErrors.
    rt.register_function("evalIt", |cx| {
        let src: String = cx.arg(0)?;
        cx.eval(&src)
    })
    .unwrap();
    assert!(
        rt.eval_as::<bool>("try { evalIt('(') } catch (e) { e instanceof SyntaxError }")
            .unwrap()
    );
}

#[cfg(feature = "serde_json")]
#[test]
fn json_conversions() {
    let mut rt = Runtime::new();
    let v = rt
        .eval("({ a: [1, 2.5, 'x', null, undefined], b: { c: true }, f() {} })")
        .unwrap();
    assert_eq!(
        v.to_json(&mut rt).unwrap(),
        serde_json::json!({ "a": [1, 2.5, "x", null, null], "b": { "c": true } })
    );
    let cyc = rt.eval("const o = {}; o.o = o; o").unwrap();
    assert!(cyc.to_json(&mut rt).is_err());
}

#[test]
fn feature_globals() {
    let mut rt = Runtime::new();
    let intl: String = rt.eval_as("typeof Intl").unwrap();
    let temporal: String = rt.eval_as("typeof Temporal").unwrap();
    assert_eq!(intl == "object", cfg!(feature = "intl"));
    assert_eq!(temporal == "object", cfg!(feature = "temporal"));
    if !cfg!(feature = "intl") {
        // Locale-independent fallbacks.
        let s: String = rt
            .eval_as(
                "[(1234.5).toLocaleString(), 12n.toLocaleString(), 'a'.localeCompare('b'), \
                 'i'.toLocaleUpperCase('tr'), typeof new Date(0).toLocaleString()].join()",
            )
            .unwrap();
        assert_eq!(s, "1234.5,12,-1,I,string");
    }
}

#[test]
fn sampling_profiler_records_stacks_without_halting() {
    use std::sync::atomic::Ordering;
    let mut rt = Runtime::new();
    let request = rt.vm_mut().enable_profiler();
    let interrupt = rt.interrupt_handle();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let d = done.clone();
    let sampler = std::thread::spawn(move || {
        while !d.load(Ordering::Relaxed) {
            request.store(true, Ordering::Relaxed);
            interrupt.store(true, Ordering::Relaxed);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    });
    let r = rt.eval_as::<f64>(
        "function hot(n) { let s = 0; for (let i = 0; i < n; i++) s += i % 7; return s; }
         let t = 0; for (let k = 0; k < 40; k++) { t += hot(100000); try { throw new Error('x'); } catch {} } t",
    );
    done.store(true, Ordering::Relaxed);
    sampler.join().unwrap();
    // A sample request left pending at the end is not a halt either.
    rt.interrupt_handle().store(false, Ordering::Relaxed);
    assert!(r.is_ok(), "{r:?}");
    let (samples, _) = rt.vm_mut().take_profile();
    assert!(
        samples.iter().any(|(stack, _)| stack.contains("hot@")),
        "{samples:?}"
    );
    let throws = rt.vm_mut().take_profile_throws();
    assert!(
        throws
            .iter()
            .any(|(t, n)| t.starts_with("Error: x") && *n == 40),
        "{throws:?}"
    );
}
