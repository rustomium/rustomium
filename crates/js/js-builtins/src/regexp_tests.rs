//! Tests of the RegExp fast paths (see `regexp.rs`): the fast paths are
//! taken for unmodified RegExps, give the generic paths' results, and are
//! not taken once anything they skip could be observed.

use oxide_js_vm::vm::HostHooks;
use oxide_js_vm::{ObjRef, Value, Vm};

use super::pristine;

fn new_vm() -> Vm {
    let mut vm = Vm::new(HostHooks {
        init_realm: crate::init_realm,
        print: None,
    });
    let realm = vm.create_realm();
    vm.realm = realm;
    vm
}

fn eval(vm: &mut Vm, src: &str) -> Value {
    let realm = vm.realm;
    match vm.eval_script_in(src, realm) {
        Ok(v) => v,
        Err(e) => panic!("{src}: {e:?}"),
    }
}

/// The script's completion value, a string.
fn eval_str(src: &str) -> String {
    let mut vm = new_vm();
    match eval(&mut vm, src) {
        Value::String(s) => s.to_rust_string(),
        v => panic!("{src}: not a string: {v:?}"),
    }
}

fn obj(v: Value) -> ObjRef {
    match v {
        Value::Object(o) => o,
        v => panic!("not an object: {v:?}"),
    }
}

fn check(cases: &[(&str, &str)]) {
    for (src, want) in cases {
        assert_eq!(eval_str(src), *want, "{src}");
    }
}

#[test]
fn fresh_regexps_take_the_fast_paths() {
    let mut vm = new_vm();
    for src in [
        "/a/g",
        "new RegExp('a', 'gimsuyd')",
        "RegExp('(?<x>a)')",
        "var r = /a/; r.lastIndex = 'x'; r",
    ] {
        let r = obj(eval(&mut vm, src));
        assert!(pristine(&mut vm, r).is_some(), "{src}");
    }
    // Own properties, another prototype or a subclass: the generic paths.
    for src in [
        "var r = /a/; r.exec = RegExp.prototype.exec; r",
        "var r = /a/; Object.defineProperty(r, 'lastIndex', { writable: false }); r",
        "var r = /a/; r.other = 1; r",
        "class R extends RegExp {} new R('a')",
        "Object.setPrototypeOf(/a/, Object.create(RegExp.prototype))",
    ] {
        let r = obj(eval(&mut vm, src));
        assert!(pristine(&mut vm, r).is_none(), "{src}");
    }
}

#[test]
fn prototype_changes_disable_the_fast_paths() {
    for patch in [
        "RegExp.prototype.exec = function (s) { return null; }",
        "Object.defineProperty(RegExp.prototype, 'flags', { get() { return 'g'; } })",
        "Object.defineProperty(RegExp.prototype, 'global', { get() { return true; } })",
        "Object.defineProperty(RegExp.prototype, 'unicode', { value: false })",
        "RegExp.prototype[Symbol.replace] = function () { return 'x'; }",
        "RegExp.prototype[Symbol.split] = function () { return []; }",
        "RegExp.prototype.constructor = Object",
        "delete RegExp.prototype.unicodeSets",
    ] {
        let mut vm = new_vm();
        let r = obj(eval(&mut vm, "/a/g"));
        assert!(pristine(&mut vm, r).is_some());
        eval(&mut vm, patch);
        assert!(pristine(&mut vm, r).is_none(), "{patch}");
    }
    // Restoring the original value restores the fast paths.
    let mut vm = new_vm();
    let r = obj(eval(
        &mut vm,
        "var e = RegExp.prototype.exec; RegExp.prototype.exec = null; /a/",
    ));
    assert!(pristine(&mut vm, r).is_none());
    eval(&mut vm, "RegExp.prototype.exec = e");
    assert!(pristine(&mut vm, r).is_some());
}

#[test]
fn replace_results() {
    check(&[
        (r"'a-b-c'.replace(/-/g, '+')", "a+b+c"),
        (
            r"'John Smith'.replace(/(\w+)\s(\w+)/, '$2, $1')",
            "Smith, John",
        ),
        (
            r"'abc'.replace(/b/, '[$&|$`|$\'|$$|$0|$9|$')",
            "a[b|a|c|$|$0|$9|$c",
        ),
        (r"'abc'.replace(/(b)/, '$10-$01-$1')", "ab0-b-bc"),
        (
            r"'2020-01'.replace(/(?<y>\d+)-(?<m>\d+)/, '$<m>/$<y>$<z>')",
            "01/2020",
        ),
        (r"'ab'.replace(/a/, '$<x>')", "$<x>b"),
        (
            r"'a1b22'.replace(/\d+/g, function (m, i, s) { return '<' + m + i + s.length + '>'; })",
            "a<115>b<2235>",
        ),
        (
            r"'x=1,y'.replace(/(\w)(=\d)?/g, function () { return JSON.stringify([].slice.call(arguments)); })",
            r#"["x=1","x","=1",0,"x=1,y"],["y","y",null,4,"x=1,y"]"#,
        ),
        (
            r"'x=1'.replace(/(?<k>\w)=(?<v>\d)/g, function () { var g = arguments[arguments.length - 1]; return g.v + g.k + Object.getPrototypeOf(g); })",
            "1xnull",
        ),
        (r"'abc'.replace(/(?:)/g, '-')", "-a-b-c-"),
        (r"'😀x'.replace(/(?:)/gu, '-').length + ''", "6"),
        (r"'😀x'.replace(/(?:)/g, '-').length + ''", "7"),
        (r"'aaba'.replaceAll(/a/g, 'x')", "xxbx"),
        (r"'aaba'.replace(/a/g, function () { return 1; })", "11b1"),
        (r"'abc'.replace(/z/g, 'x')", "abc"),
    ]);
}

#[test]
fn last_index_and_legacy_statics() {
    check(&[
        // Sticky: the match must start at lastIndex, which is updated.
        (
            r"var r = /a/y; r.lastIndex = 1; 'aab'.replace(r, 'X') + r.lastIndex",
            "aXb2",
        ),
        (
            r"var r = /a/y; r.lastIndex = 2; 'aab'.replace(r, 'X') + r.lastIndex",
            "aab0",
        ),
        (
            r"var r = /a/gy; 'aaba'.replace(r, 'X') + r.lastIndex",
            "XXba0",
        ),
        // Non-global, non-sticky: lastIndex is kept.
        (
            r"var r = /a/; r.lastIndex = 5; 'aa'.replace(r, 'b') + r.lastIndex",
            "ba5",
        ),
        (
            r"var r = /a/g; r.lastIndex = 5; 'aa'.replace(r, 'b') + r.lastIndex",
            "bb0",
        ),
        (
            r"var r = /a/g; [r.test('aa'), r.lastIndex, r.test('aa'), r.lastIndex, r.test('aa'), r.lastIndex].join()",
            "true,1,true,2,false,0",
        ),
        (
            r"var r = /a/g; r.lastIndex = 9; [r.test('aa'), r.lastIndex].join()",
            "false,0",
        ),
        (
            r"var r = /c/g; r.lastIndex = 3; 'abcabc'.search(r) + ',' + r.lastIndex",
            "2,3",
        ),
        (
            r"var r = /c/y, o = {}; r.lastIndex = o; 'cab'.search(r) + ',' + (r.lastIndex === o)",
            "0,true",
        ),
        (
            r"var r = /a/g; r.lastIndex = 3; 'aaa'.match(r).length + ',' + r.lastIndex",
            "3,0",
        ),
        (
            r"'abcd'.replace(/(b)(c)/g, 'x'); [RegExp.$1, RegExp.$2, RegExp.$3, RegExp.lastMatch, RegExp.leftContext, RegExp.rightContext, RegExp.lastParen, RegExp.input].join()",
            "b,c,,bc,a,d,c,abcd",
        ),
        (
            r"var seen = []; 'a1b2'.replace(/(\w)(\d)/g, function () { seen.push(RegExp.$1 + RegExp.lastMatch); return ''; }); seen.join()",
            "bb2,bb2",
        ),
        (
            r"/(x)?y/.test('y'); '[' + RegExp.$1 + RegExp.lastParen + ']'",
            "[]",
        ),
        (r"/(a)/.test('a'); /q/.test('a'); RegExp.$1", "a"),
        (r"'a1b2c'.split(/(\d)/); RegExp.lastMatch + RegExp.$1", "22"),
        (r"'ab'.search(/b/); RegExp.leftContext", "a"),
        (
            r"class R extends RegExp {} 'ab'.replace(new R('b'), 'x'); try { RegExp.lastMatch; 'no' } catch (e) { e.name }",
            "TypeError",
        ),
    ]);
}

#[test]
fn legacy_statics_written_in_place() {
    check(&[
        // Fewer groups than the previous match: the later ones are reset.
        (
            r"/(a)(b)(c)/.exec('abc'); /(x)/.exec('x'); [RegExp.$1, RegExp.$2, RegExp.$3, RegExp.lastParen].join()",
            "x,,,x",
        ),
        // A new subject after a match on another string.
        (
            r"/b/.exec('abc'); /d/.exec('xdy'); [RegExp.input, RegExp.leftContext, RegExp.rightContext].join()",
            "xdy,x,y",
        ),
        // Values read before the next match are not kept.
        (
            r"/(b)/.exec('ab'); var a = RegExp.lastMatch + RegExp.$1; /(c)d/.exec('cd'); a + RegExp.lastMatch + RegExp.$1",
            "bbcdc",
        ),
        // Invalidated by a subclass, then valid again.
        (
            r"class R extends RegExp {} /a/.exec('a'); new R('b').exec('b'); /(c)/.exec('c'); RegExp.$1 + RegExp.lastMatch",
            "cc",
        ),
        // RegExp.input set by the script, then replaced by a match.
        (r"RegExp.input = 'q'; /z/.exec('z'); RegExp.input", "z"),
        (r"RegExp.input = 'q'; /z/.exec('y'); RegExp.input", "q"),
        // Nine and more groups.
        (
            r"/(1)(2)(3)(4)(5)(6)(7)(8)(9)(0)/.exec('1234567890'); RegExp.$9 + RegExp.lastParen",
            "90",
        ),
    ]);
}

#[test]
fn exec_last_index() {
    check(&[
        // lastIndex read from and written to its slot.
        (
            r"var r = /a/g; r.exec('aa'); var a = r.lastIndex; r.exec('aa'); [a, r.lastIndex, r.exec('aa'), r.lastIndex].join()",
            "1,2,,0",
        ),
        (
            r"var r = /b/y; r.lastIndex = 1; [r.exec('ab').index, r.lastIndex].join()",
            "1,2",
        ),
        // lastIndex an object: valueOf runs once and may change the RegExp.
        (
            r"var r = /a/g, n = 0; r.lastIndex = { valueOf() { n++; return 1; } }; [r.exec('aa').index, r.lastIndex, n].join()",
            "1,2,1",
        ),
        (
            r"var r = /a/g; r.lastIndex = { valueOf() { Object.defineProperty(r, 'lastIndex', { writable: false }); return 0; } }; try { r.exec('a'); 'no' } catch (e) { e.name }",
            "TypeError",
        ),
        // A non-writable lastIndex: exec on a global RegExp throws, after matching.
        (
            r"var r = /a/g; Object.defineProperty(r, 'lastIndex', { value: 0, writable: false }); try { r.exec('a'); 'no' } catch (e) { e.name + r.lastIndex }",
            "TypeError0",
        ),
        (
            r"var r = /a/; Object.defineProperty(r, 'lastIndex', { value: 5, writable: false }); r.exec('a').index + ''",
            "0",
        ),
        // An own property besides lastIndex (other shape): same results.
        (
            r"var r = /a/g; r.x = 1; r.exec('ba'); r.lastIndex + ''",
            "2",
        ),
    ]);
}

#[test]
fn construction() {
    check(&[
        (
            r"var r = new RegExp('a', 'g'); r.lastIndex = 5; r.compile('b'); [new RegExp('a', 'g').lastIndex, r.lastIndex].join()",
            "0,0",
        ),
        (
            r"class R extends RegExp {} var r = new R('a', 'y'); [r.lastIndex, r.exec('a').index].join()",
            "0,0",
        ),
        // Bad flags throw every time (only valid patterns are cached).
        (
            r"var n = 0; for (var i = 0; i < 2; i++) { new RegExp('a', 'g'); try { new RegExp('a', 'gg'); } catch (e) { n++; } } n + ''",
            "2",
        ),
        (
            r"var r = /a/g; Object.defineProperty(r, 'lastIndex', { writable: false }); try { r.compile('b'); 'no' } catch (e) { e.name }",
            "TypeError",
        ),
    ]);
}

#[test]
fn match_search_split_results() {
    check(&[
        (r"'a1b22c333'.match(/\d+/g).join()", "1,22,333"),
        (r"String('abc'.match(/\d/g))", "null"),
        (r"'abc'.match(/x*/g).length + ''", "4"),
        (r"JSON.stringify('a1b22'.match(/\d(\d)?/))", r#"["1",null]"#),
        (r"['abcd'.search(/c/), 'abcd'.search(/z/)].join()", "2,-1"),
        (
            r"JSON.stringify('a,b,,c'.split(/,/))",
            r#"["a","b","","c"]"#,
        ),
        (
            r"JSON.stringify('a1b2c'.split(/(\d)/))",
            r#"["a","1","b","2","c"]"#,
        ),
        (r"JSON.stringify('a1b2c'.split(/(\d)/, 2))", r#"["a","1"]"#),
        (
            r"JSON.stringify('a1b2c'.split(/(\d)/, 3))",
            r#"["a","1","b"]"#,
        ),
        (
            r"JSON.stringify('a1b2c'.split(/(x)?\d/))",
            r#"["a",null,"b",null,"c"]"#,
        ),
        (r"JSON.stringify('abc'.split(/(?:)/))", r#"["a","b","c"]"#),
        (
            r"JSON.stringify([''.split(/x/), ''.split(/(?:)/)])",
            r#"[[""],[]]"#,
        ),
        (r"'😀😁'.split(/(?:)/u).length + ''", "2"),
        (r"'😀'.split(/(?:)/).length + ''", "2"),
        (r"JSON.stringify('ab\ncd'.split(/^/m))", r#"["ab\n","cd"]"#),
        (r"JSON.stringify('aXa'.split(/^a/))", r#"["","Xa"]"#),
        (
            r"JSON.stringify('abab'.split(/(?<=a)/))",
            r#"["a","ba","b"]"#,
        ),
        (r"JSON.stringify('a,b,'.split(/,/))", r#"["a","b",""]"#),
        (r"JSON.stringify('a,b'.split(/,/, -1))", r#"["a","b"]"#),
        (r"JSON.stringify('a,b'.split(/,/, 0))", "[]"),
        (
            r"JSON.stringify('A<B>bold</B>and'.split(/<(\/)?([^<>]+)>/))",
            r#"["A",null,"B","bold","/","B","and"]"#,
        ),
    ]);
}

#[test]
fn modified_regexps_take_the_generic_paths() {
    check(&[
        // RegExp.prototype.exec replaced: every method goes through it.
        (
            r"var e = RegExp.prototype.exec, n = 0;
              RegExp.prototype.exec = function (s) { n++; return e.call(this, s); };
              var x = ['a-b'.replace(/-/g, '+'), 'a-b'.split(/-/).join(), /b/.test('b'),
                       'ab'.match(/b/g).join(), 'ab'.search(/b/), 'ab'.match(/b/)[0]];
              RegExp.prototype.exec = e; x.join() + ':' + n",
            "a+b,a,b,true,b,1,b:10",
        ),
        // An own exec.
        (
            r"var r = /a/g, n = 0; r.exec = function () { n++; return null; };
              'aaa'.replace(r, 'b') + r.test('a') + n",
            "aaafalse2",
        ),
        // lastIndex with valueOf: converted once, at the spec's step.
        (
            r"var r = /a/y, n = 0; r.lastIndex = { valueOf() { n++; return 1; } };
              r.test('ba') + ',' + n + ',' + r.lastIndex",
            "true,1,2",
        ),
        (
            r"var r = /a/, n = 0; r.lastIndex = { valueOf() { n++; return 1; } };
              'ba'.replace(r, 'x') + n",
            "bx1",
        ),
        // A read-only lastIndex makes a global replace throw.
        (
            r"var r = /a/g; Object.defineProperty(r, 'lastIndex', { writable: false, value: 0 });
              try { 'aa'.replace(r, 'b'); 'no' } catch (e) { e.name }",
            "TypeError",
        ),
        // The flags getter, called by replace, split and match.
        (
            r"var d = Object.getOwnPropertyDescriptor(RegExp.prototype, 'flags'), n = 0;
              Object.defineProperty(RegExp.prototype, 'flags', { get() { n++; return d.get.call(this); }, configurable: true });
              var x = ['aa'.replace(/a/g, 'b'), 'a,b'.split(/,/).join(), 'aa'.match(/a/g).join()];
              Object.defineProperty(RegExp.prototype, 'flags', d); x.join() + ':' + n",
            "bb,a,b,a,a:3",
        ),
        // A flag getter the flags getter reads.
        (
            r"var d = Object.getOwnPropertyDescriptor(RegExp.prototype, 'global'), n = 0;
              Object.defineProperty(RegExp.prototype, 'global', { get() { n++; return false; }, configurable: true });
              var x = 'aa'.replace(/a/g, 'b'); Object.defineProperty(RegExp.prototype, 'global', d); x + n",
            "ba1",
        ),
        // @@species: split constructs the splitter through it.
        (
            r"var n = 0, d = Object.getOwnPropertyDescriptor(RegExp, Symbol.species);
              Object.defineProperty(RegExp, Symbol.species, { get() { n++; return RegExp; }, configurable: true });
              var x = 'a,b'.split(/,/); Object.defineProperty(RegExp, Symbol.species, d); x.join() + n",
            "a,b1",
        ),
        (
            r"var r = /,/, n = 0; r.constructor = function (src, f) { n++; return new RegExp(src, f); };
              r.constructor[Symbol.species] = r.constructor; 'a,b'.split(r).join() + n",
            "a,b1",
        ),
        // A limit with valueOf: converted after the splitter is created.
        (
            r"var n = 0; 'a,b,c'.split(/,/, { valueOf() { n++; return 2; } }).join() + n",
            "a,b1",
        ),
        (
            r"var o = RegExp.prototype[Symbol.replace];
              RegExp.prototype[Symbol.replace] = function () { return 'patched'; };
              var x = 'a'.replace(/a/, 'b'); RegExp.prototype[Symbol.replace] = o; x + 'a'.replace(/a/, 'b')",
            "patchedb",
        ),
        (
            r"class R extends RegExp { exec(s) { R.n = (R.n | 0) + 1; return super.exec(s); } }
              'a-b-c'.replace(new R('-', 'g'), '+') + R.n",
            "a+b+c3",
        ),
        // The replacer runs after all the matches.
        (
            r"var r = /a/g, calls = 0;
              var x = 'aaa'.replace(r, function () { calls++; r.lastIndex = 0; RegExp.prototype.exec = null; return 'b'; });
              x + calls",
            "bbb3",
        ),
    ]);
}

#[test]
fn exec_results() {
    check(&[
        (
            r"var m = /(a)(b)?/.exec('xab'); JSON.stringify([m, m.index, m.input, m.groups, Object.keys(m)])",
            r#"[["ab","a","b"],1,"xab",null,["0","1","2","index","input","groups"]]"#,
        ),
        (
            r"var m = /(?<x>a)/d.exec('ba'); JSON.stringify([m.groups.x, m.indices, m.indices.groups.x, Object.keys(m)])",
            r#"["a",[[1,2],[1,2]],[1,2],["0","1","index","input","groups","indices"]]"#,
        ),
    ]);
}
