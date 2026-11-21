use std::path::Path;

use super::*;

fn run(src: &str) -> Vec<String> {
    let mut rt = Runtime::new();
    rt.eval_script(src, "t.js")
        .unwrap_or_else(|e| panic!("{e}"));
    rt.run_jobs().unwrap();
    rt.take_printed()
}

#[test]
fn syntax_errors_are_reported_before_execution() {
    let mut rt = Runtime::new();
    assert!(matches!(
        rt.eval_script("let let = 1;", "t.js"),
        Err(JsError::Syntax(_))
    ));
    assert!(matches!(
        rt.eval_module(Path::new("m.js"), "export { missing };"),
        Err(JsError::Syntax(_))
    ));
    assert_eq!(parse_module("export const x = 1;"), Ok(()));
    let Err(JsError::Syntax(msg)) = parse_script("var x =\n  ;") else {
        panic!("expected a syntax error");
    };
    assert!(msg.ends_with("(2:3)"), "{msg}");
}

#[test]
fn basics() {
    assert_eq!(run("print(1 + 2, 'a' + 1)"), ["3 a1"]);
    assert_eq!(
        run("function f(n) { return n < 2 ? n : f(n - 1) + f(n - 2); } print(f(20))"),
        ["6765"]
    );
    assert_eq!(
        run("var o = { a: 1, get b() { return this.a + 1; } }; print(o.b, Object.keys(o).join())"),
        ["2 a,b"]
    );
    assert_eq!(
        run("let [a, , b = 3, ...r] = [1, 2, undefined, 4, 5]; print(a, b, r.join())"),
        ["1 3 4,5"]
    );
}

#[test]
fn closures_classes_generators() {
    assert_eq!(
        run("function mk() { let c = 0; return () => ++c; } let k = mk(); k(); print(k())"),
        ["2"]
    );
    assert_eq!(
        run(
            "class A { #x = 1; get x() { return this.#x; } static s() { return 's'; } }
             class B extends A { constructor() { super(); this.y = 2; } }
             let b = new B(); print(b.x, b.y, B.s(), b instanceof A)"
        ),
        ["1 2 s true"]
    );
    assert_eq!(
        run(
            "function* g() { let x = yield 1; yield x * 2; } let it = g(); it.next(); print(it.next(21).value)"
        ),
        ["42"]
    );
}

#[test]
fn exceptions_and_finally() {
    assert_eq!(
        run(
            "function f() { try { throw new TypeError('x'); } catch (e) { return e.name; } finally { print('fin'); } } print(f())"
        ),
        ["fin", "TypeError"]
    );
    let mut rt = Runtime::new();
    let Err(JsError::Thrown { name, message, .. }) =
        rt.eval_script("throw new RangeError('boom')", "t.js")
    else {
        panic!("expected a throw");
    };
    assert_eq!((name.as_str(), message.as_str()), ("RangeError", "boom"));
}

#[test]
fn promises_and_async() {
    assert_eq!(
        run(
            "async function f() { await null; print('b'); return 1; } f().then(v => print('c', v)); print('a');"
        ),
        ["a", "b", "c 1"]
    );
}

#[test]
fn eval_and_with() {
    assert_eq!(
        run("var x = 1; function f() { var x = 2; return eval('x'); } print(f(), eval('x'))"),
        ["2 1"]
    );
    assert_eq!(run("var o = { p: 5 }; with (o) { print(p); }"), ["5"]);
}

#[test]
fn step_limit_stops_infinite_loops() {
    let mut rt = Runtime::new();
    rt.set_step_limit(Some(100_000));
    assert!(matches!(
        rt.eval_script("for (;;) {}", "t.js"),
        Err(JsError::Halted(_))
    ));
}

#[test]
fn deep_recursion_is_a_range_error() {
    let mut rt = Runtime::new();
    let r = rt.eval_script("function f() { return f(); } f();", "t.js");
    assert!(
        matches!(&r, Err(JsError::Thrown { name, .. }) if name == "RangeError"),
        "{r:?}"
    );
}

#[test]
fn gc_stress() {
    let mut rt = Runtime::new();
    rt.set_gc_stress(true);
    rt.eval_script(
        "var keep = [];
         for (var i = 0; i < 50; i++) { keep.push({ i: i, s: 'x' + i }); var garbage = [i, i]; }
         function* g() { var o = { v: 1 }; yield o; yield o.v; }
         var it = g(); var a = it.next().value; var b = it.next().value;
         print(keep.length, keep[49].s, a.v, b);",
        "t.js",
    )
    .unwrap();
    assert_eq!(rt.take_printed(), ["50 x49 1 1"]);
}

#[test]
fn gc_stress_promises() {
    let mut rt = Runtime::new();
    rt.set_gc_stress(true);
    rt.eval_script(
        "Promise.resolve(1).then(v => print('v', v));
         Promise.all([42, 'x']).then(a => print(a.join()));
         async function f() { var o = { k: 7 }; await 0; await null; return o.k; }
         f().then(v => print('f', v));",
        "t.js",
    )
    .unwrap();
    rt.run_jobs().unwrap();
    assert_eq!(rt.take_printed(), ["v 1", "42,x", "f 7"]);
}

#[cfg(feature = "intl")]
fn run_utc(src: &str) -> Vec<String> {
    set_default_time_zone(Some("UTC"));
    run(src)
}

#[cfg(feature = "intl")]
#[test]
fn intl_namespace_and_locale() {
    assert_eq!(
        run_utc(
            "print(Object.prototype.toString.call(Intl), Intl.getCanonicalLocales(['EN-us', 'iw']).join())"
        ),
        ["[object Intl] en-US,he"]
    );
    assert_eq!(
        run_utc(
            "let l = new Intl.Locale('en', { region: 'GB', calendar: 'gregory', numeric: true });
             print(l.toString(), l.maximize().baseName, l.numeric, new Intl.Locale('und').maximize().toString())"
        ),
        ["en-GB-u-ca-gregory-kn en-Latn-GB true en-Latn-US"]
    );
    assert_eq!(
        run_utc(
            "try { new Intl.Locale('en_US'); } catch (e) { print(e.name); } try { Intl.Locale('en'); } catch (e) { print(e.name); }"
        ),
        ["RangeError", "TypeError"]
    );
    assert_eq!(
        run_utc(
            "print(Intl.supportedValuesOf('calendar').includes('gregory'), Intl.supportedValuesOf('timeZone').includes('Europe/Rome'))"
        ),
        ["true true"]
    );
}

#[cfg(feature = "intl")]
#[test]
fn intl_number_format() {
    assert_eq!(
        run_utc(
            "print(new Intl.NumberFormat('en-US').format(1234567.891),
                   new Intl.NumberFormat('de-DE', { style: 'currency', currency: 'EUR' }).format(-1234.5),
                   new Intl.NumberFormat('en-US', { style: 'percent' }).format(0.256),
                   new Intl.NumberFormat('en-US', { notation: 'compact' }).format(1234567),
                   new Intl.NumberFormat('en-US', { notation: 'scientific' }).format(123456),
                   (12345678901234567890n).toLocaleString('en-US'),
                   new Intl.NumberFormat('en', { style: 'unit', unit: 'meter', unitDisplay: 'long' }).format(2))"
        ),
        ["1,234,567.891 -1.234,50\u{a0}€ 26% 1.2M 1.235E5 12,345,678,901,234,567,890 2 meters"]
    );
    assert_eq!(
        run_utc(
            "print(new Intl.NumberFormat('en', { maximumSignificantDigits: 2 }).format('9999999999999999999999999999.5'), new Intl.NumberFormat('en').format(1e308 * 10), new Intl.NumberFormat('en').formatRange(1, 3))"
        ),
        ["10,000,000,000,000,000,000,000,000,000 ∞ 1–3"]
    );
    assert_eq!(
        run_utc(
            "try { new Intl.NumberFormat('en', { style: 'currency' }); } catch (e) { print(e.name); } try { new Intl.NumberFormat('en', { maximumFractionDigits: 101 }); } catch (e) { print(e.name); }"
        ),
        ["TypeError", "RangeError"]
    );
}

#[cfg(feature = "intl")]
#[test]
fn intl_collator_plural_list_relative() {
    assert_eq!(
        run_utc(
            "print(['b', 'a', 'ä', 'z'].sort(new Intl.Collator('sv').compare).join(),
                   'a'.localeCompare('B'), 'a'.localeCompare('A', 'en', { sensitivity: 'base' }),
                   new Intl.PluralRules('en').select(1), new Intl.PluralRules('en', { type: 'ordinal' }).select(22),
                   new Intl.PluralRules('ar').resolvedOptions().pluralCategories.join(),
                   new Intl.ListFormat('en').format(['a', 'b', 'c']),
                   new Intl.RelativeTimeFormat('en', { numeric: 'auto' }).format(-1, 'day'))"
        ),
        ["a,b,z,ä -1 0 one two zero,one,two,few,many,other a, b, and c yesterday"]
    );
}

#[cfg(feature = "intl")]
#[test]
fn intl_date_time_format() {
    assert_eq!(
        run_utc(
            "let d = new Date(Date.UTC(1886, 4, 1, 14, 12, 47));
             print(new Intl.DateTimeFormat('en-US', { dateStyle: 'full', timeZone: 'UTC' }).format(d));
             print(new Intl.DateTimeFormat('en-US', { timeStyle: 'medium', timeZone: 'UTC', hour12: false }).format(d));
             print(new Intl.DateTimeFormat('en-US', { timeZone: 'America/New_York', hour: 'numeric', timeZoneName: 'short' }).format(0));
             print(new Intl.DateTimeFormat().resolvedOptions().timeZone, new Date(0).toString());"
        ),
        [
            "Saturday, May 1, 1886",
            "14:12:47",
            "7\u{202f}PM EST",
            "UTC Thu Jan 01 1970 00:00:00 GMT+0000 (Coordinated Universal Time)"
        ]
    );
    assert_eq!(
        run_utc(
            "print(new Temporal.PlainDate(2021, 8, 4).toLocaleString('en-US'), new Intl.DateTimeFormat('en', { timeZone: 'UTC' }).format(8.64e15))"
        ),
        ["8/4/2021 9/13/275760"]
    );
}

#[cfg(feature = "intl")]
#[test]
fn intl_segmenter_display_names_duration() {
    assert_eq!(
        run_utc(
            "let s = new Intl.Segmenter('en', { granularity: 'word' });
             print([...s.segment('Hi, you!')].filter(x => x.isWordLike).map(x => x.segment).join('|'),
                   s.segment('abc').containing(1).segment,
                   new Intl.DisplayNames('en', { type: 'region' }).of('DE'),
                   new Intl.DurationFormat('en', { style: 'long' }).format({ hours: 1, minutes: 30 }))"
        ),
        ["Hi|you abc Germany 1 hour, 30 minutes"]
    );
}

#[cfg(feature = "intl")]
#[test]
fn intl_options_robustness() {
    // Getters observe a fixed read order; abrupt completions propagate.
    assert_eq!(
        run_utc(
            "let log = [];
             new Intl.NumberFormat('en', new Proxy({}, { get(t, k) { log.push(k); } }));
             print(log.slice(0, 4).join());
             try { new Intl.DateTimeFormat('en', { get hour() { throw new Error('boom'); } }); } catch (e) { print(e.message); }
             try { new Intl.Collator('x'); } catch (e) { print(e.name); }
             print(new Intl.NumberFormat('en', { maximumFractionDigits: 100 }).format(1e-50).length > 50, new Intl.NumberFormat('en', { maximumFractionDigits: 100 }).format(Number.MIN_VALUE))"
        ),
        ["localeMatcher,numberingSystem,style,currency", "boom", "RangeError", "true 0"]
    );
}
