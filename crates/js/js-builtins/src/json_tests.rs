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

/// Repeated strings come from the parser's cache; keys follow the text of
/// the previous object's keys. What script sees is the same either way.
#[test]
fn parse_reuses_strings_and_key_texts() {
    check(&[
        (DUMP, "1"),
        // Equal values, values equal to keys, escaped and unescaped forms,
        // one-unit, empty, long and very long strings.
        (
            r#"var long = "u".repeat(127) + "v", longer = "w".repeat(129), huge = "x".repeat(5000);
               var t = JSON.stringify([{a:"x",b:"ab",c:long,d:longer,e:huge,f:""},{a:"x",b:"ab",c:long,d:longer,e:huge,f:""}]);
               var l = JSON.parse(t.replace('"ab"', '"\\u0061b"'));
               [l[0].b === l[1].b, l[0].c === long, l[1].d === longer, l[1].e === huge, l[0].a + l[1].f + l[1].b, JSON.stringify(l) === t].join()"#,
            "true,true,true,true,xab,true",
        ),
        // Many distinct strings of the same length and ends (one cache
        // entry for many of them).
        (
            r#"var vals = Array.from({length: 3000}, (_, i) => "a" + String(i).padStart(6, "0") + "z");
               var l = JSON.parse(JSON.stringify(vals.map((v) => ({[v]: v}))));
               l.every((o, i) => Object.keys(o)[0] === vals[i] && o[vals[i]] === vals[i]) + "," + l.length"#,
            "true,3000",
        ),
        // Keys that match the previous object's up to a point; white
        // space around keys and colons; a key that is the previous key
        // plus a quote.
        (
            r#"dump(JSON.parse('[{"a":1,"b":2},{"a":1,"bb":2},{"a":1, "b":2},{"a" :1,"b" : 2},{ "a":1,"b":2 },{"a":1,"b":2,"b":3},{"a\\"":1},{"a":{"a":1,"b":2},"b":{"a":3,"b":4}},{"a":{"a":5,"c":6},"b":{"a":7}}]'))"#,
            "[{a:1,b:2},{a:1,bb:2},{a:1,b:2},{a:1,b:2},{a:1,b:2},{a:1,b:3},{a\":1},{a:{a:1,b:2},b:{a:3,b:4}},{a:{a:5,c:6},b:{a:7}}]",
        ),
        // `__proto__` read through the template is still an own property.
        (
            r#"var l = JSON.parse('[{"__proto__":1,"x":2},{"__proto__":{"y":3},"x":4}]');
               [Object.getPrototypeOf(l[1]) === Object.prototype, l[1].y, Object.keys(l[1]).join(), l[1].__proto__.y, l[0].__proto__].join()"#,
            "true,,__proto__,x,3,1",
        ),
    ]);
}

#[test]
fn parse_numbers_exactly() {
    check(&[
        (
            r#"JSON.parse('[1e400,-1e400,-0,0,0.1,1E2,1e+2,1e-2,-1.5E-7,5e-324,2e-324,1.7976931348623157e308,2.2250738585072011e-308,9007199254740993,123456789012345678901234567890,0.1000000000000000055511151231257827,100000000000000000000000000000000000000000000000000000000000000000000.5]')
                   .map((x) => Object.is(x, -0) ? "-0" : String(x)).join()"#,
            "Infinity,-Infinity,-0,0,0.1,100,100,0.01,-1.5e-7,5e-324,0,1.7976931348623157e+308,2.225073858507201e-308,9007199254740992,1.2345678901234568e+29,0.1,1e+68",
        ),
        // Every digit count up to and past the integer fast path.
        (
            r#"var ok = true; for (var i = 1; i < 25; i++) { var t = "9".repeat(i); if (JSON.parse(t) !== Number(t) || JSON.parse("-" + t + ".5") !== Number("-" + t + ".5")) ok = false; } ok"#,
            "true",
        ),
    ]);
}

#[test]
fn parse_strings_with_escapes_and_surrogates() {
    check(&[
        (
            r#"var s = JSON.parse('["\\ud800","\\udc00\\ud800","\\ud83d\\ude00","a\\u0000b","\\b\\f\\n\\r\\t\\/\\\\\\"","é "]');
               s.map((x) => Array.from(x, (c) => c.codePointAt(0).toString(16)).join(".")).join()"#,
            "d800,dc00.d800,1f600,61.0.62,8.c.a.d.9.2f.5c.22,e9.2028",
        ),
        // A raw control character is an error, also after a long plain run.
        (
            r#"["\u0001", "a".repeat(40) + "\u001f", "a".repeat(40) + "\\x"].filter((t) => { try { JSON.parse('"' + t + '"'); return true; } catch (e) { return false; } }).length"#,
            "0",
        ),
    ]);
}

#[test]
fn parse_large_input_round_trips() {
    check(&[(
        r#"var l = Array.from({length: 20000}, (_, i) => ({id: i, name: "n" + (i % 50), tags: ["a", i % 3 ? "b" : "c"], v: i / 7, ok: i % 2 === 0, nil: null}));
           var t = JSON.stringify(l); var back = JSON.parse(t);
           [JSON.stringify(back) === t, back[19999].v === 19999 / 7, back[7].name, back.length].join()"#,
        "true,true,n7,20000",
    )]);
}

#[test]
fn stringify_numbers_as_number_to_string() {
    check(&[
        (
            r#"var f = new Float64Array(1), u = new Uint32Array(f.buffer), seed = 12345, bad = [];
               function next() { seed = (Math.imul(seed, 1103515245) + 12345) >>> 0; return seed; }
               for (var i = 0; i < 20000 && bad.length < 3; i++) {
                   u[0] = next(); u[1] = next(); var x = f[0];
                   if (Number.isFinite(x) && JSON.stringify(x) !== String(x) && !Object.is(x, -0)) bad.push(String(x));
                   var y = (next() % 100000) / Math.pow(10, next() % 30) * (i % 2 ? 1 : -1);
                   if (JSON.stringify(y) !== String(y) && y !== 0) bad.push(String(y));
               }
               bad.join() || "ok""#,
            "ok",
        ),
        (
            r#"JSON.stringify([-0, 0, NaN, Infinity, -Infinity, 1e21, 1e-7, 1.5e-7, 123e-20, 2**53, 2**70, 0.000001, -1e-6, 4294967295, 4294967296, 1e9, -999999999.5, 5e-324, 1.7976931348623157e308])"#,
            "[0,0,null,null,null,1e+21,1e-7,1.5e-7,1.23e-18,9007199254740992,1.1805916207174113e+21,0.000001,-0.000001,4294967295,4294967296,1000000000,-999999999.5,5e-324,1.7976931348623157e+308]",
        ),
    ]);
}

#[test]
fn stringify_escapes_around_blocks() {
    check(&[(
        r#"var ok = true;
           for (var n = 1; n < 40; n++) for (var at = 0; at < n; at++) for (var c of ["\n", "\"", "\\", "\ud800", "\udc00", "😀", "\u001f", "é"]) {
               var s = "a".repeat(at) + c + "b".repeat(n - at);
               var j = JSON.stringify(s);
               var want = '"' + "a".repeat(at) + ({"\n": "\\n", "\"": '\\"', "\\": "\\\\", "\ud800": "\\ud800", "\udc00": "\\udc00", "\u001f": "\\u001f"}[c] ?? c) + "b".repeat(n - at) + '"';
               if (j !== want || JSON.parse(j) !== s) ok = false;
           }
           ok"#,
        "true",
    )]);
}

#[test]
fn stringify_fast_paths_fall_back() {
    check(&[
        // `toJSON` added to the prototype after the shape was seen without
        // one, then removed again.
        (
            r#"var mk = () => [{a:1,b:[1,2]},{a:2,b:[3]}]; var w = JSON.stringify(mk()) + JSON.stringify(mk());
               Object.prototype.toJSON = function (k) { return "o" + k; }; var x = JSON.stringify(mk());
               Array.prototype.toJSON = function () { return "arr"; }; delete Object.prototype.toJSON; var y = JSON.stringify(mk());
               delete Array.prototype.toJSON; w + x + y + JSON.stringify(mk())"#,
            r#"[{"a":1,"b":[1,2]},{"a":2,"b":[3]}][{"a":1,"b":[1,2]},{"a":2,"b":[3]}]"o""arr"[{"a":1,"b":[1,2]},{"a":2,"b":[3]}]"#,
        ),
        // A getter changes a later sibling, and a sibling's value object.
        (
            r#"var o = {a:1, get b() { o.c = "changed"; o.d.x = 2; return 0; }, c:"first", d:{x:1}}; JSON.stringify(o)"#,
            r#"{"a":1,"b":0,"c":"changed","d":{"x":2}}"#,
        ),
        // Replacer function and array, gaps as strings and numbers.
        (
            r#"var v = {a:1,b:[1,"x",{c:true}],d:null};
               [JSON.stringify(v, (k, x) => typeof x === "number" ? x * 10 : x), JSON.stringify(v, ["b", "a", 0]), JSON.stringify(v, null, "--"), JSON.stringify(v, null, 20).length, JSON.stringify(v, null, new Number(1)), JSON.stringify([], null, 2), JSON.stringify({}, null, 2)].join("|")"#,
            "{\"a\":10,\"b\":[10,\"x\",{\"c\":true}],\"d\":null}|{\"b\":[1,\"x\",{}],\"a\":1}|{\n--\"a\": 1,\n--\"b\": [\n----1,\n----\"x\",\n----{\n------\"c\": true\n----}\n--],\n--\"d\": null\n}|203|{\n \"a\": 1,\n \"b\": [\n  1,\n  \"x\",\n  {\n   \"c\": true\n  }\n ],\n \"d\": null\n}|[]|{}",
        ),
        // BigInt, symbols, proxies, sparse arrays, cycles through arrays.
        (
            r#"var r = [];
               try { JSON.stringify({a:[1n]}); } catch (e) { r.push(e.name); }
               BigInt.prototype.toJSON = function () { return this.toString() + "n"; }; r.push(JSON.stringify([1n, {b: 2n}])); delete BigInt.prototype.toJSON;
               r.push(JSON.stringify({[Symbol("s")]: 1, a: Symbol("t"), b: [Symbol("u")]}));
               r.push(JSON.stringify(new Proxy([1, {a: 2}], { get(t, k) { return k === "length" ? 3 : t[k]; } })));
               var sp = [1, , 3]; sp[6] = 7; r.push(JSON.stringify(sp));
               var cy = [{}]; cy[0].x = [cy]; try { JSON.stringify(cy); } catch (e) { r.push(e.name); }
               r.join("|")"#,
            r#"TypeError|["1n",{"b":"2n"}]|{"b":[null]}|[1,{"a":2},null]|[1,null,3,null,null,null,7]|TypeError"#,
        ),
        // A long result, then a short one, then a long one again (the
        // buffer hint).
        (
            r#"var big = Array.from({length: 5000}, (_, i) => ({i})); var a = JSON.stringify(big), b = JSON.stringify(1), c = JSON.stringify(big);
               [a === c, a.length, b].join()"#,
            "true,53891,1",
        ),
    ]);
}
