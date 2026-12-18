//! RegExp objects ([§22.2](https://tc39.es/ecma262/#sec-regexp-regular-expression-objects)),
//! %RegExpStringIteratorPrototype% ([§22.2.9](https://tc39.es/ecma262/#sec-regexp-string-iterator-objects))
//! and the Annex B `compile` method ([§B.2.4](https://tc39.es/ecma262/#sec-additional-properties-of-the-regexp.prototype-object)).
//!
//! The compiled matcher is an [`oxide_js_regexp::Regex`] wrapped in
//! [`Compiled`] and stored (type-erased) in `RegExpData::matcher`.

use std::rc::Rc;

use oxide_js_regexp::{Flags, Regex};
use oxide_js_vm::guard;
use oxide_js_vm::object::RegExpData;
use oxide_js_vm::shape::{Slot, attrs};
use oxide_js_vm::{
    CallCtx, ErrorType, JsObject, JsResult, JsStr, ObjRef, ObjectKind, PropertyKey, RealmId, Value,
    Vm,
};

use crate::string::{code_point_at_units, make_str};
use crate::util::{make_ctor, species_constructor, to_string_tag};

/// Slots tag: RegExp String Iterator [matcher, string, global, fullUnicode, done].
const REGEXP_STRING_ITER: u32 = 150;
/// Slots tag: legacy RegExp static properties of a realm (Annex B legacy
/// features proposal): [input, lastMatch, lastParen, leftContext,
/// rightContext, $1..$9], then the match data they are computed from
/// (see [`LEGACY_SUBJECT`]); `Value::Empty` = invalidated.
const LEGACY_STATICS: u32 = 151;

/// Slots holding the last match's subject, start and end, then the
/// start/end pairs of `lastParen` and `$1`..`$9` (-1 = no capture). The
/// properties other than `input` are null until read and then sliced from
/// these (copying substrings on every match is costly, and most matches
/// never read them).
const LEGACY_SUBJECT: usize = 14;
/// Number of slots of the legacy statics store.
const LEGACY_SLOTS: usize = LEGACY_SUBJECT + 3 + 2 * 10;

/// Per-exec backtracking budget of the matcher.
const MATCH_BUDGET: u64 = 50_000_000;

/// A compiled pattern plus derived data cached for `exec` (shared by
/// every RegExp object with the same source and flags, see
/// [`PATTERN_CACHE`]).
#[derive(Debug)]
struct Pattern {
    re: Regex,
    /// Group name for each capture index (index 0 unused).
    names: Vec<Option<JsStr>>,
    has_groups: bool,
}

/// The matcher of a RegExp object.
#[derive(Debug)]
struct Compiled {
    pat: Rc<Pattern>,
    /// `[[Realm]]` of the RegExp object (legacy features).
    realm: RealmId,
}

/// Patterns kept by [`PATTERN_CACHE`] (it is emptied when full).
const PATTERN_CACHE_MAX: usize = 512;
/// Patterns longer than this (UTF-16 units) are not cached.
const PATTERN_CACHE_MAX_LEN: usize = 16 * 1024;

thread_local! {
    /// Compiled patterns by (source, flags): pages build the same RegExp
    /// in loops (`new RegExp("(^|\s)" + cls + "(\s|$)")`) or in every
    /// call of a helper; compiling a case-insensitive or Unicode pattern
    /// is far more expensive than a lookup. The matcher is immutable, so
    /// sharing it is unobservable.
    static PATTERN_CACHE: std::cell::RefCell<
        std::collections::HashMap<(JsStr, JsStr), Rc<Pattern>>,
    > = std::cell::RefCell::default();
}

pub(crate) fn init(vm: &mut Vm) {
    let proto = vm.new_object();
    vm.intrinsics_mut().regexp_prototype = proto;
    let c = make_ctor(vm, "RegExp", 2, regexp_ctor, proto);
    vm.intrinsics_mut().regexp = c;
    crate::util::species_getter(vm, c);
    vm.define_method(c, "escape", 1, escape);
    init_legacy(vm, c);

    let exec_fn = vm.define_method(proto, "exec", 1, exec);
    vm.intrinsics_mut()
        .extra
        .insert("RegExp.prototype.exec", exec_fn);
    vm.define_method(proto, "test", 1, test);
    vm.define_method(proto, "toString", 0, to_string);
    vm.define_method(proto, "compile", 2, compile);
    vm.define_getter(
        proto,
        "dotAll",
        |vm, c| flag_getter(vm, c, b's', "dotAll"),
        None,
    );
    vm.define_getter(proto, "flags", flags_getter, None);
    vm.define_getter(
        proto,
        "global",
        |vm, c| flag_getter(vm, c, b'g', "global"),
        None,
    );
    vm.define_getter(
        proto,
        "hasIndices",
        |vm, c| flag_getter(vm, c, b'd', "hasIndices"),
        None,
    );
    vm.define_getter(
        proto,
        "ignoreCase",
        |vm, c| flag_getter(vm, c, b'i', "ignoreCase"),
        None,
    );
    vm.define_getter(
        proto,
        "multiline",
        |vm, c| flag_getter(vm, c, b'm', "multiline"),
        None,
    );
    vm.define_getter(proto, "source", source_getter, None);
    vm.define_getter(
        proto,
        "sticky",
        |vm, c| flag_getter(vm, c, b'y', "sticky"),
        None,
    );
    vm.define_getter(
        proto,
        "unicode",
        |vm, c| flag_getter(vm, c, b'u', "unicode"),
        None,
    );
    vm.define_getter(
        proto,
        "unicodeSets",
        |vm, c| flag_getter(vm, c, b'v', "unicodeSets"),
        None,
    );
    let k = PropertyKey::Symbol(vm.symbols.match_.clone());
    vm.define_method(proto, k, 1, symbol_match);
    let k = PropertyKey::Symbol(vm.symbols.match_all.clone());
    vm.define_method(proto, k, 1, symbol_match_all);
    let k = PropertyKey::Symbol(vm.symbols.replace.clone());
    vm.define_method(proto, k, 2, symbol_replace);
    let k = PropertyKey::Symbol(vm.symbols.search.clone());
    vm.define_method(proto, k, 1, symbol_search);
    let k = PropertyKey::Symbol(vm.symbols.split.clone());
    vm.define_method(proto, k, 2, symbol_split);

    let ip = vm.intrinsics().iterator_prototype;
    let rsip = vm.new_object_with(Some(ip), ObjectKind::Ordinary);
    vm.define_method(rsip, "next", 0, regexp_string_iter_next);
    to_string_tag(vm, rsip, "RegExp String Iterator");
    vm.intrinsics_mut()
        .extra
        .insert("RegExpStringIteratorPrototype", rsip);

    // Guards of the fast paths (see `pristine`).
    let syms = vm.symbols.clone();
    let mut keys: Vec<PropertyKey> = [
        "constructor",
        "exec",
        "flags",
        "dotAll",
        "global",
        "hasIndices",
        "ignoreCase",
        "multiline",
        "sticky",
        "unicode",
        "unicodeSets",
    ]
    .into_iter()
    .map(key)
    .collect();
    keys.extend(
        [
            &syms.match_,
            &syms.match_all,
            &syms.replace,
            &syms.search,
            &syms.split,
        ]
        .map(|s| PropertyKey::Symbol(s.clone())),
    );
    // The shapes of a fresh RegExp object (see `regexp_alloc`) and of a
    // match array (see `builtin_exec`).
    let instance_shape = vm
        .shapes
        .transition_to(0, &key("lastIndex"), attrs::WRITABLE);
    let mut result_shape = 0;
    for k in ["index", "input", "groups"] {
        result_shape = vm.shapes.transition_to(result_shape, &key(k), attrs::WEC);
    }
    vm.guard_install(
        guard::REGEXP_PROTO,
        proto,
        keys,
        vec![instance_shape, result_shape],
    );
    let species = vec![PropertyKey::Symbol(syms.species.clone())];
    vm.guard_install(guard::REGEXP_CTOR, c, species, Vec::new());
}

// ------------------------------------------------------------------ helpers

fn key(s: &str) -> PropertyKey {
    PropertyKey::from_static(s)
}

/// The compiled matcher and flags of a RegExp object, if initialized.
fn regexp_parts(vm: &Vm, o: ObjRef) -> Option<(Rc<dyn std::any::Any>, JsStr)> {
    match &vm.obj_for_kind(o).kind {
        ObjectKind::RegExp(d) => d.matcher.clone().map(|m| (m, d.flags.clone())),
        _ => None,
    }
}

fn has_regexp_slot(vm: &Vm, v: &Value) -> bool {
    matches!(v, Value::Object(o) if matches!(vm.obj_for_kind(*o).kind, ObjectKind::RegExp(_)))
}

fn contains_flag(flags: &JsStr, f: u8) -> bool {
    flags.units().contains(&u16::from(f))
}

fn syntax_error(vm: &mut Vm, msg: &str) -> oxide_js_vm::Throw {
    vm.throw_error(ErrorType::Syntax, msg)
}

/// The `this` object of a RegExp.prototype method, or a TypeError.
fn this_obj(vm: &mut Vm, c: &CallCtx<'_>, method: &str) -> JsResult<ObjRef> {
    match &c.this {
        Value::Object(o) => Ok(*o),
        _ => Err(vm.type_error(&format!(
            "RegExp.prototype.{method} called on incompatible receiver"
        ))),
    }
}

/// IsRegExp ([§7.2.8](https://tc39.es/ecma262/#sec-isregexp)).
pub(crate) fn is_regexp(vm: &mut Vm, v: &Value) -> JsResult<bool> {
    let Value::Object(o) = v else {
        return Ok(false);
    };
    let k = PropertyKey::Symbol(vm.symbols.match_.clone());
    let m = vm.get(*o, &k, v)?;
    if !m.is_undefined() {
        return Ok(m.to_boolean());
    }
    Ok(has_regexp_slot(vm, v))
}

/// RegExpAlloc ([§22.2.3.2](https://tc39.es/ecma262/#sec-regexpalloc)).
fn regexp_alloc(vm: &mut Vm, new_target: ObjRef) -> JsResult<ObjRef> {
    let p = vm.get_prototype_from_constructor(new_target, |i| i.regexp_prototype)?;
    let o = vm.alloc(JsObject::new(
        Some(p),
        ObjectKind::RegExp(Box::new(RegExpData {
            source: JsStr::empty(),
            flags: JsStr::empty(),
            matcher: None,
            legacy: new_target == vm.intrinsics().regexp,
        })),
    ));
    vm.define_value(o, "lastIndex", Value::Undefined, attrs::WRITABLE);
    Ok(o)
}

/// Compiles `pattern` with `flags`, throwing a SyntaxError for early errors.
fn compile_pattern(vm: &mut Vm, pattern: &JsStr, flags: &JsStr) -> JsResult<Compiled> {
    // Only valid patterns and flags are cached.
    let cacheable = pattern.len() <= PATTERN_CACHE_MAX_LEN;
    if cacheable
        && let Some(pat) =
            PATTERN_CACHE.with(|c| c.borrow().get(&(pattern.clone(), flags.clone())).cloned())
    {
        return Ok(Compiled {
            pat,
            realm: vm.realm,
        });
    }
    let fl = match Flags::parse(&flags.to_rust_string()) {
        Ok(f)
            if !flags
                .units()
                .iter()
                .any(|&u| (0xD800..=0xDFFF).contains(&u)) =>
        {
            f
        }
        Ok(_) => return Err(syntax_error(vm, "Invalid regular expression flags")),
        Err(e) => {
            return Err(syntax_error(
                vm,
                &format!("Invalid regular expression flags: {}", e.message),
            ));
        }
    };
    vm.tick(pattern.len() as u64 / 8)?;
    let re = match Regex::new(pattern.units(), fl) {
        Ok(r) => r,
        Err(e) => {
            return Err(syntax_error(
                vm,
                &format!(
                    "Invalid regular expression: /{pattern}/{flags}: {}",
                    e.message
                ),
            ));
        }
    };
    let mut names = vec![None; re.capture_count() + 1];
    let groups = re.group_names();
    let has_groups = !groups.is_empty();
    for (name, idxs) in groups {
        let n = JsStr::from_vec(name);
        for i in idxs {
            if let Some(slot) = names.get_mut(i) {
                *slot = Some(n.clone());
            }
        }
    }
    let pat = Rc::new(Pattern {
        re,
        names,
        has_groups,
    });
    if cacheable {
        PATTERN_CACHE.with(|c| {
            let mut c = c.borrow_mut();
            if c.len() >= PATTERN_CACHE_MAX {
                c.clear();
            }
            c.insert((pattern.clone(), flags.clone()), pat.clone());
        });
    }
    Ok(Compiled {
        pat,
        realm: vm.realm,
    })
}

/// RegExpInitialize ([§22.2.3.3](https://tc39.es/ecma262/#sec-regexpinitialize)).
fn regexp_initialize(vm: &mut Vm, o: ObjRef, pattern: &Value, flags: &Value) -> JsResult<Value> {
    let p = if pattern.is_undefined() {
        JsStr::empty()
    } else {
        vm.to_string(pattern)?
    };
    let f = if flags.is_undefined() {
        JsStr::empty()
    } else {
        vm.to_string(flags)?
    };
    let mut compiled = compile_pattern(vm, &p, &f)?;
    if let Some(r) = regexp_realm(vm, o) {
        compiled.realm = r;
    }
    if let ObjectKind::RegExp(d) = &mut vm.obj_mut(o).kind {
        d.source = p;
        d.flags = f;
        d.matcher = Some(Rc::new(compiled));
    }
    if initial_shape(vm, o) {
        fast_set_last_index(vm, o, Value::Number(0.0));
    } else {
        vm.set_prop(o, "lastIndex", Value::Number(0.0), true)?;
    }
    Ok(Value::Object(o))
}

/// The `[[Realm]]` of an initialized RegExp object.
fn regexp_realm(vm: &Vm, o: ObjRef) -> Option<RealmId> {
    let (m, _) = regexp_parts(vm, o)?;
    m.downcast_ref::<Compiled>().map(|c| c.realm)
}

fn regexp_legacy(vm: &Vm, o: ObjRef) -> bool {
    matches!(&vm.obj_for_kind(o).kind, ObjectKind::RegExp(d) if d.legacy)
}

/// RegExpCreate ([§22.2.3.1](https://tc39.es/ecma262/#sec-regexpcreate)).
pub(crate) fn regexp_create(vm: &mut Vm, pattern: &Value, flags: &Value) -> JsResult<Value> {
    let c = vm.intrinsics().regexp;
    let o = regexp_alloc(vm, c)?;
    regexp_initialize(vm, o, pattern, flags)
}

/// AdvanceStringIndex ([§22.2.7.3](https://tc39.es/ecma262/#sec-advancestringindex)).
fn advance_string_index(s: &JsStr, index: f64, unicode: bool) -> f64 {
    if !unicode || index + 1.0 >= s.len() as f64 {
        return index + 1.0;
    }
    index + code_point_at_units(s.units(), index as usize).1 as f64
}

fn get_length(vm: &mut Vm, o: ObjRef, name: &str) -> JsResult<f64> {
    let v = vm.get(o, &key(name), &Value::Object(o))?;
    vm.to_length(&v)
}

// ------------------------------------------------------------ fast paths
//
// The RegExp algorithms of §22.2.6 look up `exec`, `flags` (whose getter
// reads eight flag getters), `lastIndex`, `constructor` and `@@species`
// and build a full match array per match. For an unmodified RegExp none
// of those lookups can run user code or observe anything, so the fast
// paths below run the matcher directly and build only what the caller
// needs, with exactly the spec's effects on `lastIndex` and on the legacy
// static properties. Every precondition is checked after the steps that
// may run user code (ToString of the arguments) and before the first step
// that would be skipped.

/// The span of a capture (`None`: the group did not participate).
type CapSpan = Option<(usize, usize)>;

/// Capture spans of a match (index 0: the whole match).
type Spans = Vec<CapSpan>;

/// The relevant facts about an unmodified RegExp (see [`pristine`]).
struct Fast {
    pat: Rc<Pattern>,
    realm: RealmId,
    legacy: bool,
    global: bool,
    sticky: bool,
    /// `u` or `v` (AdvanceStringIndex's fullUnicode).
    unicode: bool,
}

/// `rx` as a [`Fast`] if it is an unmodified RegExp: an initialized RegExp
/// object whose only own property is `lastIndex` as created (a writable
/// data property), whose prototype is the current realm's
/// %RegExp.prototype%, which still has its original `exec`, `flags`, flag
/// getters, symbol methods and `constructor` (the realm's property guard).
fn pristine(vm: &mut Vm, rx: ObjRef) -> Option<Fast> {
    let ob = vm.obj(rx);
    let ObjectKind::RegExp(d) = &ob.kind else {
        return None;
    };
    let shape = ob.props.shape()?;
    if ob.proto() != Some(vm.intrinsics().regexp_prototype)
        || vm.guard(guard::REGEXP_PROTO).aux_shapes.first() != Some(&vm.shapes.layout(shape))
    {
        return None;
    }
    let comp = d.matcher.as_ref()?.downcast_ref::<Compiled>()?;
    let f = Fast {
        pat: comp.pat.clone(),
        realm: comp.realm,
        legacy: d.legacy,
        global: contains_flag(&d.flags, b'g'),
        sticky: contains_flag(&d.flags, b'y'),
        unicode: contains_flag(&d.flags, b'u') || contains_flag(&d.flags, b'v'),
    };
    vm.guard_intact(guard::REGEXP_PROTO).then_some(f)
}

/// Whether `rx` has the shape RegExp objects are created with: its only own
/// property is `lastIndex`, a writable data property in slot 0 (reading
/// and writing the slot is then what Get and Set of `lastIndex` do).
fn initial_shape(vm: &Vm, rx: ObjRef) -> bool {
    vm.obj(rx).props.shape().is_some_and(|shape| {
        vm.guard(guard::REGEXP_PROTO).aux_shapes.first() == Some(&vm.shapes.layout(shape))
    })
}

/// `lastIndex` of a pristine RegExp after ToLength, if it is a number
/// (reading and converting it are then unobservable).
fn fast_last_index(vm: &Vm, rx: ObjRef) -> Option<f64> {
    match vm.named_slot_value(rx, 0) {
        Some(Value::Number(n)) => Some(if n.is_nan() {
            0.0
        } else {
            n.trunc().clamp(0.0, 9_007_199_254_740_991.0)
        }),
        _ => None,
    }
}

/// Sets `lastIndex` of a pristine RegExp (a writable data property in
/// slot 0, so Set cannot fail or call anything).
fn fast_set_last_index(vm: &mut Vm, rx: ObjRef, v: Value) {
    vm.set_named_slot_value(rx, 0, &v);
}

/// Runs the matcher from `from` (sticky: only at `from`); the capture
/// spans of the match.
fn run_matcher(
    vm: &mut Vm,
    pat: &Pattern,
    s: &[u16],
    from: usize,
    sticky: bool,
) -> JsResult<Option<Spans>> {
    let mut budget = MATCH_BUDGET;
    let res = if sticky {
        pat.re.match_at(s, from, &mut budget)
    } else {
        pat.re.find_from(s, from, &mut budget)
    };
    vm.tick((MATCH_BUDGET - budget) / 32)?;
    match res {
        Ok(Some(c)) if c.first().copied().flatten().is_some() => Ok(Some(c)),
        Ok(_) => Ok(None),
        Err(_) => Err(vm.range_error("Maximum regular expression backtracking steps exceeded")),
    }
}

/// RegExpBuiltinExec on a pristine RegExp whose `lastIndex` is a number,
/// without building the match array or updating the legacy static
/// properties (callers do it for the last successful match, see
/// [`fast_legacy`]): the capture spans of the match.
fn fast_exec(vm: &mut Vm, rx: ObjRef, f: &Fast, s: &JsStr) -> JsResult<Option<Spans>> {
    let g_or_y = f.global || f.sticky;
    let last_index = if g_or_y {
        fast_last_index(vm, rx).unwrap_or(0.0)
    } else {
        0.0
    };
    if last_index > s.len() as f64 {
        if g_or_y {
            fast_set_last_index(vm, rx, Value::Number(0.0));
        }
        return Ok(None);
    }
    let caps = run_matcher(vm, &f.pat, s.units(), last_index as usize, f.sticky)?;
    if g_or_y {
        let end = caps
            .as_ref()
            .and_then(|c| c.first().copied().flatten())
            .map_or(0, |(_, e)| e);
        fast_set_last_index(vm, rx, Value::Number(end as f64));
    }
    Ok(caps)
}

/// The legacy static properties after a successful match of a pristine
/// RegExp (what RegExpBuiltinExec does on each success).
fn fast_legacy(vm: &mut Vm, f: &Fast, s: &JsStr, caps: &[CapSpan]) {
    if f.realm == vm.realm {
        update_legacy(vm, f.legacy.then_some((s, caps)));
    }
}

/// The substring of `s` for capture span `c`, or undefined.
fn capture_value(s: &JsStr, c: CapSpan) -> Value {
    match c {
        Some((a, b)) => Value::String(s.slice(a, b)),
        None => Value::Undefined,
    }
}

/// The groups object of a match (a fresh null-prototype object), or
/// undefined for patterns without named groups.
fn groups_object(vm: &mut Vm, pat: &Pattern, s: &JsStr, caps: &[CapSpan]) -> Value {
    if !pat.has_groups {
        return Value::Undefined;
    }
    let values: Vec<Value> = caps.iter().map(|c| capture_value(s, *c)).collect();
    let g = vm.new_object_with(None, ObjectKind::Ordinary);
    fill_groups(vm, g, &pat.names, &values);
    Value::Object(g)
}

/// Appends GetSubstitution(matched, s, position, captures, undefined,
/// template) for a match given by its capture spans (`$<` is literal when
/// there are no named groups).
fn append_substitution(out: &mut Vec<u16>, tpl: &[u16], s: &[u16], caps: &[CapSpan]) {
    let (start, end) = caps[0].unwrap_or((0, 0));
    let m = caps.len() - 1;
    let digit = |c: u16| (u16::from(b'0')..=u16::from(b'9')).contains(&c);
    let mut i = 0;
    while i < tpl.len() {
        let ch = tpl[i];
        if ch != u16::from(b'$') || i + 1 >= tpl.len() {
            out.push(ch);
            i += 1;
            continue;
        }
        match tpl[i + 1] {
            0x24 => {
                out.push(ch);
                i += 2;
            }
            0x60 => {
                out.extend_from_slice(&s[..start]);
                i += 2;
            }
            0x26 => {
                out.extend_from_slice(&s[start..end]);
                i += 2;
            }
            0x27 => {
                out.extend_from_slice(&s[end.min(s.len())..]);
                i += 2;
            }
            c if digit(c) => {
                let two = tpl.get(i + 2).is_some_and(|&d| digit(d));
                let d1 = usize::from(c - u16::from(b'0'));
                let (mut index, mut count) = if two {
                    (d1 * 10 + usize::from(tpl[i + 2] - u16::from(b'0')), 2)
                } else {
                    (d1, 1)
                };
                if index > m && count == 2 {
                    index = d1;
                    count = 1;
                }
                if (1..=m).contains(&index) {
                    if let Some((a, b)) = caps[index] {
                        out.extend_from_slice(&s[a..b]);
                    }
                } else {
                    out.extend_from_slice(&tpl[i..i + 1 + count]);
                }
                i += 1 + count;
            }
            0x3C => {
                out.extend_from_slice(&tpl[i..i + 2]);
                i += 2;
            }
            _ => {
                out.push(ch);
                i += 1;
            }
        }
    }
}

/// RegExp.prototype [ @@replace ] for a pristine RegExp from step 7 (the
/// string and a string replacement are converted; a functional
/// replacement is passed as is). `rx`'s `lastIndex` must be a number
/// unless the RegExp is global.
fn fast_replace(
    vm: &mut Vm,
    rx: ObjRef,
    f: &Fast,
    s: &JsStr,
    replace_value: &Value,
) -> JsResult<Value> {
    let units = s.units();
    if f.global {
        fast_set_last_index(vm, rx, Value::Number(0.0));
    }
    // Step 11: all the matches first (a replacer function runs after them).
    let mut matches: Vec<Spans> = Vec::new();
    while let Some(caps) = fast_exec(vm, rx, f, s)? {
        let (start, end) = caps[0].unwrap_or((0, 0));
        matches.push(caps);
        if !f.global {
            break;
        }
        if start == end {
            let next = advance_string_index(s, end as f64, f.unicode);
            fast_set_last_index(vm, rx, Value::Number(next));
        }
        vm.tick(1)?;
    }
    let Some(last) = matches.last() else {
        return Ok(Value::String(s.clone()));
    };
    let last = last.clone();
    fast_legacy(vm, f, s, &last);
    let template = match replace_value {
        Value::String(t) => Some(t.clone()),
        _ => None,
    };
    let dollar = template
        .as_ref()
        .is_some_and(|t| t.units().contains(&u16::from(b'$')));
    let named_template = dollar
        && f.pat.has_groups
        && template.as_ref().is_some_and(|t| {
            t.units()
                .windows(2)
                .any(|w| w == [u16::from(b'$'), u16::from(b'<')])
        });
    let mut acc: Vec<u16> = Vec::with_capacity(units.len());
    let mut next_pos = 0usize;
    for caps in &matches {
        let (position, end) = caps[0].unwrap_or((0, 0));
        let start_len = acc.len();
        acc.extend_from_slice(&units[next_pos.min(position)..position]);
        match &template {
            Some(t) if !dollar => acc.extend_from_slice(t.units()),
            Some(t) if !named_template => append_substitution(&mut acc, t.units(), units, caps),
            Some(t) => {
                let captures: Vec<Value> = caps[1..].iter().map(|c| capture_value(s, *c)).collect();
                let named = groups_object(vm, &f.pat, s, caps);
                vm.root(&named);
                let r = crate::string::get_substitution(
                    vm,
                    &units[position..end],
                    units,
                    position,
                    &captures,
                    &named,
                    t.units(),
                )?;
                acc.extend_from_slice(&r);
            }
            None => {
                let mut args = Vec::with_capacity(caps.len() + 3);
                args.push(Value::String(s.slice(position, end)));
                args.extend(caps[1..].iter().map(|c| capture_value(s, *c)));
                args.push(Value::Number(position as f64));
                args.push(Value::String(s.clone()));
                let named = groups_object(vm, &f.pat, s, caps);
                if !named.is_undefined() {
                    args.push(named);
                }
                let v = vm.call(replace_value, Value::Undefined, &args)?;
                let r = vm.to_string(&v)?;
                acc.extend_from_slice(r.units());
            }
        }
        if position < next_pos {
            // Not reachable for the built-in matcher (matches come in
            // order); kept for parity with step 15.m.
            acc.truncate(start_len);
            continue;
        }
        if acc.len() > oxide_js_vm::MAX_STRING_LEN {
            return Err(crate::string::length_error(vm));
        }
        next_pos = end;
    }
    if next_pos < units.len() {
        acc.extend_from_slice(&units[next_pos..]);
    }
    make_str(vm, acc)
}

/// RegExp.prototype [ @@split ] for a pristine RegExp with the original
/// @@species, from step 6 with `lim` already converted (only a primitive
/// limit is converted early: it cannot run code, so converting it before
/// constructing the splitter is unobservable). The splitter would be a
/// sticky copy of `rx` created by %RegExp%: its only uses are running the
/// same matcher at each position and updating the legacy statics.
fn fast_split(vm: &mut Vm, f: &Fast, s: &JsStr, lim: usize) -> JsResult<Value> {
    let mut out: Vec<Value> = Vec::new();
    if lim == 0 {
        return Ok(Value::Object(vm.new_array(out)));
    }
    let units = s.units();
    let size = units.len();
    let splitter = Fast {
        pat: f.pat.clone(),
        realm: vm.realm,
        legacy: true,
        global: f.global,
        sticky: true,
        unicode: f.unicode,
    };
    if size == 0 {
        match run_matcher(vm, &f.pat, units, 0, true)? {
            Some(caps) => fast_legacy(vm, &splitter, s, &caps),
            None => out.push(Value::String(s.clone())),
        }
        return Ok(Value::Object(vm.new_array(out)));
    }
    let mut last: Option<Spans> = None;
    let mut p = 0usize;
    let mut q = p;
    let full = loop {
        if q >= size {
            break false;
        }
        // The spec tries a sticky match at q, then at the following
        // positions; without Unicode mode a forward scan finds the same
        // first match (positions advance one code unit at a time).
        let caps = if f.unicode {
            run_matcher(vm, &f.pat, units, q, true)?
        } else {
            match run_matcher(vm, &f.pat, units, q, false)? {
                Some(c) => {
                    let start = c[0].map_or(0, |(a, _)| a);
                    if start >= size {
                        break false;
                    }
                    q = start;
                    Some(c)
                }
                None => break false,
            }
        };
        let Some(caps) = caps else {
            q = advance_string_index(s, q as f64, f.unicode) as usize;
            continue;
        };
        let e = caps[0].map_or(0, |(_, b)| b).min(size);
        if e == p {
            last = Some(caps);
            q = advance_string_index(s, q as f64, f.unicode) as usize;
            continue;
        }
        out.push(Value::String(s.slice(p, q)));
        if out.len() == lim {
            last = Some(caps);
            break true;
        }
        p = e;
        let mut reached = false;
        for c in &caps[1..] {
            out.push(capture_value(s, *c));
            if out.len() == lim {
                reached = true;
                break;
            }
        }
        last = Some(caps);
        if reached {
            break true;
        }
        vm.tick(1)?;
        q = p;
    };
    if let Some(caps) = &last {
        fast_legacy(vm, &splitter, s, caps);
    }
    if !full {
        out.push(Value::String(s.slice(p, size)));
    }
    Ok(Value::Object(vm.new_array(out)))
}

// ------------------------------------------------------------ constructor

/// RegExp ( pattern, flags ) ([§22.2.4.1](https://tc39.es/ecma262/#sec-regexp-pattern-flags)).
fn regexp_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let (pattern, flags) = (c.arg(0), c.arg(1));
    let pattern_is_regexp = is_regexp(vm, &pattern)?;
    let new_target = match c.new_target {
        Some(nt) => nt,
        None => {
            let nt = c.callee;
            if pattern_is_regexp && flags.is_undefined() {
                let pc = vm.get_v(&pattern, &key("constructor"))?;
                if matches!(pc, Value::Object(p) if p == nt) {
                    return Ok(pattern);
                }
            }
            nt
        }
    };
    let (p, f) = if let Value::Object(po) = &pattern
        && has_regexp_slot(vm, &pattern)
    {
        let (src, fl) = match &vm.obj_for_kind(*po).kind {
            ObjectKind::RegExp(d) => (d.source.clone(), d.flags.clone()),
            _ => (JsStr::empty(), JsStr::empty()),
        };
        (
            Value::String(src),
            if flags.is_undefined() {
                Value::String(fl)
            } else {
                flags
            },
        )
    } else if pattern_is_regexp {
        let src = vm.get_v(&pattern, &key("source"))?;
        vm.root(&src);
        let fl = if flags.is_undefined() {
            vm.get_v(&pattern, &key("flags"))?
        } else {
            flags
        };
        vm.root(&fl);
        (src, fl)
    } else {
        (pattern, flags)
    };
    let o = regexp_alloc(vm, new_target)?;
    regexp_initialize(vm, o, &p, &f)
}

/// RegExp.escape ( S ) (ES2025, [§22.2.5.1](https://tc39.es/ecma262/#sec-regexp.escape)).
fn escape(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::String(s) = c.arg(0) else {
        return Err(vm.type_error("RegExp.escape requires a string argument"));
    };
    let u = s.units();
    let mut out: Vec<u16> = Vec::with_capacity(u.len() * 2);
    let push_str = |out: &mut Vec<u16>, t: &str| out.extend(t.encode_utf16());
    let mut i = 0;
    while i < u.len() {
        let (cp, n, lone) = code_point_at_units(u, i);
        let is_alnum = cp < 0x80 && (cp as u8).is_ascii_alphanumeric();
        if out.is_empty() && is_alnum {
            push_str(&mut out, &format!("\\x{cp:02x}"));
        } else if cp < 0x80 && b"^$\\.*+?()[]{}|/".contains(&(cp as u8)) {
            out.push(u16::from(b'\\'));
            out.push(cp as u16);
        } else if (9..=13).contains(&cp) {
            out.push(u16::from(b'\\'));
            out.push(u16::from(b"tnvfr"[(cp - 9) as usize]));
        } else if (cp < 0x80 && b",-=<>#&!%:;@~'`\"".contains(&(cp as u8)))
            || (cp <= 0xFFFF && oxide_js_vm::conv::is_js_whitespace(cp as u16))
            || lone
        {
            if cp <= 0xFF {
                push_str(&mut out, &format!("\\x{cp:02x}"));
            } else {
                push_str(&mut out, &format!("\\u{cp:04x}"));
            }
        } else {
            out.extend_from_slice(&u[i..i + n]);
        }
        i += n;
    }
    make_str(vm, out)
}

// ---------------------------------------------------------------- exec

/// RegExpBuiltinExec ([§22.2.7.2](https://tc39.es/ecma262/#sec-regexpbuiltinexec)).
fn builtin_exec(vm: &mut Vm, r: ObjRef, s: &JsStr) -> JsResult<Value> {
    let Some((m, flags)) = regexp_parts(vm, r) else {
        return Err(vm.type_error("RegExp.prototype.exec called on an uninitialized RegExp"));
    };
    let Some(comp) = m.downcast_ref::<Compiled>() else {
        return Err(vm.type_error("RegExp.prototype.exec called on incompatible receiver"));
    };
    let length = s.len();
    // `lastIndex` in its slot when the object has its initial shape.
    let plain = initial_shape(vm, r);
    let li = match plain.then(|| vm.named_slot_value(r, 0)).flatten() {
        Some(v) => v,
        None => vm.get(r, &key("lastIndex"), &Value::Object(r))?,
    };
    let mut last_index = vm.to_length(&li)?;
    // ToLength may have run user code that changed the object.
    let plain = plain && initial_shape(vm, r);
    let set_last_index = |vm: &mut Vm, v: f64| -> JsResult<()> {
        if plain {
            fast_set_last_index(vm, r, Value::Number(v));
            Ok(())
        } else {
            vm.set_prop(r, "lastIndex", Value::Number(v), true)
        }
    };
    let global = contains_flag(&flags, b'g');
    let sticky = contains_flag(&flags, b'y');
    let has_indices = contains_flag(&flags, b'd');
    if !global && !sticky {
        last_index = 0.0;
    }
    if last_index > length as f64 {
        if global || sticky {
            set_last_index(vm, 0.0)?;
        }
        return Ok(Value::Null);
    }
    let mut budget = MATCH_BUDGET;
    let res = if sticky {
        comp.pat
            .re
            .match_at(s.units(), last_index as usize, &mut budget)
    } else {
        comp.pat
            .re
            .find_from(s.units(), last_index as usize, &mut budget)
    };
    vm.tick((MATCH_BUDGET - budget) / 32)?;
    let caps = match res {
        Ok(Some(c)) => c,
        Ok(None) => {
            if global || sticky {
                set_last_index(vm, 0.0)?;
            }
            return Ok(Value::Null);
        }
        Err(_) => {
            return Err(vm.range_error("Maximum regular expression backtracking steps exceeded"));
        }
    };
    let Some(Some((start, end))) = caps.first().copied() else {
        return Ok(Value::Null);
    };
    if global || sticky {
        set_last_index(vm, end as f64)?;
    }
    let n = comp.pat.re.capture_count();
    let mut values = Vec::with_capacity(n + 1);
    values.push(Value::String(s.slice(start, end)));
    for i in 1..=n {
        values.push(match caps.get(i).copied().flatten() {
            Some((a, b)) => Value::String(s.slice(a, b)),
            None => Value::Undefined,
        });
    }
    if comp.realm == vm.realm {
        update_legacy(vm, regexp_legacy(vm, r).then_some((s, &caps[..])));
    }
    let groups = if comp.pat.has_groups {
        let g = vm.new_object_with(None, ObjectKind::Ordinary);
        fill_groups(vm, g, &comp.pat.names, &values);
        Value::Object(g)
    } else {
        Value::Undefined
    };
    // The array with `index`, `input` and `groups` (steps 20-22, 34): built
    // with the shape those definitions give, recorded by `init`.
    let shape = vm.guard(guard::REGEXP_PROTO).aux_shapes.get(1).copied();
    let a = match shape {
        Some(shape) => {
            let len = values.len() as u32;
            let mut o = JsObject::new(
                Some(vm.intrinsics().array_prototype),
                ObjectKind::Array {
                    length: len,
                    length_writable: true,
                },
            );
            o.props = vm.props_from_shape(
                shape,
                vec![
                    Slot::Data(Value::Number(start as f64)),
                    Slot::Data(Value::String(s.clone())),
                    Slot::Data(groups),
                ],
            );
            o.props.elements = vm.dense_elements(values);
            vm.alloc(o)
        }
        None => {
            let a = vm.new_array(values);
            vm.define_value(a, "index", Value::Number(start as f64), attrs::WEC);
            vm.define_value(a, "input", Value::String(s.clone()), attrs::WEC);
            vm.define_value(a, "groups", groups, attrs::WEC);
            a
        }
    };
    if has_indices {
        let mut pairs = Vec::with_capacity(n + 1);
        for i in 0..=n {
            pairs.push(match caps.get(i).copied().flatten() {
                Some((x, y)) => Value::Object(
                    vm.new_array(vec![Value::Number(x as f64), Value::Number(y as f64)]),
                ),
                None => Value::Undefined,
            });
        }
        let ind = vm.new_array(pairs.clone());
        let igroups = if comp.pat.has_groups {
            let g = vm.new_object_with(None, ObjectKind::Ordinary);
            fill_groups(vm, g, &comp.pat.names, &pairs);
            Value::Object(g)
        } else {
            Value::Undefined
        };
        vm.define_value(ind, "groups", igroups, attrs::WEC);
        vm.define_value(a, "indices", Value::Object(ind), attrs::WEC);
    }
    Ok(Value::Object(a))
}

/// Defines the named-group properties of `g` (a fresh null-prototype
/// object) from per-capture `values`. With duplicate named groups only the
/// participating group sets the value; the property is created at the first
/// occurrence of the name (§22.2.7.2 step 34).
fn fill_groups(vm: &mut Vm, g: ObjRef, names: &[Option<JsStr>], values: &[Value]) {
    let mut set: Vec<&JsStr> = Vec::new();
    for (i, name) in names.iter().enumerate().skip(1) {
        let Some(name) = name else { continue };
        let v = values.get(i).cloned().unwrap_or_default();
        let seen = set.contains(&name);
        if !seen || !v.is_undefined() {
            vm.define_value(
                g,
                PropertyKey::from_str_value(name.clone()),
                v.clone(),
                attrs::WEC,
            );
        }
        if !v.is_undefined() || !seen {
            set.push(name);
        }
    }
}

/// RegExpExec ([§22.2.7.1](https://tc39.es/ecma262/#sec-regexpexec)).
fn regexp_exec(vm: &mut Vm, r: ObjRef, s: &JsStr) -> JsResult<Value> {
    let ex = vm.get(r, &key("exec"), &Value::Object(r))?;
    let builtin = vm.intrinsic("RegExp.prototype.exec");
    if let Value::Object(f) = ex
        && Some(f) == builtin
        && has_regexp_slot(vm, &Value::Object(r))
    {
        return builtin_exec(vm, r, s);
    }
    if vm.is_callable(&ex) {
        let res = vm.call(&ex, Value::Object(r), &[Value::String(s.clone())])?;
        if !matches!(res, Value::Object(_) | Value::Null) {
            return Err(
                vm.type_error("RegExp exec method returned something other than an Object or null")
            );
        }
        return Ok(res);
    }
    if !has_regexp_slot(vm, &Value::Object(r)) {
        return Err(vm.type_error("RegExp.prototype.exec called on incompatible receiver"));
    }
    builtin_exec(vm, r, s)
}

/// RegExp.prototype.exec ([§22.2.6.2](https://tc39.es/ecma262/#sec-regexp.prototype.exec)).
fn exec(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let r = match &c.this {
        Value::Object(o) if has_regexp_slot(vm, &c.this) => *o,
        _ => return Err(vm.type_error("RegExp.prototype.exec called on incompatible receiver")),
    };
    let s = vm.to_string(&c.arg(0))?;
    builtin_exec(vm, r, &s)
}

/// RegExp.prototype.test ([§22.2.6.16](https://tc39.es/ecma262/#sec-regexp.prototype.test)).
fn test(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let r = this_obj(vm, c, "test")?;
    let s = vm.to_string(&c.arg(0))?;
    if let Some(f) = pristine(vm, r)
        && fast_last_index(vm, r).is_some()
    {
        let caps = fast_exec(vm, r, &f, &s)?;
        if let Some(caps) = &caps {
            fast_legacy(vm, &f, &s, caps);
        }
        return Ok(Value::Bool(caps.is_some()));
    }
    let m = regexp_exec(vm, r, &s)?;
    Ok(Value::Bool(!matches!(m, Value::Null)))
}

/// RegExp.prototype.toString ([§22.2.6.17](https://tc39.es/ecma262/#sec-regexp.prototype.tostring)).
fn to_string(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let r = this_obj(vm, c, "toString")?;
    let src = vm.get(r, &key("source"), &Value::Object(r))?;
    let src = vm.to_string(&src)?;
    let fl = vm.get(r, &key("flags"), &Value::Object(r))?;
    let fl = vm.to_string(&fl)?;
    let mut out = Vec::with_capacity(src.len() + fl.len() + 2);
    out.push(u16::from(b'/'));
    out.extend_from_slice(src.units());
    out.push(u16::from(b'/'));
    out.extend_from_slice(fl.units());
    make_str(vm, out)
}

/// RegExp.prototype.compile ([§B.2.4.1](https://tc39.es/ecma262/#sec-regexp.prototype.compile)).
fn compile(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = match &c.this {
        Value::Object(o) if has_regexp_slot(vm, &c.this) => *o,
        _ => return Err(vm.type_error("RegExp.prototype.compile called on incompatible receiver")),
    };
    if regexp_realm(vm, o).is_some_and(|r| r != vm.realm) || !regexp_legacy(vm, o) {
        return Err(
            vm.type_error("RegExp.prototype.compile called on a RegExp without legacy features")
        );
    }
    let (pattern, flags) = (c.arg(0), c.arg(1));
    let (p, f) = if let Value::Object(po) = &pattern
        && has_regexp_slot(vm, &pattern)
    {
        if !flags.is_undefined() {
            return Err(
                vm.type_error("Cannot supply flags when constructing one RegExp from another")
            );
        }
        match &vm.obj_for_kind(*po).kind {
            ObjectKind::RegExp(d) => (
                Value::String(d.source.clone()),
                Value::String(d.flags.clone()),
            ),
            _ => (Value::Undefined, Value::Undefined),
        }
    } else {
        (pattern, flags)
    };
    regexp_initialize(vm, o, &p, &f)
}

// ------------------------------------------------------- legacy statics

/// (name, alias, slot, has setter) of the legacy static accessors.
const LEGACY_NAMES: [(&str, &str, usize, bool); 5] = [
    ("input", "$_", 0, true),
    ("lastMatch", "$&", 1, false),
    ("lastParen", "$+", 2, false),
    ("leftContext", "$`", 3, false),
    ("rightContext", "$'", 4, false),
];

/// Installs the legacy static accessors on %RegExp% `c`.
fn init_legacy(vm: &mut Vm, c: ObjRef) {
    let store = vm.new_object_with(
        None,
        ObjectKind::Slots(
            LEGACY_STATICS,
            vec![Value::String(JsStr::empty()); LEGACY_SUBJECT].into(),
        ),
    );
    vm.intrinsics_mut()
        .extra
        .insert("RegExpLegacyStatics", store);
    let mut props: Vec<(String, usize, bool)> = Vec::new();
    for (name, alias, idx, settable) in LEGACY_NAMES {
        props.push((name.to_string(), idx, settable));
        props.push((alias.to_string(), idx, settable));
    }
    for i in 1..=9 {
        props.push((format!("${i}"), 4 + i, false));
    }
    for (name, idx, settable) in props {
        let g = vm.new_native_closure(legacy_get, vec![Value::Number(idx as f64)], 0);
        vm.define_value(
            g,
            "name",
            Value::String(JsStr::from(format!("get {name}"))),
            attrs::CONFIGURABLE,
        );
        let s = if settable {
            let s = vm.new_native_closure(legacy_set, vec![Value::Number(idx as f64)], 1);
            vm.define_value(
                s,
                "name",
                Value::String(JsStr::from(format!("set {name}"))),
                attrs::CONFIGURABLE,
            );
            Some(s)
        } else {
            None
        };
        vm.define_accessor(
            c,
            JsStr::from(name.as_str()),
            Some(g),
            s,
            attrs::CONFIGURABLE,
        );
    }
}

fn legacy_slot_index(vm: &Vm, c: &CallCtx<'_>) -> usize {
    match vm.native_slots(c.callee).first() {
        Some(Value::Number(n)) => *n as usize,
        _ => 0,
    }
}

/// UpdateLegacyRegExpStaticProperties (`Some`: subject and capture
/// spans of the match, index 0 the whole match) /
/// InvalidateLegacyRegExpStaticProperties (`None`).
fn update_legacy(vm: &mut Vm, m: Option<(&JsStr, &[CapSpan])>) {
    let Some(store) = vm.intrinsic("RegExpLegacyStatics") else {
        return;
    };
    let ObjectKind::Slots(_, sl) = &mut vm.obj_mut(store).kind else {
        return;
    };
    let Some((s, caps)) = m else {
        sl.clear();
        sl.resize(LEGACY_SLOTS, Value::Empty);
        return;
    };
    // Written in place (a global replace or a loop of `exec` updates them
    // on every match), only where they change.
    if sl.len() != LEGACY_SLOTS {
        sl.clear();
        sl.resize(LEGACY_SLOTS, Value::Null);
    }
    let Some(slots) = sl.get_mut(..LEGACY_SLOTS) else {
        return;
    };
    let (start, end) = caps.first().copied().flatten().unwrap_or((0, 0));
    let n = caps.len().saturating_sub(1);
    let set_str = |slot: &mut Value| {
        if !matches!(slot, Value::String(t) if t.ptr_eq(s)) {
            *slot = Value::String(s.clone());
        }
    };
    let (head, data) = slots.split_at_mut(LEGACY_SUBJECT);
    let [input, lazy @ ..] = head else {
        return;
    };
    set_str(input);
    for v in lazy {
        if !matches!(v, Value::Null) {
            *v = Value::Null;
        }
    }
    let [subject, s0, e0, spans @ ..] = data else {
        return;
    };
    set_str(subject);
    *s0 = Value::Number(start as f64);
    *e0 = Value::Number(end as f64);
    // lastParen, then $1..$9: (-1, -1) when the group did not participate.
    for (i, [x, y]) in spans.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let group = if i == 0 { n } else { i };
        let (a, b) = match (group > 0)
            .then(|| caps.get(group).copied().flatten())
            .flatten()
        {
            Some((a, b)) => (a as f64, b as f64),
            None => (-1.0, -1.0),
        };
        *x = Value::Number(a);
        *y = Value::Number(b);
    }
}

fn legacy_check_this(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<ObjRef> {
    let ctor = vm.intrinsics().regexp;
    match (&c.this, vm.intrinsic("RegExpLegacyStatics")) {
        (Value::Object(o), Some(store)) if *o == ctor => Ok(store),
        _ => Err(vm.type_error("RegExp legacy static accessor called on incompatible receiver")),
    }
}

/// GetLegacyRegExpStaticProperty.
fn legacy_get(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let store = legacy_check_this(vm, c)?;
    let idx = legacy_slot_index(vm, c);
    let v = match &vm.obj_for_kind(store).kind {
        ObjectKind::Slots(_, sl) => match (sl.get(idx), sl.get(LEGACY_SUBJECT..)) {
            (
                Some(Value::Null),
                Some(
                    [
                        Value::String(s),
                        Value::Number(start),
                        Value::Number(end),
                        spans @ ..,
                    ],
                ),
            ) => {
                let (start, end) = (*start as usize, *end as usize);
                let span = |i: usize| match (spans.get(2 * i), spans.get(2 * i + 1)) {
                    (Some(Value::Number(a)), Some(Value::Number(b))) if *a >= 0.0 => {
                        s.slice(*a as usize, *b as usize)
                    }
                    _ => JsStr::empty(),
                };
                Value::String(match idx {
                    1 => s.slice(start, end),
                    2 => span(0),
                    3 => s.slice(0, start),
                    4 => s.slice(end, s.len()),
                    _ => span(idx - 4),
                })
            }
            (Some(v), _) => v.clone(),
            (None, _) => Value::Empty,
        },
        _ => Value::Empty,
    };
    if matches!(v, Value::Empty) {
        return Err(vm.type_error("RegExp legacy static properties are not available"));
    }
    Ok(v)
}

/// SetLegacyRegExpStaticProperty.
fn legacy_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let store = legacy_check_this(vm, c)?;
    let idx = legacy_slot_index(vm, c);
    let s = vm.to_string(&c.arg(0))?;
    if let ObjectKind::Slots(_, sl) = &mut vm.obj_mut(store).kind
        && let Some(slot) = sl.get_mut(idx)
    {
        *slot = Value::String(s);
    }
    Ok(Value::Undefined)
}

// ------------------------------------------------------------- getters

/// RegExpHasFlag ([§22.2.6.4.1](https://tc39.es/ecma262/#sec-regexphasflag)).
fn flag_getter(vm: &mut Vm, c: &CallCtx<'_>, flag: u8, name: &str) -> JsResult<Value> {
    let Value::Object(o) = &c.this else {
        return Err(vm.type_error(&format!(
            "RegExp.prototype.{name} getter called on non-object"
        )));
    };
    match &vm.obj_for_kind(*o).kind {
        ObjectKind::RegExp(d) => Ok(Value::Bool(contains_flag(&d.flags, flag))),
        _ if *o == vm.intrinsics().regexp_prototype => Ok(Value::Undefined),
        _ => Err(vm.type_error(&format!(
            "RegExp.prototype.{name} getter called on non-RegExp object"
        ))),
    }
}

/// get RegExp.prototype.flags ([§22.2.6.4](https://tc39.es/ecma262/#sec-get-regexp.prototype.flags)).
fn flags_getter(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(r) = c.this else {
        return Err(vm.type_error("RegExp.prototype.flags getter called on non-object"));
    };
    let mut out = Vec::new();
    for (name, ch) in [
        ("hasIndices", b'd'),
        ("global", b'g'),
        ("ignoreCase", b'i'),
        ("multiline", b'm'),
        ("dotAll", b's'),
        ("unicode", b'u'),
        ("unicodeSets", b'v'),
        ("sticky", b'y'),
    ] {
        if vm.get(r, &key(name), &c.this)?.to_boolean() {
            out.push(u16::from(ch));
        }
    }
    Ok(Value::String(JsStr::from_vec(out)))
}

/// EscapeRegExpPattern ([§22.2.6.13.1](https://tc39.es/ecma262/#sec-escaperegexppattern)).
fn escape_pattern(src: &JsStr) -> JsStr {
    if src.is_empty() {
        return JsStr::from("(?:)");
    }
    let u = src.units();
    let mut out = Vec::with_capacity(u.len());
    let mut in_class = false;
    let mut i = 0;
    while i < u.len() {
        let c = u[i];
        let escaped = i > 0 && u[i - 1] == u16::from(b'\\') && {
            // Count preceding backslashes.
            let mut k = i;
            let mut n = 0;
            while k > 0 && u[k - 1] == u16::from(b'\\') {
                n += 1;
                k -= 1;
            }
            n % 2 == 1
        };
        match c {
            0x2F if !escaped && !in_class => out.extend("\\/".encode_utf16()),
            0x0A | 0x0D | 0x2028 | 0x2029 => {
                let rep = match c {
                    0x0A => "n",
                    0x0D => "r",
                    0x2028 => "u2028",
                    _ => "u2029",
                };
                if !escaped {
                    out.push(u16::from(b'\\'));
                }
                out.extend(rep.encode_utf16());
            }
            0x5B if !escaped => {
                in_class = true;
                out.push(c);
            }
            0x5D if !escaped => {
                in_class = false;
                out.push(c);
            }
            _ => out.push(c),
        }
        i += 1;
    }
    JsStr::from_vec(out)
}

/// get RegExp.prototype.source ([§22.2.6.13](https://tc39.es/ecma262/#sec-get-regexp.prototype.source)).
fn source_getter(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(o) = &c.this else {
        return Err(vm.type_error("RegExp.prototype.source getter called on non-object"));
    };
    match &vm.obj_for_kind(*o).kind {
        ObjectKind::RegExp(d) => Ok(Value::String(escape_pattern(&d.source))),
        _ if *o == vm.intrinsics().regexp_prototype => Ok(Value::str("(?:)")),
        _ => Err(vm.type_error("RegExp.prototype.source getter called on non-RegExp object")),
    }
}

// ------------------------------------------------------- symbol methods

fn flags_of(vm: &mut Vm, r: ObjRef) -> JsResult<JsStr> {
    let f = vm.get(r, &key("flags"), &Value::Object(r))?;
    vm.to_string(&f)
}

fn match_string(vm: &mut Vm, result: &Value) -> JsResult<JsStr> {
    let m = vm.get_v(result, &PropertyKey::Index(0))?;
    vm.to_string(&m)
}

/// Advances `lastIndex` of `r` after an empty match.
fn bump_last_index(vm: &mut Vm, r: ObjRef, s: &JsStr, unicode: bool) -> JsResult<()> {
    let this_index = get_length(vm, r, "lastIndex")?;
    let next = advance_string_index(s, this_index, unicode);
    vm.set_prop(r, "lastIndex", Value::Number(next), true)
}

/// RegExp.prototype [ @@match ] ([§22.2.6.8](https://tc39.es/ecma262/#sec-regexp.prototype-@@match)).
fn symbol_match(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let rx = this_obj(vm, c, "[Symbol.match]")?;
    let s = vm.to_string(&c.arg(0))?;
    if let Some(f) = pristine(vm, rx) {
        if !f.global {
            return builtin_exec(vm, rx, &s);
        }
        fast_set_last_index(vm, rx, Value::Number(0.0));
        let mut out = Vec::new();
        let mut last = None;
        while let Some(caps) = fast_exec(vm, rx, &f, &s)? {
            let (start, end) = caps[0].unwrap_or((0, 0));
            if start == end {
                let next = advance_string_index(&s, end as f64, f.unicode);
                fast_set_last_index(vm, rx, Value::Number(next));
            }
            out.push(Value::String(s.slice(start, end)));
            last = Some(caps);
            vm.tick(1)?;
        }
        let Some(last) = last else {
            return Ok(Value::Null);
        };
        fast_legacy(vm, &f, &s, &last);
        return Ok(Value::Object(vm.new_array(out)));
    }
    let flags = flags_of(vm, rx)?;
    if !contains_flag(&flags, b'g') {
        return regexp_exec(vm, rx, &s);
    }
    let unicode = contains_flag(&flags, b'u') || contains_flag(&flags, b'v');
    vm.set_prop(rx, "lastIndex", Value::Number(0.0), true)?;
    let mut out = Vec::new();
    loop {
        let result = regexp_exec(vm, rx, &s)?;
        if matches!(result, Value::Null) {
            if out.is_empty() {
                return Ok(Value::Null);
            }
            return Ok(Value::Object(vm.new_array(out)));
        }
        let m = match_string(vm, &result)?;
        if m.is_empty() {
            bump_last_index(vm, rx, &s, unicode)?;
        }
        out.push(Value::String(m));
        vm.tick(1)?;
    }
}

/// RegExp.prototype [ @@matchAll ] ([§22.2.6.9](https://tc39.es/ecma262/#sec-regexp-prototype-matchall)).
fn symbol_match_all(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let r = this_obj(vm, c, "[Symbol.matchAll]")?;
    let s = vm.to_string(&c.arg(0))?;
    let default = vm.intrinsics().regexp;
    let ctor = species_constructor(vm, r, default)?;
    let flags = flags_of(vm, r)?;
    let matcher = vm.construct(
        &ctor,
        &[Value::Object(r), Value::String(flags.clone())],
        None,
    )?;
    let li = get_length(vm, r, "lastIndex")?;
    vm.set_v(&matcher, key("lastIndex"), Value::Number(li), true)?;
    let global = contains_flag(&flags, b'g');
    let unicode = contains_flag(&flags, b'u') || contains_flag(&flags, b'v');
    let p = vm
        .intrinsic("RegExpStringIteratorPrototype")
        .unwrap_or(vm.intrinsics().iterator_prototype);
    let slots = vm.slot_values([
        matcher,
        Value::String(s),
        Value::Bool(global),
        Value::Bool(unicode),
        Value::Bool(false),
    ]);
    let it = vm.alloc(JsObject::new(
        Some(p),
        ObjectKind::Slots(REGEXP_STRING_ITER, slots),
    ));
    Ok(Value::Object(it))
}

/// %RegExpStringIteratorPrototype%.next ([§22.2.9.2.1](https://tc39.es/ecma262/#sec-%regexpstringiteratorprototype%.next)).
fn regexp_string_iter_next(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let slots = match &c.this {
        Value::Object(o) => match &vm.obj_for_kind(*o).kind {
            ObjectKind::Slots(REGEXP_STRING_ITER, v) => Some((*o, v.to_vec())),
            _ => None,
        },
        _ => None,
    };
    let Some((it, s)) = slots else {
        return Err(
            vm.type_error("%RegExpStringIteratorPrototype%.next called on incompatible receiver")
        );
    };
    let [
        Value::Object(r),
        Value::String(st),
        Value::Bool(global),
        Value::Bool(unicode),
        Value::Bool(done),
    ] = s.as_slice()
    else {
        return Ok(vm.create_iter_result(Value::Undefined, true));
    };
    let (r, st, global, unicode) = (*r, st.clone(), *global, *unicode);
    if *done {
        return Ok(vm.create_iter_result(Value::Undefined, true));
    }
    let set_done = |vm: &mut Vm| {
        if let ObjectKind::Slots(_, v) = &mut vm.obj_mut(it).kind
            && let Some(d) = v.get_mut(4)
        {
            *d = Value::Bool(true);
        }
    };
    let m = regexp_exec(vm, r, &st)?;
    if matches!(m, Value::Null) {
        set_done(vm);
        return Ok(vm.create_iter_result(Value::Undefined, true));
    }
    if global {
        let ms = match_string(vm, &m)?;
        if ms.is_empty() {
            bump_last_index(vm, r, &st, unicode)?;
        }
    } else {
        set_done(vm);
    }
    Ok(vm.create_iter_result(m, false))
}

/// RegExp.prototype [ @@replace ] ([§22.2.6.11](https://tc39.es/ecma262/#sec-regexp.prototype-@@replace)).
fn symbol_replace(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let rx = this_obj(vm, c, "[Symbol.replace]")?;
    let s = vm.to_string(&c.arg(0))?;
    let len_s = s.len();
    let mut replace_value = c.arg(1);
    let functional = vm.is_callable(&replace_value);
    if !functional {
        replace_value = Value::String(vm.to_string(&replace_value)?);
    }
    if let Some(f) = pristine(vm, rx)
        && (f.global || fast_last_index(vm, rx).is_some())
    {
        return fast_replace(vm, rx, &f, &s, &replace_value);
    }
    let flags = flags_of(vm, rx)?;
    let global = contains_flag(&flags, b'g');
    let unicode = contains_flag(&flags, b'u') || contains_flag(&flags, b'v');
    if global {
        vm.set_prop(rx, "lastIndex", Value::Number(0.0), true)?;
    }
    let mut results = Vec::new();
    loop {
        let result = regexp_exec(vm, rx, &s)?;
        if matches!(result, Value::Null) {
            break;
        }
        results.push(result.clone());
        if !global {
            break;
        }
        let m = match_string(vm, &result)?;
        if m.is_empty() {
            bump_last_index(vm, rx, &s, unicode)?;
        }
        vm.tick(1)?;
    }
    let mut acc: Vec<u16> = Vec::new();
    let mut next_pos = 0usize;
    for result in results {
        let Value::Object(ro) = result else { continue };
        let result_len = vm.length_of_array_like(ro)?;
        let n_caps = result_len.saturating_sub(1);
        let matched = match_string(vm, &result)?;
        let idx = vm.get(ro, &key("index"), &result)?;
        let position = vm.to_integer_or_infinity(&idx)?.clamp(0.0, len_s as f64) as usize;
        let mut captures = Vec::new();
        for n in 1..=n_caps {
            vm.tick(1)?;
            let cap = vm.get(ro, &PropertyKey::from_u64(n as u64), &result)?;
            vm.root(&cap);
            captures.push(if cap.is_undefined() {
                cap
            } else {
                Value::String(vm.to_string(&cap)?)
            });
        }
        let mut named = vm.get(ro, &key("groups"), &result)?;
        vm.root(&named);
        let replacement = if functional {
            let mut args = Vec::with_capacity(captures.len() + 4);
            args.push(Value::String(matched.clone()));
            args.extend(captures);
            args.push(Value::Number(position as f64));
            args.push(Value::String(s.clone()));
            if !named.is_undefined() {
                args.push(named);
            }
            let v = vm.call(&replace_value, Value::Undefined, &args)?;
            vm.to_string(&v)?.units().to_vec()
        } else {
            if !named.is_undefined() {
                named = Value::Object(vm.to_object(&named)?);
            }
            let tpl = match &replace_value {
                Value::String(t) => t.clone(),
                _ => JsStr::empty(),
            };
            crate::string::get_substitution(
                vm,
                matched.units(),
                s.units(),
                position,
                &captures,
                &named,
                tpl.units(),
            )?
        };
        if position >= next_pos {
            acc.extend_from_slice(&s.units()[next_pos..position]);
            acc.extend_from_slice(&replacement);
            if acc.len() > oxide_js_vm::MAX_STRING_LEN {
                return Err(crate::string::length_error(vm));
            }
            next_pos = position + matched.len();
        }
    }
    if next_pos < len_s {
        acc.extend_from_slice(&s.units()[next_pos..]);
    }
    make_str(vm, acc)
}

/// RegExp.prototype [ @@search ] ([§22.2.6.12](https://tc39.es/ecma262/#sec-regexp.prototype-@@search)).
fn symbol_search(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let rx = this_obj(vm, c, "[Symbol.search]")?;
    let s = vm.to_string(&c.arg(0))?;
    if let Some(f) = pristine(vm, rx) {
        // lastIndex is set to 0 for the match and restored afterwards
        // (only observable through its final value, the previous one).
        let prev = vm.named_slot_value(rx, 0).unwrap_or_default();
        fast_set_last_index(vm, rx, Value::Number(0.0));
        let caps = fast_exec(vm, rx, &f, &s)?;
        fast_set_last_index(vm, rx, prev);
        return Ok(match caps {
            Some(caps) => {
                fast_legacy(vm, &f, &s, &caps);
                Value::Number(caps[0].map_or(0, |(a, _)| a) as f64)
            }
            None => Value::Number(-1.0),
        });
    }
    let prev = vm.get(rx, &key("lastIndex"), &c.this)?;
    vm.root(&prev);
    let zero = Value::Number(0.0);
    if !oxide_js_vm::conv::same_value(&prev, &zero) {
        vm.set_prop(rx, "lastIndex", zero, true)?;
    }
    let result = regexp_exec(vm, rx, &s)?;
    let cur = vm.get(rx, &key("lastIndex"), &c.this)?;
    if !oxide_js_vm::conv::same_value(&cur, &prev) {
        vm.set_prop(rx, "lastIndex", prev, true)?;
    }
    if matches!(result, Value::Null) {
        return Ok(Value::Number(-1.0));
    }
    vm.get_v(&result, &key("index"))
}

/// RegExp.prototype [ @@split ] ([§22.2.6.14](https://tc39.es/ecma262/#sec-regexp.prototype-@@split)).
fn symbol_split(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let rx = this_obj(vm, c, "[Symbol.split]")?;
    let s = vm.to_string(&c.arg(0))?;
    let limit = c.arg(1);
    if !limit.is_object()
        && let Some(f) = pristine(vm, rx)
        && vm.guard_intact(guard::REGEXP_CTOR)
    {
        let lim = if limit.is_undefined() {
            u32::MAX
        } else {
            vm.to_uint32(&limit)?
        } as usize;
        return fast_split(vm, &f, &s, lim);
    }
    let default = vm.intrinsics().regexp;
    let ctor = species_constructor(vm, rx, default)?;
    let flags = flags_of(vm, rx)?;
    let unicode = contains_flag(&flags, b'u') || contains_flag(&flags, b'v');
    let new_flags = if contains_flag(&flags, b'y') {
        flags.clone()
    } else {
        flags.concat(&JsStr::from("y"))
    };
    let splitter = vm.construct(&ctor, &[Value::Object(rx), Value::String(new_flags)], None)?;
    let Value::Object(sp) = splitter else {
        return Err(vm.type_error("RegExp species constructor returned a non-object"));
    };
    let mut out: Vec<Value> = Vec::new();
    let lim = if limit.is_undefined() {
        u32::MAX
    } else {
        vm.to_uint32(&limit)?
    } as usize;
    if lim == 0 {
        return Ok(Value::Object(vm.new_array(out)));
    }
    let size = s.len();
    if size == 0 {
        let z = regexp_exec(vm, sp, &s)?;
        if matches!(z, Value::Null) {
            out.push(Value::String(s));
        }
        return Ok(Value::Object(vm.new_array(out)));
    }
    let mut p = 0usize;
    let mut q = p;
    while q < size {
        vm.set_prop(sp, "lastIndex", Value::Number(q as f64), true)?;
        let z = regexp_exec(vm, sp, &s)?;
        if matches!(z, Value::Null) {
            q = advance_string_index(&s, q as f64, unicode) as usize;
            continue;
        }
        let e = get_length(vm, sp, "lastIndex")?.min(size as f64) as usize;
        if e == p {
            q = advance_string_index(&s, q as f64, unicode) as usize;
            continue;
        }
        out.push(Value::String(s.slice(p, q)));
        if out.len() == lim {
            return Ok(Value::Object(vm.new_array(out)));
        }
        p = e;
        let Value::Object(zo) = z else { continue };
        let ncap = vm.length_of_array_like(zo)?.saturating_sub(1);
        for i in 1..=ncap {
            vm.tick(1)?;
            let cap = vm.get(zo, &PropertyKey::from_u64(i as u64), &z)?;
            vm.root(&cap);
            out.push(cap);
            if out.len() == lim {
                return Ok(Value::Object(vm.new_array(out)));
            }
        }
        q = p;
    }
    out.push(Value::String(s.slice(p, size)));
    Ok(Value::Object(vm.new_array(out)))
}

#[cfg(test)]
#[path = "regexp_tests.rs"]
mod tests;
