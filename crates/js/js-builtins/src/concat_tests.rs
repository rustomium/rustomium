//! `Array.prototype.concat`'s fast path (`array::concat_fast`): plain
//! dense arrays are copied directly, and every case where a step of the
//! generic algorithm could be observed (species, @@isConcatSpreadable,
//! holes, proxies, accessors) still gives the generic result.

use oxide_js_vm::Vm;
use oxide_js_vm::vm::HostHooks;

fn eval(src: &str) -> String {
    let mut vm = Vm::new(HostHooks {
        init_realm: crate::init_realm,
        print: None,
    });
    let realm = vm.create_realm();
    vm.realm = realm;
    let v = vm
        .eval_script_in(src, realm)
        .unwrap_or_else(|e| panic!("{src}: {e:?}"));
    vm.to_string(&v).unwrap().to_rust_string()
}

#[test]
fn plain_arrays_and_values() {
    assert_eq!(
        eval("[1, 2].concat([3], 4, 'x', [[5]]).join('|')"),
        "1|2|3|4|x|5"
    );
    assert_eq!(
        eval("var a = [1]; var b = a.concat(); b !== a && b.length === 1"),
        "true"
    );
    assert_eq!(
        eval("var o = {}; var r = [].concat(o, null, undefined); r[0] === o && r.length"),
        "3"
    );
    assert_eq!(
        eval("Object.getPrototypeOf([1].concat([2])) === Array.prototype"),
        "true"
    );
}

#[test]
fn holes_stay_holes() {
    assert_eq!(
        eval("var r = [1, , 3].concat([4]); (1 in r) + ',' + r.length"),
        "false,4"
    );
    assert_eq!(
        eval(
            "Array.prototype[1] = 'p'; var r = [0, , 2].concat(); delete Array.prototype[1]; r.hasOwnProperty(1) + r[1]"
        ),
        "truep"
    );
}

#[test]
fn species_is_respected() {
    assert_eq!(
        eval("class A extends Array {}; var a = new A(); a.push(1); a.concat([2]) instanceof A"),
        "true"
    );
    assert_eq!(
        eval(
            "var n = 0; Object.defineProperty(Array, Symbol.species, { get() { n++; return undefined; }, configurable: true }); [1].concat([2]); n"
        ),
        "1"
    );
    assert_eq!(
        eval(
            "var a = [1]; a.constructor = function () { return { length: 0 }; }; a.constructor[Symbol.species] = a.constructor; Array.isArray(a.concat([2]))"
        ),
        "false"
    );
    assert_eq!(
        eval(
            "Array.prototype.constructor = Object; var r = [1].concat([2]); Array.prototype.constructor = Array; Array.isArray(r)"
        ),
        "true"
    );
}

#[test]
fn is_concat_spreadable_is_respected() {
    assert_eq!(
        eval("var b = [2, 3]; b[Symbol.isConcatSpreadable] = false; [1].concat(b).length"),
        "2"
    );
    assert_eq!(
        eval(
            "var o = { length: 2, 0: 'a', 1: 'b' }; o[Symbol.isConcatSpreadable] = true; [1].concat(o).join()"
        ),
        "1,a,b"
    );
    assert_eq!(
        eval(
            "Object.prototype[Symbol.isConcatSpreadable] = false; var r = [1].concat([2]); delete Object.prototype[Symbol.isConcatSpreadable]; r.length"
        ),
        "2"
    );
    assert_eq!(
        eval(
            "var n = 0; Object.defineProperty(Array.prototype, Symbol.isConcatSpreadable, { get() { n++; return true; }, configurable: true }); [1].concat([2], 3); n"
        ),
        "2"
    );
}

#[test]
fn proxies_take_the_generic_path() {
    assert_eq!(
        eval(
            "var log = []; var p = new Proxy([7, 8], { get(t, k, r) { log.push(typeof k === 'symbol' ? 'sym' : k); return Reflect.get(t, k, r); } }); [1].concat(p).join() + '/' + log.join()"
        ),
        "1,7,8/sym,length,0,1"
    );
}
