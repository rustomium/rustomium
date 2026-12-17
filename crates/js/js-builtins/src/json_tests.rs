//! `JSON.parse` and `JSON.stringify` build and read records by shape (see
//! `json.rs`); these tests cover the places where the keys, the shape or
//! the prototypes change on the way.

use oxide_js_vm::Vm;
use oxide_js_vm::vm::HostHooks;

fn new_vm(compact: bool) -> Vm {
    let mut vm = Vm::new(HostHooks {
        init_realm: crate::init_realm,
        print: None,
    });
    vm.set_compact(compact);
    // (Test threads have 2 MB.)
    vm.stack_limit = 1024 * 1024;
    vm.create_realm();
    vm.truncate_roots(0);
    vm
}

fn eval(vm: &mut Vm, src: &str) -> String {
    vm.realm = 0;
    let v = vm
        .eval_script_in(src, 0)
        .unwrap_or_else(|e| panic!("{src}: {e:?}"));
    let s = vm.to_string(&v).unwrap().to_rust_string();
    vm.truncate_roots(0);
    s
}

/// Each script's result, with and without compact objects.
fn check(cases: &[(&str, &str)]) {
    for compact in [false, true] {
        let mut vm = new_vm(compact);
        for (src, want) in cases {
            assert_eq!(eval(&mut vm, src), *want, "{src} (compact: {compact})");
        }
    }
}

/// Keys, values and descriptors of `x`, recursively, without
/// `JSON.stringify`.
const DUMP: &str = r#"function dump(x) {
    if (Array.isArray(x)) return "[" + x.map(dump).join() + "]";
    if (x === null || typeof x !== "object") return typeof x === "string" ? "'" + x + "'" : String(x);
    if (Object.getPrototypeOf(x) !== Object.prototype) return "proto?";
    return "{" + Reflect.ownKeys(x).map((k) => {
        let d = Object.getOwnPropertyDescriptor(x, k);
        if (!d.writable || !d.enumerable || !d.configurable) return "attrs?";
        return String(k) + ":" + dump(x[k]);
    }).join() + "}";
} 1"#;

#[test]
fn parse_builds_the_same_objects_as_property_by_property() {
    check(&[
        (DUMP, "1"),
        // Same keys, fewer, more, other order, none.
        (
            r#"dump(JSON.parse('[{"a":1,"b":2},{"a":3,"b":4},{"a":5},{"a":6,"b":7,"c":8},{"b":9,"a":10},{},{"a":1,"b":2}]'))"#,
            "[{a:1,b:2},{a:3,b:4},{a:5},{a:6,b:7,c:8},{b:9,a:10},{},{a:1,b:2}]",
        ),
        // A repeated key keeps its place and takes the last value.
        (
            r#"dump(JSON.parse('[{"a":1,"b":2},{"a":1,"a":2,"b":3},{"a":1,"b":2,"a":3},{"a":1,"b":2}]'))"#,
            "[{a:1,b:2},{a:2,b:3},{a:3,b:2},{a:1,b:2}]",
        ),
        // Index keys come first, in numeric order, wherever they are.
        (
            r#"dump(JSON.parse('[{"a":1,"b":2},{"a":1,"7":2,"b":3,"2":4},{"3":1},{"01":1,"1":2}]'))"#,
            "[{a:1,b:2},{2:4,7:2,a:1,b:3},{3:1},{1:2,01:1}]",
        ),
        // Escaped keys; a key that is a prefix of the expected one.
        (
            r#"dump(JSON.parse('[{"ab":1},{"\\u0061b":2},{"a":3},{"abc":4},{"a\\"b":5},{"a\\"b":6}, { "ab" : 7 } ]'))"#,
            "[{ab:1},{ab:2},{a:3},{abc:4},{a\"b:5},{a\"b:6},{ab:7}]",
        ),
        // `__proto__` is an ordinary key; nesting; empty key.
        (
            r#"dump(JSON.parse('{"__proto__":{"x":[{"y":[]},{"y":{}}]},"":{"":null}}'))"#,
            "{__proto__:{x:[{y:[]},{y:{}}]},:{:null}}",
        ),
        // More properties than a shape has, twice; then one repeated.
        (
            r#"var big = "{" + Array.from({length: 700}, (_, i) => `"k${i}":${i}`).join() + "}";
               var two = JSON.parse("[" + big + "," + big.replace('"k699"', '"k3"') + "]");
               [two[0].k699, Object.keys(two[0]).length, two[1].k3, Object.keys(two[1]).length, Object.keys(two[1])[3]].join()"#,
            "699,700,699,699,k3",
        ),
        // The new objects are independent, and usable as any other.
        (
            r#"var l = JSON.parse('[{"a":1,"b":{"c":2}},{"a":1,"b":{"c":2}}]');
               l[0].a = 5; l[0].z = 1; delete l[0].b.c; Object.freeze(l[1]);
               dump(l[0]) + JSON.stringify(l[1]) + Object.isFrozen(l[1])"#,
            r#"{a:5,b:{},z:1}{"a":1,"b":{"c":2}}true"#,
        ),
    ]);
}

#[test]
fn parse_errors_and_revivers() {
    check(&[
        (
            r#"var bad = ['{"a":1,"a"}', '[{"a":1},{"a"1}]', '[{"a":1},{"a":1,}]', '[{"a":1},{"a":1', '{"a":1]', '[1,]',
                 '[1 2]', '{', '[', '{"a', '"\n"', '{a:1}', '[{"a":1}{"a":1}]', '', '{"a":}', '[{"a":1},{"a" "b"}]', '01', '1.', '-'];
               bad.filter((t) => { try { JSON.parse(t); return true; } catch (e) { return !(e instanceof SyntaxError); } }).length"#,
            "0",
        ),
        (
            r#"var log = [];
               var r = JSON.parse('{"a":1,"b":[2,{"c":3.0}],"a":4}', function (k, v, c) {
                   log.push(k + "=" + (c.source ?? "-")); return typeof v === "number" ? v + 1 : v; });
               log.join() + JSON.stringify(r)"#,
            r#"a=4,0=2,c=3.0,1=-,b=-,=-{"a":5,"b":[3,{"c":4}]}"#,
        ),
        // Deep nesting is an error, not a crash.
        (
            r#"var n = 0;
               for (let [o, v, c] of [["[", "", "]"], ['{"a":', "1", "}"]])
                   for (let f of [undefined, (k, v) => v])
                       try { JSON.parse(o.repeat(1e6) + v + c.repeat(1e6), f); n++; } catch (e) { if (e instanceof RangeError || e.name === "InternalError") n++; }
               n"#,
            "4",
        ),
    ]);
}

#[test]
fn stringify_follows_changes_made_by_script() {
    check(&[
        (
            r#"JSON.stringify([{a:1,b:"x\n \ud800é",c:[true,null,undefined,()=>1]},{a:undefined,b:()=>1,c:Symbol()},{a:-0,b:-12,c:1.5,d:1e21,e:NaN,f:123456789012,g:999999999,h:-2147483648}])"#,
            "[{\"a\":1,\"b\":\"x\\n\u{2028}\\ud800é\",\"c\":[true,null,null,null]},{},{\"a\":0,\"b\":-12,\"c\":1.5,\"d\":1e+21,\"e\":null,\"f\":123456789012,\"g\":999999999,\"h\":-2147483648}]",
        ),
        (
            r#"JSON.stringify({a:{},b:[],c:{d:undefined,e:[{f:1}]}}, null, 2)"#,
            "{\n  \"a\": {},\n  \"b\": [],\n  \"c\": {\n    \"e\": [\n      {\n        \"f\": 1\n      }\n    ]\n  }\n}",
        ),
        // Getters, hidden and symbol keys, elements, property lists.
        (
            r#"var o = {a:1, get b() { return 2; }, [Symbol()]: 3, 5: 4}; Object.defineProperty(o, "h", {value: 1});
               JSON.stringify([o, {x:1, get y() { return {z:1}; }}]) + JSON.stringify({a:1,b:{b:2,c:3}}, ["b"])"#,
            r#"[{"5":4,"a":1,"b":2},{"x":1,"y":{"z":1}}]{"b":{"b":2}}"#,
        ),
        // `toJSON`, own, inherited, and how it is called.
        (
            r#"class P { constructor(v) { this.v = v; } toJSON(k) { return [k, typeof k, this.v]; } }
               JSON.stringify({p:new P(1),q:[new P(2),{toJSON:3}],d:new Date(0)})"#,
            r#"{"p":["p","string",1],"q":[["0","string",2],{"toJSON":3}],"d":"1970-01-01T00:00:00.000Z"}"#,
        ),
        // A `toJSON` that appears on the prototype half way.
        (
            r#"var s = JSON.stringify([{a:1},{get a() { Object.prototype.toJSON = function () { return "late"; }; return 2; }},{a:1},[]]);
               delete Object.prototype.toJSON; s + JSON.stringify([{a:1}])"#,
            r#"[{"a":1},{"a":2},"late","late"][{"a":1}]"#,
        ),
        (
            r#"var s = JSON.stringify([{a:1},{toJSON() { Object.prototype.toJSON = () => 7; return 2; }},{a:1}]);
               delete Object.prototype.toJSON; s"#,
            r#"[{"a":1},2,7]"#,
        ),
        // The object changes while its members are written: the keys are
        // those it had, each read when it is reached.
        (
            r#"var o = {a:{toJSON() { delete o.b; o.c = 9; o.d = 1; return 0; }}, b:1, c:2}; JSON.stringify(o)"#,
            r#"{"a":0,"c":9}"#,
        ),
        (
            r#"var o = {a:{toJSON() { Object.defineProperty(o, "b", {get() { return "got"; }, enumerable: false}); return 0; }}, b:1}; JSON.stringify(o)"#,
            r#"{"a":0,"b":"got"}"#,
        ),
        (
            r#"var l = [{toJSON() { l.length = 2; l[1] = "new"; return 0; }}, 1, 2]; JSON.stringify(l)"#,
            r#"[0,"new",null]"#,
        ),
        // Replacers see the holder, the key as a string and the value.
        (
            r#"JSON.stringify({a:[1,{b:2}],c:3}, function (k, v) { return typeof v === "number" ? k + typeof k + (this[k] === v) : v; })"#,
            r#"{"a":["0stringtrue",{"b":"bstringtrue"}],"c":"cstringtrue"}"#,
        ),
        // Holes read the prototype; wrappers; cycles.
        (
            r#"Array.prototype[1] = "proto"; var s = JSON.stringify([1,,3]); delete Array.prototype[1]; s + JSON.stringify([new Number(1), new String("s"), new Boolean(false), Object(Symbol())])"#,
            r#"[1,"proto",3][1,"s",false,{}]"#,
        ),
        (
            r#"var o = {a:[{}]}; o.a[0].b = o; try { JSON.stringify(o) } catch (e) { e.name }"#,
            "TypeError",
        ),
        (
            r#"JSON.stringify(new Proxy({a:1,b:new Proxy([1,2], {})}, {}))"#,
            r#"{"a":1,"b":[1,2]}"#,
        ),
        // More shapes and prototypes than are remembered.
        (
            r#"var l = []; for (let i = 0; i < 60; i++) { let o = Object.create(i % 3 ? Object.prototype : {}); o["k" + i] = {i}; l.push(o); }
               JSON.stringify(l) === "[" + l.map((_, i) => `{"k${i}":{"i":${i}}}`).join() + "]""#,
            "true",
        ),
        (
            r#"JSON.stringify(function () {}) === undefined && JSON.stringify(undefined) === undefined"#,
            "true",
        ),
    ]);
}

/// `Object.freeze` and `Object.seal` keep a record in shaped mode, and
/// `Object.assign` and spread copy it at once; what script sees is the
/// same as property by property.
#[test]
fn frozen_records() {
    check(&[
        (
            r#"var attrs = (o) => Reflect.ownKeys(o).map((k) => { let d = Object.getOwnPropertyDescriptor(o, k);
                   return String(k) + (d.writable ? "w" : "") + (d.enumerable ? "e" : "") + (d.configurable ? "c" : ""); }).join();
               var y = Symbol("y"), f = Object.freeze({a:1,b:"s",[y]:2}), s = Object.seal({a:1,b:2});
               [attrs(f), attrs(s), Object.isFrozen(f), Object.isSealed(s), Object.isFrozen(s), Object.isExtensible(f)].join("|")"#,
            "ae,be,Symbol(y)e|awe,bwe|true|true|false|false",
        ),
        (
            r#"var c = Object.assign({}, f), d = {...f}, e = Object.assign({z:0}, f);
               c.a = 5; delete d.b; d.n = 1; [attrs(c), attrs(d), attrs(e), c.a, f.a, d.a, e.b, c[y]].join("|")"#,
            "awec,bwec,Symbol(y)wec|awec,nwec,Symbol(y)wec|zwec,awec,bwec,Symbol(y)wec|5|1|1|s|2",
        ),
        // Stores, additions and deletions fail, in code that saw the same
        // shape before it was frozen too.
        (
            r#""use strict"; var fails = 0;
               function put(o) { o.a = 7; } function add(o) { o.q = 1; } function del(o) { delete o.a; }
               function get(o) { return o.a; }
               for (let g of [put, add, del]) for (let i = 0; i < 300; i++) g({a:1,b:2});
               for (let i = 0; i < 300; i++) {
                   let o = Object.freeze({a:1,b:2});
                   for (let g of [put, add, del]) try { g(o); } catch (e) { fails += e instanceof TypeError; }
                   if (get(o) !== 1 || "q" in o) fails = -1e9;
                   let l = Object.seal({a:1,b:2}); put(l);
                   for (let g of [add, del]) try { g(l); } catch (e) { fails += e instanceof TypeError; }
                   if (get(l) !== 7) fails = -1e9;
               }
               fails"#,
            "1500",
        ),
        // Freezing in the middle of use, twice, after sealing.
        (
            r#"var o = {a:1,b:2}; o.a = 3; Object.seal(o); o.b = 4; Object.freeze(o); Object.freeze(o); o.b = 9;
               attrs(o) + JSON.stringify(o)"#,
            r#"ae,be{"a":3,"b":4}"#,
        ),
        // Accessors, hidden properties, elements, many properties.
        (
            r#"var o = Object.freeze(Object.defineProperty({a:1, get g() { return 5; }, 3:4}, "h", {value: 6, writable: true}));
               var many = Object.freeze(Object.fromEntries(Array.from({length: 100}, (_, i) => ["k" + i, i])));
               [attrs(o), JSON.stringify(Object.assign({}, o)), Object.isFrozen(many), Object.assign({}, many).k99].join("|")"#,
            r#"3e,ae,ge,h|{"3":4,"a":1,"g":5}|true|99"#,
        ),
        (
            r#"var h = Object.freeze(Object.defineProperty({a:1}, "h", {value: 6, writable: true}));
               attrs(h) + JSON.stringify(Object.assign({}, h)) + attrs({...h})"#,
            r#"ae,h{"a":1}awec"#,
        ),
        // A frozen prototype: its read-only properties stop `[[Set]]`.
        (
            r#"var p = Object.freeze({a:1}); var t = Object.create(p); t.a = 2; t.b = 3;
               var r; try { r = Object.assign(Object.create(p), {a:2}).a; } catch (e) { r = e.name; } t.a + "," + t.b + r"#,
            "1,3TypeError",
        ),
    ]);
}
