//! Rust code generation for the JS ↔ DOM binding glue.
//!
//! For every selected interface the generator emits:
//!
//! - a `<Name>Methods` trait with one associated function per attribute
//!   getter/setter, operation (overloads get `_1`, `_2`… suffixes),
//!   constructor and special operation. Every function has a default body:
//!   `[Reflect]` attributes reflect their content attribute, everything else
//!   throws a `NotSupportedError`. The embedding crate implements the trait
//!   for its implementation type (`Config::imp`) and overrides what it
//!   supports;
//! - native functions (`fn(&mut Vm, &CallCtx) -> JsResult<Value>`) that
//!   check `this`, convert arguments from JS (WebIDL §3.2: integers with
//!   `[EnforceRange]`/`[Clamp]`, restricted floats, strings, interfaces,
//!   dictionaries, enums, unions, sequences, records, callbacks, nullable,
//!   optional/default/variadic arguments), resolve overloads, call the trait
//!   and convert the result back;
//! - a `HostClass` (with exotic hooks for legacy platform objects that
//!   have indexed / named properties) and an `InterfaceSpec` table that the
//!   runtime uses to build interface objects, prototypes, constants,
//!   accessors, operations and iterators.
//!
//! Dictionaries, enumerations and unions become Rust structs / enums with
//! `from_js` conversions (and `IntoJs`).
//!
//! The generated code refers to the runtime module `Config::rt` (types
//! `Vm`, `Value`, `ObjRef`, `NodeId`, `CallCtx`, `JsResult`, `HostClass`,
//! `HostExotic`, `PropertyDescriptor`, `PropertyKey`, `InterfaceSpec`, …
//! and the `conv`, `reflect` and `legacy` helper modules).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use crate::ast::*;
use crate::model::{Iface, Model, NamedKind, exposed_in};

/// Code generation options.
#[derive(Debug, Clone)]
pub struct Config {
    /// The global interface (e.g. `Window`); members exposed elsewhere only
    /// are skipped.
    pub global: String,
    /// Interfaces inheriting from this one are backed by DOM nodes: their
    /// `this` and arguments are `NodeId`s.
    pub node_root: String,
    /// Interfaces to expose (their ancestors are added automatically).
    pub expose: Vec<String>,
    /// Path of the implementation type (e.g. `crate::Imp`).
    pub imp: String,
    /// Path of the runtime module (e.g. `crate::rt`).
    pub rt: String,
    /// Interfaces inheriting this one (but not it) get generated defaults
    /// that store their init dictionary in the event object and read
    /// readonly attributes back from it (`rt::events::construct` /
    /// `rt::events::stored`), which covers most event subclasses.
    pub event_root: Option<String>,
    /// The trait methods the embedding crate implements, per interface
    /// (`Iface` → method identifiers such as `get_modifier_state`). When
    /// given, operations and attributes whose generated default would throw
    /// `NotSupportedError` and that have no implementation are left off the
    /// prototype (absent members keep feature detection honest); the
    /// output then ends with `// omitted: Iface.member` lines.
    pub implemented: Option<BTreeMap<String, BTreeSet<String>>>,
}

/// Whether a generated Rust type has a meaningful `Default` (empty string,
/// zero, false, null, empty sequence, `undefined`).
fn defaultable(rust_type: &str) -> bool {
    matches!(
        rust_type,
        "String"
            | "bool"
            | "i8"
            | "u8"
            | "i16"
            | "u16"
            | "i32"
            | "u32"
            | "i64"
            | "u64"
            | "f32"
            | "f64"
            | "Value"
    ) || rust_type.starts_with("Option<")
        || rust_type.starts_with("Vec<")
}

/// Rust reserved words that cannot be used as identifiers.
const KEYWORDS: &[&str] = &[
    "as", "break", "const", "continue", "crate", "else", "enum", "extern", "false", "fn", "for",
    "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return",
    "self", "Self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where",
    "while", "async", "await", "dyn", "abstract", "become", "box", "do", "final", "macro",
    "override", "priv", "typeof", "unsized", "virtual", "yield", "try", "gen", "vm", "c", "this",
    "value", "proto",
];

/// Converts a WebIDL identifier to `snake_case` (`innerHTML` → `inner_html`).
pub fn snake(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::new();
    for (i, &ch) in chars.iter().enumerate() {
        if ch == '-' {
            out.push('_');
            continue;
        }
        if ch.is_ascii_uppercase() {
            if i > 0 {
                let prev = chars[i - 1];
                let next_lower = chars.get(i + 1).is_some_and(|c| c.is_ascii_lowercase());
                if prev.is_ascii_lowercase()
                    || prev.is_ascii_digit()
                    || (prev.is_ascii_uppercase() && next_lower)
                {
                    out.push('_');
                }
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

fn ident(name: &str) -> String {
    let s = snake(name);
    if KEYWORDS.contains(&s.as_str()) {
        format!("{s}_")
    } else {
        s
    }
}

fn camel(s: &str) -> String {
    let mut out = String::new();
    let mut up = true;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            if up {
                out.push(ch.to_ascii_uppercase());
                up = false;
            } else {
                out.push(ch);
            }
        } else {
            up = true;
        }
    }
    if out.is_empty() {
        out.push_str("Empty");
    }
    if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, 'V');
    }
    out
}

fn upper(name: &str) -> String {
    snake(name).to_ascii_uppercase()
}

fn rust_str(s: &str) -> String {
    format!("{s:?}")
}

fn int_info(k: IntKind) -> (&'static str, u32, bool) {
    match k {
        IntKind::Byte => ("i8", 8, true),
        IntKind::Octet => ("u8", 8, false),
        IntKind::Short => ("i16", 16, true),
        IntKind::UnsignedShort => ("u16", 16, false),
        IntKind::Long => ("i32", 32, true),
        IntKind::UnsignedLong => ("u32", 32, false),
        IntKind::LongLong => ("i64", 64, true),
        IntKind::UnsignedLongLong => ("u64", 64, false),
    }
}

/// Names of event handler typedefs whose attributes are wired to the
/// runtime's generic event handler support.
const EVENT_HANDLER_TYPES: &[&str] = &[
    "EventHandler",
    "OnErrorEventHandler",
    "OnBeforeUnloadEventHandler",
];

/// The internal extended attribute of a string that a trusted type may come
/// as: a union's member before the types nobody implements are dropped.
const TRUSTED: &str = "Trusted";

/// The trusted type a union member is, if it is one.
fn trusted_type(t: &Type) -> Option<&str> {
    match &t.kind {
        TypeKind::Named(n) => [
            "TrustedHTML",
            "TrustedScript",
            "TrustedScriptURL",
            "TrustedType",
        ]
        .contains(&n.as_str())
        .then_some(n.as_str()),
        _ => None,
    }
}

struct Gen<'m> {
    m: &'m Model,
    cfg: &'m Config,
    selected: BTreeSet<String>,
    order: Vec<String>,
    unions: BTreeMap<String, Vec<Type>>,
    dicts: BTreeSet<String>,
    enums: BTreeSet<String>,
    out: String,
    warnings: Vec<String>,
    omitted: Vec<String>,
    /// What the member being generated is called when it takes a trusted
    /// type (`Element innerHTML`).
    sink: std::cell::RefCell<Option<String>>,
}

/// One overload of an operation or constructor.
struct Overload<'a> {
    args: &'a [Argument],
    ret: Option<&'a Type>,
    method: String,
}

impl<'m> Gen<'m> {
    /// Whether unimplemented members are left off (`Config::implemented`
    /// given) and `method` of `iface` has no implementation.
    fn unimplemented(&self, iface: &str, method: &str) -> bool {
        self.cfg
            .implemented
            .as_ref()
            .is_some_and(|m| !m.get(iface).is_some_and(|s| s.contains(method)))
    }

    // ------------------------------------------------------------ types

    fn resolve(&self, t: &Type) -> Type {
        let mut t = self.m.resolve(t);
        if t.kind == TypeKind::Named("WindowProxy".into()) {
            t.kind = TypeKind::Named(self.cfg.global.clone());
        }
        t
    }

    fn is_node_backed(&self, iface: &str) -> bool {
        self.m.inherits_from(iface, &self.cfg.node_root)
    }

    fn is_event_subclass(&self, iface: &str) -> bool {
        match &self.cfg.event_root {
            Some(root) => iface != root && self.m.inherits_from(iface, root),
            None => false,
        }
    }

    /// Whether a stored JS value can be converted back to the Rust type of
    /// `t` without a VM conversion (for event subclass getters).
    fn storable(&self, t: &Type) -> bool {
        let t = self.norm(t);
        match &t.kind {
            TypeKind::Boolean
            | TypeKind::Integer(_)
            | TypeKind::Float { .. }
            | TypeKind::DomString
            | TypeKind::UsvString
            | TypeKind::ByteString
            | TypeKind::Any
            | TypeKind::Object => true,
            TypeKind::Named(n) => {
                matches!(self.m.named_kind(n), NamedKind::Interface(i) if self.selected.contains(i))
            }
            _ => false,
        }
    }

    fn is_event_handler(&self, t: &Type) -> bool {
        matches!(&t.kind, TypeKind::Named(n) if EVENT_HANDLER_TYPES.contains(&n.as_str()))
    }

    /// Flattens a union: nested unions are expanded; returns members and
    /// whether any was nullable. Unsupported members are dropped.
    fn flatten_union(&self, members: &[Type]) -> (Vec<Type>, bool) {
        let mut out: Vec<Type> = Vec::new();
        let mut nullable = false;
        let mut trusted = None;
        for m in members {
            let r = self.resolve(m);
            nullable |= r.nullable;
            if let Some(name) = trusted_type(&r) {
                trusted = Some(name.to_owned());
                continue;
            }
            match &r.kind {
                TypeKind::Union(inner) => {
                    let (f, n) = self.flatten_union(inner);
                    nullable |= n;
                    out.extend(f);
                }
                _ => {
                    let mut r = r.clone();
                    r.nullable = false;
                    if self.supported(&r) {
                        out.push(r);
                    }
                }
            }
        }
        if let Some(name) = trusted {
            for t in &mut out {
                if matches!(t.kind, TypeKind::DomString | TypeKind::UsvString) {
                    t.ext_attrs.push(ExtAttr {
                        name: TRUSTED.into(),
                        value: ExtAttrValue::Ident(name.clone()),
                    });
                }
            }
        }
        (out, nullable)
    }

    /// Normalizes a type: typedefs resolved, unions flattened (a union with
    /// one supported member becomes that member).
    fn norm(&self, t: &Type) -> Type {
        let t = self.resolve(t);
        if let TypeKind::Union(members) = &t.kind {
            let (flat, nullable) = self.flatten_union(members);
            if flat.len() == 1 {
                let mut only = flat[0].clone();
                only.nullable |= nullable || t.nullable;
                only.ext_attrs.extend(t.ext_attrs.iter().cloned());
                return only;
            }
            return Type {
                kind: TypeKind::Union(flat),
                nullable: nullable || t.nullable,
                ext_attrs: t.ext_attrs.clone(),
            };
        }
        t
    }

    fn supported(&self, t: &Type) -> bool {
        let t = self.resolve(t);
        match &t.kind {
            TypeKind::Named(n) => match self.m.named_kind(n) {
                NamedKind::Interface(i) => self.selected.contains(i),
                NamedKind::Unknown => false,
                NamedKind::Dictionary => true,
                _ => true,
            },
            TypeKind::Sequence(i)
            | TypeKind::FrozenArray(i)
            | TypeKind::ObservableArray(i)
            | TypeKind::Promise(i) => self.supported(i),
            TypeKind::Record(k, v) => self.supported(k) && self.supported(v),
            TypeKind::Union(members) => !self.flatten_union(members).0.is_empty(),
            _ => true,
        }
    }

    fn type_name(&self, t: &Type) -> String {
        match &t.kind {
            TypeKind::Any => "Any".into(),
            TypeKind::Undefined => "Undefined".into(),
            TypeKind::Boolean => "Boolean".into(),
            TypeKind::Integer(k) => camel(&format!("{k:?}")),
            TypeKind::Float {
                unrestricted,
                double,
            } => format!(
                "{}{}",
                if *unrestricted { "Unrestricted" } else { "" },
                if *double { "Double" } else { "Float" }
            ),
            TypeKind::BigInt => "BigInt".into(),
            TypeKind::DomString => "DomString".into(),
            TypeKind::ByteString => "ByteString".into(),
            TypeKind::UsvString => "UsvString".into(),
            TypeKind::Object => "Object".into(),
            TypeKind::Symbol => "Symbol".into(),
            TypeKind::Named(n) => n.clone(),
            TypeKind::Sequence(i) | TypeKind::FrozenArray(i) | TypeKind::ObservableArray(i) => {
                format!("SequenceOf{}", self.type_name(&self.norm(i)))
            }
            TypeKind::Record(_, v) => format!("RecordOf{}", self.type_name(&self.norm(v))),
            TypeKind::Promise(_) => "Promise".into(),
            TypeKind::Union(ms) => ms
                .iter()
                .map(|m| self.type_name(m))
                .collect::<Vec<_>>()
                .join("Or"),
        }
    }

    /// Registers dictionaries / enums / unions used by a type.
    fn note_type(&mut self, t: &Type) {
        let t = self.norm(t);
        match &t.kind {
            TypeKind::Named(n) => match self.m.named_kind(n) {
                NamedKind::Dictionary => {
                    if self.dicts.insert(n.clone()) {
                        let members: Vec<Type> = self
                            .m
                            .dict_chain(n)
                            .iter()
                            .flat_map(|d| d.members.iter().map(|mm| mm.ty.clone()))
                            .collect();
                        for mt in members {
                            if self.supported(&mt) {
                                self.note_type(&mt);
                            }
                        }
                    }
                }
                NamedKind::Enum => {
                    self.enums.insert(n.clone());
                }
                _ => {}
            },
            TypeKind::Sequence(i)
            | TypeKind::FrozenArray(i)
            | TypeKind::ObservableArray(i)
            | TypeKind::Promise(i) => self.note_type(i),
            TypeKind::Record(_, v) => self.note_type(v),
            TypeKind::Union(ms) => {
                let name = self.type_name(&t);
                for mm in ms {
                    self.note_type(mm);
                }
                self.unions.insert(name, ms.clone());
            }
            _ => {}
        }
    }

    /// The Rust type of a (normalized) WebIDL type.
    fn rty(&self, t: &Type) -> String {
        let t = self.norm(t);
        let base = match &t.kind {
            TypeKind::Any | TypeKind::BigInt | TypeKind::Symbol => return "Value".into(),
            TypeKind::Undefined => "()".into(),
            TypeKind::Boolean => "bool".into(),
            TypeKind::Integer(k) => int_info(*k).0.into(),
            TypeKind::Float { .. } => "f64".into(),
            TypeKind::DomString | TypeKind::ByteString | TypeKind::UsvString => "String".into(),
            TypeKind::Object => "ObjRef".into(),
            TypeKind::Named(n) => match self.m.named_kind(n) {
                NamedKind::Interface(i) if self.is_node_backed(i) => "NodeId".into(),
                NamedKind::Interface(_) => "ObjRef".into(),
                NamedKind::Dictionary => format!("dicts::{n}"),
                NamedKind::Enum => format!("enums::{n}"),
                NamedKind::Callback | NamedKind::CallbackInterface | NamedKind::Unknown => {
                    return "Value".into();
                }
            },
            TypeKind::Sequence(i) | TypeKind::FrozenArray(i) | TypeKind::ObservableArray(i) => {
                format!("Vec<{}>", self.rty(i))
            }
            TypeKind::Record(_, v) => format!("Vec<(String, {})>", self.rty(v)),
            TypeKind::Promise(_) => return "Value".into(),
            TypeKind::Union(_) => format!("unions::{}", self.type_name(&t)),
        };
        if t.nullable {
            format!("Option<{base}>")
        } else {
            base
        }
    }

    /// An expression converting the JS value expression `v` (a `&Value`)
    /// to the Rust type of `t`, propagating exceptions with `?`.
    fn conv(&self, t: &Type, v: &str) -> String {
        let t = self.norm(t);
        let rt = &self.cfg.rt;
        if t.nullable && !matches!(t.kind, TypeKind::Any | TypeKind::Undefined) {
            let mut inner = t.clone();
            inner.nullable = false;
            let inner_rty = self.rty(&inner);
            if inner_rty == "Value" {
                return format!("({v}).clone()");
            }
            // A nullable union containing a dictionary converts null to the
            // dictionary, but such unions do not occur in the exposed IDL.
            if let (Some(sink), Some(kind)) = (
                self.sink.borrow().as_deref(),
                inner.ext_attrs.ident(TRUSTED),
            ) {
                // (Null is an empty string to the sink.)
                return format!(
                    "{rt}::conv::trusted_nullable_string(vm, {v}, {kind:?}, {sink:?})?"
                );
            }
            return format!(
                "{{ let __v: &Value = {v}; if __v.is_nullish() {{ None }} else {{ Some({}) }} }}",
                self.conv(&inner, "__v")
            );
        }
        match &t.kind {
            TypeKind::Any => format!("({v}).clone()"),
            TypeKind::Undefined => "()".into(),
            TypeKind::Boolean => format!("({v}).to_boolean()"),
            TypeKind::Integer(k) => {
                let (r, bits, signed) = int_info(*k);
                let mode = if t.ext_attrs.has("EnforceRange") {
                    "Enforce"
                } else if t.ext_attrs.has("Clamp") {
                    "Clamp"
                } else {
                    "Normal"
                };
                format!(
                    "({rt}::conv::integer(vm, {v}, {bits}, {signed}, {rt}::conv::IntMode::{mode})? as {r})"
                )
            }
            TypeKind::Float {
                unrestricted,
                double,
            } => format!("{rt}::conv::float(vm, {v}, {}, {double})?", !unrestricted),
            TypeKind::BigInt | TypeKind::Symbol => format!("({v}).clone()"),
            TypeKind::DomString | TypeKind::UsvString if t.ext_attrs.has(TRUSTED) => {
                let usv = t.kind == TypeKind::UsvString;
                let legacy = t.ext_attrs.has("LegacyNullToEmptyString");
                let kind = t.ext_attrs.ident(TRUSTED).unwrap_or_default();
                match &*self.sink.borrow() {
                    Some(sink) if kind != "TrustedType" => format!(
                        "{rt}::conv::trusted_string(vm, {v}, {}, {}, {legacy}, {usv})?",
                        rust_str(kind),
                        rust_str(sink)
                    ),
                    _ => format!("{rt}::conv::maybe_trusted_string(vm, {v}, {legacy}, {usv})?"),
                }
            }
            TypeKind::DomString => format!(
                "{rt}::conv::dom_string(vm, {v}, {})?",
                t.ext_attrs.has("LegacyNullToEmptyString")
            ),
            TypeKind::ByteString => format!("{rt}::conv::byte_string(vm, {v})?"),
            TypeKind::UsvString => format!("{rt}::conv::usv_string(vm, {v})?"),
            TypeKind::Object => format!("{rt}::conv::object(vm, {v})?"),
            TypeKind::Named(n) => match self.m.named_kind(n) {
                NamedKind::Interface(i) if self.is_node_backed(i) => {
                    format!(
                        "{rt}::conv::node(vm, {v}, &{}_CLASS, {})?",
                        upper(i),
                        rust_str(i)
                    )
                }
                NamedKind::Interface(i) => format!(
                    "{rt}::conv::platform_object(vm, {v}, &{}_CLASS, {})?",
                    upper(i),
                    rust_str(i)
                ),
                NamedKind::Dictionary => format!("dicts::{n}::from_js(vm, {v})?"),
                NamedKind::Enum => format!("enums::{n}::from_js(vm, {v})?"),
                NamedKind::Callback => {
                    let legacy = self
                        .m
                        .callbacks
                        .get(n)
                        .is_some_and(|c| c.ext_attrs.has("LegacyTreatNonObjectAsNull"));
                    format!("{rt}::conv::callback_function(vm, {v}, {legacy})?")
                }
                NamedKind::CallbackInterface => {
                    format!("{rt}::conv::callback_interface(vm, {v})?")
                }
                NamedKind::Unknown => format!("({v}).clone()"),
            },
            TypeKind::Sequence(i) | TypeKind::FrozenArray(i) | TypeKind::ObservableArray(i) => {
                format!(
                    "{rt}::conv::sequence(vm, {v}, |vm: &mut Vm, __e: &Value| -> JsResult<{}> {{ Ok({}) }})?",
                    self.rty(i),
                    self.conv(i, "__e")
                )
            }
            TypeKind::Record(k, val) => {
                let kconv = match self.norm(k).kind {
                    TypeKind::UsvString => "Usv",
                    TypeKind::ByteString => "Byte",
                    _ => "Dom",
                };
                format!(
                    "{rt}::conv::record(vm, {v}, {rt}::conv::KeyKind::{kconv}, |vm: &mut Vm, __e: &Value| -> JsResult<{}> {{ Ok({}) }})?",
                    self.rty(val),
                    self.conv(val, "__e")
                )
            }
            TypeKind::Promise(_) => format!("{rt}::conv::promise(vm, {v})?"),
            TypeKind::Union(_) => format!("unions::{}::from_js(vm, {v})?", self.type_name(&t)),
        }
    }

    /// The JS value of a default value.
    fn default_js(&self, d: &DefaultValue) -> String {
        match d {
            DefaultValue::Bool(b) => format!("Value::Bool({b})"),
            DefaultValue::Integer(i) => format!("Value::Number({i}.0)"),
            DefaultValue::Float(f) if f.is_nan() => "Value::Number(f64::NAN)".into(),
            DefaultValue::Float(f) if f.is_infinite() && *f > 0.0 => {
                "Value::Number(f64::INFINITY)".into()
            }
            DefaultValue::Float(f) if f.is_infinite() => "Value::Number(f64::NEG_INFINITY)".into(),
            DefaultValue::Float(f) => format!("Value::Number({f:?})"),
            DefaultValue::String(s) => format!("Value::str({})", rust_str(s)),
            DefaultValue::Null => "Value::Null".into(),
            DefaultValue::Undefined | DefaultValue::EmptyDictionary => "Value::Undefined".into(),
            DefaultValue::EmptySequence => "Value::Object(vm.new_array(Vec::new()))".into(),
        }
    }

    // ------------------------------------------------------------ setup

    fn select(&mut self) -> Result<(), String> {
        let mut todo: Vec<String> = self.cfg.expose.clone();
        while let Some(n) = todo.pop() {
            let Some(i) = self.m.interfaces.get(&n) else {
                return Err(format!("exposed interface {n} is not defined"));
            };
            if self.selected.insert(n.clone())
                && let Some(p) = &i.inherits
            {
                todo.push(p.clone());
            }
        }
        // Parents first.
        let mut order: Vec<String> = Vec::new();
        let mut seen = BTreeSet::new();
        for n in &self.selected {
            let mut chain = self.m.ancestors(n);
            chain.reverse();
            for c in chain {
                if seen.insert(c.clone()) {
                    order.push(c);
                }
            }
        }
        self.order = order;
        Ok(())
    }

    fn member_exposed(&self, ext: &[ExtAttr], member_ext: &[ExtAttr]) -> bool {
        if member_ext.get_attr("Exposed").is_some() {
            return exposed_in(member_ext, &self.cfg.global, true);
        }
        exposed_in(ext, &self.cfg.global, true)
    }

    /// The exposed, supported members of an interface.
    fn members<'a>(&self, iface: &'a Iface) -> Vec<&'a Member> {
        let mut out = Vec::new();
        for (m, ext) in &iface.members {
            let mext: &[ExtAttr] = match m {
                Member::Attribute(a) => &a.ext_attrs,
                Member::Operation(o) => &o.ext_attrs,
                Member::Const { ext_attrs, .. } | Member::Constructor { ext_attrs, .. } => {
                    ext_attrs
                }
                _ => &[],
            };
            if !self.member_exposed(ext, mext) {
                continue;
            }
            let ok = match m {
                Member::Attribute(a) => self.is_event_handler(&a.ty) || self.supported(&a.ty),
                Member::Operation(o) => {
                    self.supported(&o.ret) && o.args.iter().all(|a| self.supported(&a.ty))
                }
                Member::Constructor { args, .. } => args.iter().all(|a| self.supported(&a.ty)),
                _ => true,
            };
            if ok {
                out.push(m);
            } else if let Member::Attribute(a) = m {
                self.note_skip(&iface.name, &a.name);
            } else if let Member::Operation(o) = m {
                self.note_skip(&iface.name, o.name.as_deref().unwrap_or("<special>"));
            }
        }
        out
    }

    fn note_skip(&self, _iface: &str, _member: &str) {}

    // ------------------------------------------------------------ output

    fn w(&mut self, s: &str) {
        self.out.push_str(s);
        self.out.push('\n');
    }

    fn this_ty(&self, iface: &Iface) -> &'static str {
        if self.is_node_backed(&iface.name) {
            "NodeId"
        } else {
            "ObjRef"
        }
    }

    fn this_expr(&self, iface: &Iface) -> String {
        let rt = &self.cfg.rt;
        let class = format!("{}_CLASS", upper(&iface.name));
        if self.is_node_backed(&iface.name) {
            format!("{rt}::this_node(vm, &c.this, &{class})?")
        } else if iface.ext_attrs.has("Global") {
            format!("{rt}::this_global(vm, &c.this, &{class})?")
        } else {
            format!("{rt}::this_object(vm, &c.this, &{class})?")
        }
    }

    fn this_from_obj(&self, iface: &Iface) -> String {
        let rt = &self.cfg.rt;
        if self.is_node_backed(&iface.name) {
            format!("{rt}::node_of_object(vm, o)?")
        } else {
            "o".into()
        }
    }

    /// Emits argument conversions for an overload; returns the Rust
    /// argument expressions.
    fn emit_args(&self, body: &mut String, args: &[Argument]) -> Vec<String> {
        let mut names = Vec::new();
        for (i, a) in args.iter().enumerate() {
            let name = format!("a{i}");
            let ty = &a.ty;
            let trusted = self.norm(ty);
            let trusted = trusted.ext_attrs.ident(TRUSTED);
            if a.variadic
                && let Some(kind) = trusted
                && let Some(sink) = &*self.sink.borrow()
            {
                let _ = writeln!(
                    body,
                    "    let {name}: Vec<String> = {}::conv::trusted_strings(vm, c.args.get({i}..).unwrap_or_default(), {}, {})?;",
                    self.cfg.rt,
                    rust_str(kind),
                    rust_str(sink)
                );
            } else if a.variadic {
                let _ = writeln!(
                    body,
                    "    let mut {name}: Vec<{}> = Vec::new(); for __x in c.args.iter().skip({i}) {{ {name}.push({}); }}",
                    self.rty(ty),
                    self.conv(ty, "__x")
                );
            } else if a.optional {
                match &a.default {
                    Some(d) => {
                        let _ = writeln!(
                            body,
                            "    let {name} = {{ let __d; let __v: &Value = match c.args.get({i}) {{ Some(v) if !v.is_undefined() => v, _ => {{ __d = {}; &__d }} }}; {} }};",
                            self.default_js(d),
                            self.conv(ty, "__v")
                        );
                    }
                    None => {
                        let n = self.norm(ty);
                        let r = self.rty(ty);
                        if r == "Value" && !n.nullable {
                            // `optional any`: missing is undefined.
                            let _ = writeln!(body, "    let {name} = c.arg({i});");
                        } else {
                            let _ = writeln!(
                                body,
                                "    let {name}: Option<{r}> = match c.args.get({i}) {{ Some(__v) if !__v.is_undefined() => Some({}), _ => None }};",
                                self.conv(ty, "__v")
                            );
                        }
                    }
                }
            } else {
                let _ = writeln!(
                    body,
                    "    let {name} = {{ let __v = c.arg({i}); {} }};",
                    self.conv(ty, "&__v")
                );
            }
            names.push(name);
        }
        names
    }

    fn arg_params(&self, args: &[Argument]) -> String {
        let mut s = String::new();
        for a in args {
            let r = self.rty(&a.ty);
            let n = self.norm(&a.ty);
            let ty = if a.variadic {
                format!("Vec<{r}>")
            } else if a.optional && a.default.is_none() && !(r == "Value" && !n.nullable) {
                format!("Option<{r}>")
            } else {
                r
            };
            let _ = write!(s, ", {}: {ty}", ident(&a.name));
        }
        s
    }

    fn required_count(args: &[Argument]) -> usize {
        args.iter()
            .take_while(|a| !a.optional && !a.variadic)
            .count()
    }

    /// A runtime test for whether `v` (a `&Value`) is acceptable for an
    /// overload argument of type `t` (used to distinguish overloads).
    fn overload_test(&self, t: &Type, v: &str) -> String {
        let t = self.norm(t);
        let rt = &self.cfg.rt;
        let base = match &t.kind {
            TypeKind::Named(n) => match self.m.named_kind(n) {
                NamedKind::Interface(i) => format!(
                    "matches!({v}, Value::Object(__o) if {rt}::implements(vm, *__o, &{}_CLASS))",
                    upper(i)
                ),
                NamedKind::Dictionary | NamedKind::CallbackInterface => {
                    format!("({v}.is_nullish() || {v}.is_object())")
                }
                NamedKind::Callback => format!("vm.is_callable({v})"),
                _ => "true".into(),
            },
            TypeKind::Object
            | TypeKind::Sequence(_)
            | TypeKind::FrozenArray(_)
            | TypeKind::Record(..) => format!("{v}.is_object()"),
            TypeKind::Boolean => format!("matches!({v}, Value::Bool(_))"),
            TypeKind::Integer(_) | TypeKind::Float { .. } => {
                format!("matches!({v}, Value::Number(_))")
            }
            TypeKind::DomString | TypeKind::UsvString | TypeKind::ByteString => {
                format!("matches!({v}, Value::String(_))")
            }
            _ => "true".into(),
        };
        if t.nullable {
            format!("({v}.is_nullish() || {base})")
        } else {
            base
        }
    }

    /// Emits a native function dispatching to one of several overloads.
    fn emit_dispatch(
        &mut self,
        iface: &Iface,
        fname: &str,
        trait_name: &str,
        overloads: &[Overload<'_>],
        kind: CallKind,
    ) {
        let imp = self.cfg.imp.clone();
        let rt = self.cfg.rt.clone();
        let mut body = String::new();
        let _ = writeln!(
            body,
            "fn {fname}(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {{"
        );
        if kind == CallKind::Constructor {
            let _ = writeln!(
                body,
                "    let Some(__nt) = c.new_target else {{ return Err({rt}::type_error(vm, \"Failed to construct '{}': Please use the 'new' operator, this DOM object constructor cannot be called as a function.\")); }};",
                iface.name
            );
            let _ = writeln!(
                body,
                "    let proto = {rt}::proto_from_new_target(vm, __nt, &{}_SPEC)?;",
                upper(&iface.name)
            );
        } else if kind == CallKind::Regular {
            let _ = writeln!(body, "    let this = {};", self.this_expr(iface));
        }
        let min_required = overloads
            .iter()
            .map(|o| Self::required_count(o.args))
            .min()
            .unwrap_or(0);
        if min_required > 0 {
            let what = match kind {
                CallKind::Constructor => format!("construct '{}'", iface.name),
                _ => format!(
                    "execute '{}' on '{}'",
                    fname.rsplit("__").next().unwrap_or(fname),
                    iface.name
                ),
            };
            let _ = writeln!(
                body,
                "    if c.args.len() < {min_required} {{ return Err({rt}::type_error(vm, &format!(\"Failed to {what}: {min_required} argument{} required, but only {{}} present.\", c.args.len()))); }}",
                if min_required == 1 { "" } else { "s" }
            );
        }
        // Order candidates: most required arguments first.
        let mut idx: Vec<usize> = (0..overloads.len()).collect();
        idx.sort_by_key(|&i| std::cmp::Reverse(Self::required_count(overloads[i].args)));
        for (n, &i) in idx.iter().enumerate() {
            let o = &overloads[i];
            let req = Self::required_count(o.args);
            let mut cond = if overloads.len() == 1 || n + 1 == idx.len() {
                "true".to_owned()
            } else {
                format!("c.args.len() >= {req}")
            };
            if overloads.len() > 1 && n + 1 != idx.len() {
                // Distinguish on the first argument whose types differ among
                // overloads with the same count.
                let same: Vec<&Overload<'_>> = overloads
                    .iter()
                    .filter(|p| Self::required_count(p.args) == req)
                    .collect();
                if same.len() > 1 {
                    for (ai, a) in o.args.iter().enumerate() {
                        let differs = same.iter().any(|p| {
                            p.args.get(ai).is_some_and(|b| {
                                self.type_name(&self.norm(&b.ty))
                                    != self.type_name(&self.norm(&a.ty))
                            })
                        });
                        if differs {
                            cond = format!(
                                "{cond} && {}",
                                self.overload_test(&a.ty, &format!("&c.arg({ai})"))
                            );
                            break;
                        }
                    }
                }
            }
            let _ = writeln!(body, "    if {cond} {{");
            let names = self.emit_args(&mut body, o.args);
            let call_args = names.join(", ");
            let target = format!("<{imp} as {trait_name}>::{}", o.method);
            match kind {
                CallKind::Constructor => {
                    let _ = writeln!(
                        body,
                        "    let __r = {target}(vm, proto{}{call_args})?; return Ok(Value::Object(__r));",
                        if names.is_empty() { "" } else { ", " }
                    );
                }
                CallKind::Regular | CallKind::Static => {
                    let this = if kind == CallKind::Regular {
                        if names.is_empty() { "this" } else { "this, " }
                    } else {
                        ""
                    };
                    let ret = o.ret.map(|t| self.rty(t)).unwrap_or_else(|| "()".into());
                    if ret == "()" {
                        let _ = writeln!(
                            body,
                            "    {target}(vm, {this}{call_args})?; return Ok(Value::Undefined);"
                        );
                    } else {
                        let _ = writeln!(
                            body,
                            "    let __r = {target}(vm, {this}{call_args})?; return Ok({rt}::IntoJs::into_js(__r, vm));"
                        );
                    }
                }
            }
            let _ = writeln!(body, "    }}");
        }
        let _ = writeln!(body, "    #[allow(unreachable_code)] Ok(Value::Undefined)");
        let _ = writeln!(body, "}}");
        self.out.push_str(&body);
    }

    fn emit_interface(&mut self, name: &str) {
        let Some(iface) = self.m.interfaces.get(name) else {
            return;
        };
        let iface = iface.clone();
        let members: Vec<Member> = self.members(&iface).into_iter().cloned().collect();
        for m in &members {
            match m {
                Member::Attribute(a) if !self.is_event_handler(&a.ty) => self.note_type(&a.ty),
                Member::Operation(o) => {
                    self.note_type(&o.ret);
                    for a in &o.args {
                        self.note_type(&a.ty);
                    }
                }
                Member::Constructor { args, .. } => {
                    for a in args {
                        self.note_type(&a.ty);
                    }
                }
                _ => {}
            }
        }
        let rt = self.cfg.rt.clone();
        let up = upper(&iface.name);
        let sn = snake(&iface.name);
        let trait_name = format!("{}Methods", iface.name);
        let this_ty = self.this_ty(&iface);
        let is_namespace = iface.kind == InterfaceKind::Namespace;
        let is_callback = iface.kind == InterfaceKind::Callback;
        let node_backed = self.is_node_backed(&iface.name);

        // ---- trait
        let mut tr = String::new();
        let _ = writeln!(
            tr,
            "/// Implementation hooks for the `{}` interface.",
            iface.name
        );
        let _ = writeln!(tr, "pub trait {trait_name} {{");
        let this_param = if is_namespace {
            String::new()
        } else {
            format!(", this: {this_ty}")
        };

        // Attributes.
        let mut attr_specs: Vec<String> = Vec::new();
        let mut static_attr_specs: Vec<String> = Vec::new();
        let mut natives = String::new();
        let mut seen_attrs = BTreeSet::new();
        for m in &members {
            let Member::Attribute(a) = m else { continue };
            if !seen_attrs.insert((a.name.clone(), a.is_static)) {
                continue;
            }
            let aname = ident(&a.name);
            let fbase = format!("{sn}__{}", snake(&a.name));
            let unforgeable = a.ext_attrs.has("LegacyUnforgeable");
            let class = format!("{up}_CLASS");
            let lenient_this = a.ext_attrs.has("LegacyLenientThis");
            let mut omit_attr = false;
            let (get_fn, set_fn);
            if self.is_event_handler(&a.ty) {
                let event = a.name.strip_prefix("on").unwrap_or(&a.name).to_owned();
                let _ = writeln!(
                    natives,
                    "fn {fbase}_get(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {{ {rt}::event_handler_get(vm, &c.this, &{class}, {}) }}",
                    rust_str(&event)
                );
                let _ = writeln!(
                    natives,
                    "fn {fbase}_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {{ {rt}::event_handler_set(vm, &c.this, &{class}, {}, &c.arg(0)) }}",
                    rust_str(&event)
                );
                get_fn = format!("Some({fbase}_get)");
                set_fn = format!("Some({fbase}_set)");
            } else {
                let r = self.rty(&a.ty);
                let this_arg = if a.is_static || is_namespace {
                    ""
                } else {
                    ", this"
                };
                let tp = if a.is_static || is_namespace {
                    String::new()
                } else {
                    this_param.clone()
                };
                // Getter default.
                let reflect_attr = [
                    "Reflect",
                    "ReflectURL",
                    "ReflectSetter",
                    "ReflectNonNegative",
                    "ReflectPositive",
                    "ReflectPositiveWithFallback",
                ]
                .iter()
                .find_map(|n| a.ext_attrs.get_attr(n));
                let reflect = reflect_attr.map(|r| match &r.value {
                    ExtAttrValue::Ident(s) | ExtAttrValue::String(s) => s.clone(),
                    _ => a.name.to_ascii_lowercase(),
                });
                let (mut get_default, mut set_default) = match (&reflect, node_backed) {
                    (Some(content), true) => self.reflect_bodies(&a.ty, content, &a.ext_attrs),
                    _ => (None, None),
                };
                if let Some(content) = &reflect
                    && node_backed
                {
                    if a.ext_attrs.has("ReflectURL") {
                        get_default = Some(format!(
                            "Ok({rt}::reflect::get_url(vm, this, {}))",
                            rust_str(content)
                        ));
                    }
                    if a.ext_attrs.has("ReflectSetter") {
                        get_default = None;
                    }
                }
                if !node_backed {
                    set_default = None;
                }
                if get_default.is_none()
                    && a.readonly
                    && !a.is_static
                    && self.is_event_subclass(&iface.name)
                    && self.storable(&a.ty)
                {
                    get_default = Some(format!(
                        "{rt}::events::stored(vm, this, {})",
                        rust_str(&a.name)
                    ));
                }
                let not_impl = |what: &str| {
                    format!(
                        "Err({rt}::not_implemented(vm, \"{}.{}{what}\"))",
                        iface.name, a.name
                    )
                };
                // Unimplemented attributes of DOM nodes answer with a default
                // value (and warn once) instead of throwing, so feature
                // detection in pages keeps working.
                let soft = node_backed && !a.is_static && defaultable(&r);
                if soft && get_default.is_none() {
                    get_default = Some(format!(
                        "{{ {rt}::unimplemented(vm, \"{}.{}\"); Ok(Default::default()) }}",
                        iface.name, a.name
                    ));
                }
                if soft && set_default.is_none() && !a.readonly {
                    set_default = Some(format!(
                        "{{ let _ = value; {rt}::unimplemented(vm, \"{}.{} setter\"); Ok(()) }}",
                        iface.name, a.name
                    ));
                }
                if get_default.is_none() && self.unimplemented(&iface.name, &aname) {
                    self.omitted.push(format!("{}.{}", iface.name, a.name));
                    omit_attr = true;
                }
                let _ = writeln!(
                    tr,
                    "    /// Getter of `{}.{}`.\n    fn {aname}(vm: &mut Vm{tp}) -> JsResult<{r}> {{ {} }}",
                    iface.name,
                    a.name,
                    get_default.unwrap_or_else(|| not_impl(""))
                );
                let this_get = if a.is_static || is_namespace {
                    String::new()
                } else if lenient_this {
                    format!(
                        "    let Ok(this) = {} else {{ return Ok(Value::Undefined); }};\n",
                        self.this_expr(&iface).trim_end_matches('?')
                    )
                } else {
                    format!("    let this = {};\n", self.this_expr(&iface))
                };
                let _ = writeln!(
                    natives,
                    "fn {fbase}_get(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {{\n{this_get}    let __r = <{} as {trait_name}>::{aname}(vm{this_arg})?;\n    Ok({rt}::IntoJs::into_js(__r, vm))\n}}",
                    self.cfg.imp
                );
                get_fn = format!("Some({fbase}_get)");
                if !a.readonly {
                    let set_name = ident(&format!("set_{}", a.name));
                    let _ = writeln!(
                        tr,
                        "    /// Setter of `{}.{}`.\n    fn {set_name}(vm: &mut Vm{tp}, value: {r}) -> JsResult<()> {{ {} }}",
                        iface.name,
                        a.name,
                        set_default.unwrap_or_else(|| not_impl(" setter"))
                    );
                    let n = self.norm(&a.ty);
                    let conv = match &n.kind {
                        TypeKind::Named(en)
                            if self.m.named_kind(en) == NamedKind::Enum && !n.nullable =>
                        {
                            format!(
                                "{{ let __s = {rt}::conv::dom_string(vm, &__v, false)?; match enums::{en}::parse(&__s) {{ Some(e) => e, None => return Ok(Value::Undefined) }} }}"
                            )
                        }
                        _ => {
                            *self.sink.borrow_mut() = Some(format!("{} {}", iface.name, a.name));
                            let conv = self.conv(&a.ty, "&__v");
                            *self.sink.borrow_mut() = None;
                            conv
                        }
                    };
                    let this_set = if a.is_static || is_namespace {
                        String::new()
                    } else {
                        format!("    let this = {};\n", self.this_expr(&iface))
                    };
                    let _ = writeln!(
                        natives,
                        "fn {fbase}_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {{\n{this_set}    let __v = c.arg(0);\n    let value = {conv};\n    <{} as {trait_name}>::{set_name}(vm{this_arg}, value)?;\n    Ok(Value::Undefined)\n}}",
                        self.cfg.imp
                    );
                    set_fn = format!("Some({fbase}_set)");
                } else if let Some(fwd) = a.ext_attrs.ident("PutForwards") {
                    let _ = writeln!(
                        natives,
                        "fn {fbase}_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {{\n    let _ = {};\n    {rt}::put_forwards(vm, &c.this, {}, {}, &c.arg(0))\n}}",
                        self.this_expr(&iface),
                        rust_str(&a.name),
                        rust_str(fwd)
                    );
                    set_fn = format!("Some({fbase}_set)");
                } else if a.ext_attrs.has("Replaceable") {
                    let _ = writeln!(
                        natives,
                        "fn {fbase}_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {{\n    {rt}::replaceable_set(vm, &c.this, {}, &c.arg(0))\n}}",
                        rust_str(&a.name)
                    );
                    set_fn = format!("Some({fbase}_set)");
                } else if a.ext_attrs.has("LegacyLenientSetter") {
                    let _ = writeln!(
                        natives,
                        "fn {fbase}_set(_vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {{ Ok(Value::Undefined) }}"
                    );
                    set_fn = format!("Some({fbase}_set)");
                } else {
                    set_fn = "None".into();
                }
            }
            let set_fn = if a.ext_attrs.has("CEReactions") && set_fn != "None" {
                let f = set_fn
                    .trim_start_matches("Some(")
                    .trim_end_matches(')')
                    .to_owned();
                let _ = writeln!(
                    natives,
                    "fn {f}__ce(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {{ {rt}::ce_reactions(vm, |vm| {f}(vm, c)) }}"
                );
                format!("Some({f}__ce)")
            } else {
                set_fn
            };
            let spec = format!(
                "{rt}::AttrSpec {{ name: {}, get: {get_fn}, set: {set_fn}, unforgeable: {unforgeable} }}",
                rust_str(&a.name)
            );
            if omit_attr {
                // Left off: see `Config::implemented`.
            } else if a.is_static {
                static_attr_specs.push(spec);
            } else {
                attr_specs.push(spec);
            }
            if a.stringifier {
                let _ = writeln!(
                    natives,
                    "fn {sn}__stringifier(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {{ {fbase}_get(vm, c) }}"
                );
            }
        }

        // Operations (grouped for overloads).
        let mut groups: BTreeMap<(String, bool), Vec<&Operation>> = BTreeMap::new();
        let mut group_order: Vec<(String, bool)> = Vec::new();
        let mut specials: Vec<&Operation> = Vec::new();
        let mut stringifier_op = members
            .iter()
            .any(|m| matches!(m, Member::Attribute(a) if a.stringifier));
        let mut bare_stringifier = false;
        for m in &members {
            match m {
                Member::Operation(o) => {
                    if !o.specials.is_empty() {
                        specials.push(o);
                    }
                    if o.stringifier && o.name.is_none() {
                        bare_stringifier = true;
                        continue;
                    }
                    if let Some(n) = &o.name {
                        let key = (n.clone(), o.is_static);
                        if !groups.contains_key(&key) {
                            group_order.push(key.clone());
                        }
                        groups.entry(key).or_default().push(o);
                    }
                }
                Member::Stringifier => bare_stringifier = true,
                _ => {}
            }
        }
        let mut op_specs: Vec<String> = Vec::new();
        let mut static_op_specs: Vec<String> = Vec::new();
        let mut unscopables: Vec<String> = Vec::new();
        for key in &group_order {
            let ops = &groups[key];
            let base = ident(&key.0);
            let mut overloads = Vec::new();
            for (k, o) in ops.iter().enumerate() {
                let method = if k == 0 {
                    base.clone()
                } else {
                    format!("{base}_{k}")
                };
                let r = self.rty(&o.ret);
                let tp = if o.is_static || is_namespace {
                    String::new()
                } else {
                    this_param.clone()
                };
                let _ = writeln!(
                    tr,
                    "    /// `{}.{}()`.\n    fn {method}(vm: &mut Vm{tp}{}) -> JsResult<{r}> {{ Err({rt}::not_implemented(vm, \"{}.{}\")) }}",
                    iface.name,
                    key.0,
                    self.arg_params(&o.args),
                    iface.name,
                    key.0
                );
                overloads.push(Overload {
                    args: &o.args,
                    ret: Some(&o.ret),
                    method,
                });
                if o.ext_attrs.has("Unscopable") && !unscopables.contains(&key.0) {
                    unscopables.push(key.0.clone());
                }
            }
            let fname = format!(
                "{sn}__{}{}",
                if key.1 { "static_" } else { "" },
                snake(&key.0)
            );
            let kind = if key.1 || is_namespace {
                CallKind::Static
            } else {
                CallKind::Regular
            };
            self.out.push_str(&natives);
            natives.clear();
            *self.sink.borrow_mut() = Some(format!("{} {}", iface.name, key.0));
            self.emit_dispatch(&iface, &fname, &trait_name, &overloads, kind);
            *self.sink.borrow_mut() = None;
            let length = overloads
                .iter()
                .map(|o| Self::required_count(o.args))
                .min()
                .unwrap_or(0);
            let unforgeable = ops.iter().any(|o| o.ext_attrs.has("LegacyUnforgeable"));
            let fname = if ops.iter().any(|o| o.ext_attrs.has("CEReactions")) {
                // `[CEReactions]`: custom element reactions run before the
                // operation returns.
                let _ = writeln!(
                    self.out,
                    "fn {fname}__ce(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {{ {rt}::ce_reactions(vm, |vm| {fname}(vm, c)) }}"
                );
                format!("{fname}__ce")
            } else {
                fname
            };
            let spec = format!(
                "{rt}::OpSpec {{ name: {}, f: {fname}, length: {length}, unforgeable: {unforgeable} }}",
                rust_str(&key.0)
            );
            if overloads
                .iter()
                .all(|o| self.unimplemented(&iface.name, &o.method))
            {
                self.omitted.push(format!("{}.{}", iface.name, key.0));
            } else if key.1 {
                static_op_specs.push(spec);
            } else {
                op_specs.push(spec);
            }
        }
        self.out.push_str(&natives);
        if bare_stringifier {
            let _ = writeln!(
                tr,
                "    /// The stringifier (`toString()`).\n    fn stringifier(vm: &mut Vm{this_param}) -> JsResult<String> {{ Err({rt}::not_implemented(vm, \"{}.toString\")) }}",
                iface.name
            );
            let _ = writeln!(
                self.out,
                "fn {sn}__stringifier(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {{ let this = {}; let __r = <{} as {trait_name}>::stringifier(vm, this)?; Ok({rt}::IntoJs::into_js(__r, vm)) }}",
                self.this_expr(&iface),
                self.cfg.imp
            );
            stringifier_op = true;
        }
        if stringifier_op {
            op_specs.push(format!(
                "{rt}::OpSpec {{ name: \"toString\", f: {sn}__stringifier, length: 0, unforgeable: false }}"
            ));
        }

        // Constructors.
        let ctors: Vec<&Vec<Argument>> = members
            .iter()
            .filter_map(|m| match m {
                Member::Constructor { args, ext_attrs } if !ext_attrs.has("HTMLConstructor") => {
                    Some(args)
                }
                _ => None,
            })
            .collect();
        let html_constructor = members.iter().any(|m| {
            matches!(m, Member::Constructor { ext_attrs, .. } if ext_attrs.has("HTMLConstructor"))
        });
        let ctor_field;
        let ctor_length;
        if ctors.is_empty() && html_constructor {
            // `[HTMLConstructor]`: the HTML element constructor algorithm
            // (custom elements), implemented by the runtime.
            let _ = writeln!(
                self.out,
                "fn {sn}__html_constructor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {{ {rt}::html_constructor(vm, c, &{up}_SPEC) }}"
            );
            ctor_field = format!("Some({sn}__html_constructor)");
            ctor_length = 0;
        } else if ctors.is_empty() {
            ctor_field = "None".to_owned();
            ctor_length = 0;
        } else {
            let mut overloads = Vec::new();
            for (k, args) in ctors.iter().enumerate() {
                let method = if k == 0 {
                    "constructor".to_owned()
                } else {
                    format!("constructor_{k}")
                };
                let event_ctor = self.is_event_subclass(&iface.name)
                    && args.len() == 2
                    && matches!(self.norm(&args[0].ty).kind, TypeKind::DomString)
                    && matches!(&self.norm(&args[1].ty).kind, TypeKind::Named(n) if self.m.named_kind(n) == NamedKind::Dictionary);
                let body = if event_ctor {
                    format!(
                        "let __init = {rt}::IntoJs::into_js({}, vm); {rt}::events::construct(vm, proto, &{up}_CLASS, {}, __init)",
                        ident(&args[1].name),
                        ident(&args[0].name)
                    )
                } else {
                    format!("Err({rt}::not_implemented(vm, \"new {}\"))", iface.name)
                };
                let _ = writeln!(
                    tr,
                    "    /// `new {}()`: creates the object with prototype `proto`.\n    fn {method}(vm: &mut Vm, proto: ObjRef{}) -> JsResult<ObjRef> {{ {body} }}",
                    iface.name,
                    self.arg_params(args),
                );
                overloads.push(Overload {
                    args,
                    ret: None,
                    method,
                });
            }
            ctor_length = overloads
                .iter()
                .map(|o| Self::required_count(o.args))
                .min()
                .unwrap_or(0);
            let fname = format!("{sn}__constructor");
            self.emit_dispatch(
                &iface,
                &fname,
                &trait_name,
                &overloads,
                CallKind::Constructor,
            );
            ctor_field = format!("Some({fname})");
        }

        // Special operations (legacy platform object).
        let has = |s: Special, named: bool| {
            specials.iter().any(|o| {
                o.specials.contains(&s)
                    && o.args.first().is_some_and(|a| {
                        let t = self.norm(&a.ty);
                        matches!(t.kind, TypeKind::DomString | TypeKind::UsvString) == named
                    })
            })
        };
        // Special operations are inherited: an interface that declares only
        // a named getter still supports the indexed properties of its
        // ancestors (`HTMLFormControlsCollection` → `HTMLCollection`).
        let mut inherited: Vec<&Operation> = Vec::new();
        // ([LegacyUnenumerableNamedProperties] applies to derived
        // interfaces too.)
        let mut unenumerable_names = iface.ext_attrs.has("LegacyUnenumerableNamedProperties");
        let mut parent = iface.inherits.clone();
        while let Some(p) = parent {
            let Some(pi) = self.m.interfaces.get(&p) else {
                break;
            };
            unenumerable_names |= pi.ext_attrs.has("LegacyUnenumerableNamedProperties");
            for (m, _) in &pi.members {
                if let Member::Operation(o) = m
                    && !o.specials.is_empty()
                {
                    inherited.push(o);
                }
            }
            parent = pi.inherits.clone();
        }
        let has_in = |ops: &[&Operation], s: Special, named: bool| {
            ops.iter().any(|o| {
                o.specials.contains(&s)
                    && o.args.first().is_some_and(|a| {
                        let t = self.norm(&a.ty);
                        matches!(t.kind, TypeKind::DomString | TypeKind::UsvString) == named
                    })
            })
        };
        let own_legacy = has(Special::Getter, false) || has(Special::Getter, true);
        let has =
            |s: Special, named: bool| has(s, named) || (own_legacy && has_in(&inherited, s, named));
        let indexed_getter = has(Special::Getter, false);
        let named_getter = has(Special::Getter, true);
        let indexed_setter = has(Special::Setter, false);
        let named_setter = has(Special::Setter, true);
        let named_deleter = has(Special::Deleter, true);
        // `[Global]` interfaces expose named properties through a separate
        // named properties object, not as a legacy platform object.
        let legacy = (indexed_getter || named_getter) && !iface.ext_attrs.has("Global");
        if legacy {
            let tp = this_param.clone();
            let _ = writeln!(
                tr,
                "    /// Number of supported property indices (indexed getter).\n    fn indexed_len(vm: &mut Vm{tp}) -> JsResult<u32> {{ Ok(0) }}"
            );
            let _ = writeln!(
                tr,
                "    /// The indexed getter (`None` = not a supported index).\n    fn indexed_get(vm: &mut Vm{tp}, index: u32) -> JsResult<Option<Value>> {{ Ok(None) }}"
            );
            let _ = writeln!(
                tr,
                "    /// The indexed setter.\n    fn indexed_set(vm: &mut Vm{tp}, index: u32, value: &Value) -> JsResult<()> {{ Ok(()) }}"
            );
            let _ = writeln!(
                tr,
                "    /// The supported property names (named getter).\n    fn supported_names(vm: &mut Vm{tp}) -> JsResult<Vec<String>> {{ Ok(Vec::new()) }}"
            );
            let _ = writeln!(
                tr,
                "    /// The named getter (`None` = not a supported name).\n    fn named_get(vm: &mut Vm{tp}, name: &str) -> JsResult<Option<Value>> {{ Ok(None) }}"
            );
            let _ = writeln!(
                tr,
                "    /// The named setter.\n    fn named_set(vm: &mut Vm{tp}, name: &str, value: &Value) -> JsResult<()> {{ Ok(()) }}"
            );
            let _ = writeln!(
                tr,
                "    /// The named deleter; returns false if deletion failed.\n    fn named_delete(vm: &mut Vm{tp}, name: &str) -> JsResult<bool> {{ Ok(true) }}"
            );
            let imp = self.cfg.imp.clone();
            let tf = self.this_from_obj(&iface);
            let opt = |b: bool, f: &str| {
                if b {
                    format!("Some({f})")
                } else {
                    "None".into()
                }
            };
            let _ = writeln!(
                self.out,
                "fn {sn}__l_ilen(vm: &mut Vm, o: ObjRef) -> JsResult<u32> {{ let this = {tf}; <{imp} as {trait_name}>::indexed_len(vm, this) }}
fn {sn}__l_iget(vm: &mut Vm, o: ObjRef, i: u32) -> JsResult<Option<Value>> {{ let this = {tf}; <{imp} as {trait_name}>::indexed_get(vm, this, i) }}
fn {sn}__l_iset(vm: &mut Vm, o: ObjRef, i: u32, v: &Value) -> JsResult<()> {{ let this = {tf}; <{imp} as {trait_name}>::indexed_set(vm, this, i, v) }}
fn {sn}__l_names(vm: &mut Vm, o: ObjRef) -> JsResult<Vec<String>> {{ let this = {tf}; <{imp} as {trait_name}>::supported_names(vm, this) }}
fn {sn}__l_nget(vm: &mut Vm, o: ObjRef, n: &str) -> JsResult<Option<Value>> {{ let this = {tf}; <{imp} as {trait_name}>::named_get(vm, this, n) }}
fn {sn}__l_nset(vm: &mut Vm, o: ObjRef, n: &str, v: &Value) -> JsResult<()> {{ let this = {tf}; <{imp} as {trait_name}>::named_set(vm, this, n, v) }}
fn {sn}__l_ndel(vm: &mut Vm, o: ObjRef, n: &str) -> JsResult<bool> {{ let this = {tf}; <{imp} as {trait_name}>::named_delete(vm, this, n) }}
static {up}_LEGACY: {rt}::legacy::LegacyOps = {rt}::legacy::LegacyOps {{
    indexed_len: {},
    indexed_get: {},
    indexed_set: {},
    supported_names: {},
    named_get: {},
    named_set: {},
    named_delete: {},
    unenumerable_names: {},
    override_builtins: {},
}};
fn {sn}__x_get_own(vm: &mut Vm, o: ObjRef, k: &PropertyKey, ignore_named: bool) -> JsResult<Option<PropertyDescriptor>> {{ {rt}::legacy::get_own(vm, o, k, ignore_named, &{up}_LEGACY) }}
fn {sn}__x_define_own(vm: &mut Vm, o: ObjRef, k: &PropertyKey, d: &PropertyDescriptor) -> JsResult<Option<bool>> {{ {rt}::legacy::define_own(vm, o, k, d, &{up}_LEGACY) }}
fn {sn}__x_set(vm: &mut Vm, o: ObjRef, k: &PropertyKey, v: &Value) -> JsResult<Option<bool>> {{ {rt}::legacy::set(vm, o, k, v, &{up}_LEGACY) }}
fn {sn}__x_delete(vm: &mut Vm, o: ObjRef, k: &PropertyKey) -> JsResult<Option<bool>> {{ {rt}::legacy::delete(vm, o, k, &{up}_LEGACY) }}
fn {sn}__x_own_keys(vm: &mut Vm, o: ObjRef) -> JsResult<Vec<PropertyKey>> {{ {rt}::legacy::own_keys(vm, o, &{up}_LEGACY) }}
/// What the hooks of `{}` do with string keys (for the engine's inline caches).
const {up}_NAMED: {rt}::HostNamed = {rt}::HostNamed::{};",
                opt(indexed_getter, &format!("{sn}__l_ilen")),
                opt(indexed_getter, &format!("{sn}__l_iget")),
                opt(indexed_setter, &format!("{sn}__l_iset")),
                opt(named_getter, &format!("{sn}__l_names")),
                opt(named_getter, &format!("{sn}__l_nget")),
                opt(named_setter, &format!("{sn}__l_nset")),
                opt(named_deleter, &format!("{sn}__l_ndel")),
                unenumerable_names,
                iface.ext_attrs.has("LegacyOverrideBuiltIns"),
                iface.name,
                // What `rt::legacy` does with these hooks: a named setter
                // takes every string key; a named getter is asked after
                // the prototype chain unless the interface overrides
                // built-ins.
                if named_setter {
                    "Opaque"
                } else if !named_getter {
                    "Ordinary"
                } else if iface.ext_attrs.has("LegacyOverrideBuiltIns") {
                    "Override"
                } else {
                    "Fallback"
                },
            );
        }

        // Iterable declarations.
        let mut iterable = "None".to_owned();
        for m in &members {
            match m {
                Member::Iterable {
                    key: None,
                    is_async: false,
                    ..
                } => iterable = format!("{rt}::Iterable::Indexed"),
                Member::Iterable {
                    key: Some(_),
                    is_async: false,
                    ..
                } => {
                    let _ = writeln!(
                        tr,
                        "    /// The value pairs to iterate (pair iterator).\n    fn iterable_entries(vm: &mut Vm{this_param}) -> JsResult<Vec<(Value, Value)>> {{ Err({rt}::not_implemented(vm, \"{}[Symbol.iterator]\")) }}",
                        iface.name
                    );
                    let _ = writeln!(
                        self.out,
                        "fn {sn}__pairs(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Vec<(Value, Value)>> {{ let this = {}; <{} as {trait_name}>::iterable_entries(vm, this) }}
fn {sn}__entries(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {{ let p = {sn}__pairs(vm, c)?; Ok({rt}::make_pair_iterator(vm, p, {rt}::IterKind::Entries)) }}
fn {sn}__keys(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {{ let p = {sn}__pairs(vm, c)?; Ok({rt}::make_pair_iterator(vm, p, {rt}::IterKind::Keys)) }}
fn {sn}__values(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {{ let p = {sn}__pairs(vm, c)?; Ok({rt}::make_pair_iterator(vm, p, {rt}::IterKind::Values)) }}
fn {sn}__for_each(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {{ let p = {sn}__pairs(vm, c)?; {rt}::pair_for_each(vm, c, p) }}",
                        self.this_expr(&iface),
                        self.cfg.imp
                    );
                    iterable = format!(
                        "{rt}::Iterable::Pairs {{ entries: {sn}__entries, keys: {sn}__keys, values: {sn}__values, for_each: {sn}__for_each }}"
                    );
                }
                _ => {}
            }
        }
        if iterable == "None" && indexed_getter {
            iterable = format!("{rt}::Iterable::IndexedSymbolOnly");
        }
        if iterable == "None" {
            iterable = format!("{rt}::Iterable::None");
        }

        let _ = writeln!(tr, "}}");
        self.out.push_str(&tr);

        // Constants.
        let mut consts = Vec::new();
        for m in &members {
            if let Member::Const { name, value, .. } = m {
                let v = match value {
                    DefaultValue::Integer(i) => *i as f64,
                    DefaultValue::Float(f) => *f,
                    DefaultValue::Bool(b) => f64::from(u8::from(*b)),
                    _ => continue,
                };
                consts.push(format!("({}, {v:?})", rust_str(name)));
            }
        }

        // Class and spec.
        let parent_class = iface
            .inherits
            .as_ref()
            .filter(|p| self.selected.contains(*p))
            .map(|p| format!("Some(&{}_CLASS)", upper(p)))
            .unwrap_or_else(|| "None".into());
        // An interface without its own getters inherits the legacy platform
        // object behaviour of its nearest ancestor that has them
        // (`HTMLOptionsCollection` → `HTMLCollection`, `RadioNodeList` →
        // `NodeList`).
        let exotic_of = if legacy {
            Some((sn.clone(), up.clone()))
        } else {
            let mut parent = iface.inherits.clone();
            let mut found = None;
            while let Some(p) = parent.filter(|p| self.selected.contains(p)) {
                let Some(pi) = self.m.interfaces.get(&p) else {
                    break;
                };
                let getter = pi.members.iter().any(|(m, _)| {
                    matches!(m, Member::Operation(o) if o.specials.contains(&Special::Getter))
                });
                if getter && !pi.ext_attrs.has("Global") {
                    found = Some((snake(&p), upper(&p)));
                    break;
                }
                parent = pi.inherits.clone();
            }
            found
        };
        let exotic = match exotic_of {
            Some((esn, eup)) => format!(
                "Some({rt}::HostExotic {{ get_own: {esn}__x_get_own, define_own: {esn}__x_define_own, set: {esn}__x_set, delete: {esn}__x_delete, own_keys: {esn}__x_own_keys, prevent_extensions_fails: true, named: {eup}_NAMED }})"
            ),
            None => "None".into(),
        };
        let _ = writeln!(
            self.out,
            "/// Host class of `{0}` objects.\npub static {up}_CLASS: {rt}::HostClass = {rt}::HostClass {{ name: {1}, parent: {parent_class}, exotic: {exotic} }};",
            iface.name,
            rust_str(&iface.name)
        );
        let parent_spec = iface
            .inherits
            .as_ref()
            .filter(|p| self.selected.contains(*p))
            .map(|p| format!("Some(&{}_SPEC)", upper(p)))
            .unwrap_or_else(|| "None".into());
        let aliases: Vec<String> = match iface
            .ext_attrs
            .get_attr("LegacyWindowAlias")
            .map(|a| &a.value)
        {
            Some(ExtAttrValue::Ident(s)) => vec![rust_str(s)],
            Some(ExtAttrValue::IdentList(l)) => l.iter().map(|s| rust_str(s)).collect(),
            _ => Vec::new(),
        };
        let kind = if is_namespace {
            "Namespace"
        } else if is_callback {
            "CallbackInterface"
        } else {
            "Interface"
        };
        let _ = writeln!(
            self.out,
            "/// Interface description of `{name}`.
pub static {up}_SPEC: {rt}::InterfaceSpec = {rt}::InterfaceSpec {{
    name: {qname},
    kind: {rt}::SpecKind::{kind},
    class: &{up}_CLASS,
    parent: {parent_spec},
    proto_key: {pkey},
    ctor_key: {ckey},
    constructor: {ctor_field},
    ctor_length: {ctor_length},
    constants: &[{consts}],
    attributes: &[{attrs}],
    operations: &[{ops}],
    static_attributes: &[{sattrs}],
    static_operations: &[{sops}],
    iterable: {iterable},
    global: {global},
    no_interface_object: {nio},
    aliases: &[{aliases}],
    unscopables: &[{unscopables}],
}};",
            name = iface.name,
            qname = rust_str(&iface.name),
            pkey = rust_str(&format!("%{}.prototype%", iface.name)),
            ckey = rust_str(&format!("%{}%", iface.name)),
            consts = consts.join(", "),
            attrs = attr_specs.join(",\n        "),
            ops = op_specs.join(",\n        "),
            sattrs = static_attr_specs.join(",\n        "),
            sops = static_op_specs.join(",\n        "),
            global = iface.ext_attrs.has("Global"),
            nio = iface.ext_attrs.has("LegacyNoInterfaceObject"),
            aliases = aliases.join(", "),
            unscopables = unscopables
                .iter()
                .map(|u| rust_str(u))
                .collect::<Vec<_>>()
                .join(", "),
        );
    }

    /// Default getter / setter bodies for a `[Reflect]` attribute.
    fn reflect_bodies(
        &self,
        ty: &Type,
        content: &str,
        ext: &[ExtAttr],
    ) -> (Option<String>, Option<String>) {
        let t = self.norm(ty);
        let rt = &self.cfg.rt;
        let c = rust_str(content);
        let default = ext.get_attr("ReflectDefault").and_then(|d| match &d.value {
            ExtAttrValue::Literal(l) | ExtAttrValue::Ident(l) => Some(l.clone()),
            _ => None,
        });
        let num = |d: &str| default.clone().unwrap_or_else(|| d.to_owned());
        match (&t.kind, t.nullable) {
            (TypeKind::DomString | TypeKind::UsvString, false) => (
                Some(format!("Ok({rt}::reflect::get_string(vm, this, {c}))")),
                Some(format!("{rt}::reflect::set_string(vm, this, {c}, &value)")),
            ),
            (TypeKind::DomString, true) => (
                Some(format!(
                    "Ok({rt}::reflect::get_nullable_string(vm, this, {c}))"
                )),
                Some(format!(
                    "{rt}::reflect::set_nullable_string(vm, this, {c}, value.as_deref())"
                )),
            ),
            (TypeKind::Boolean, false) => (
                Some(format!("Ok({rt}::reflect::get_bool(vm, this, {c}))")),
                Some(format!("{rt}::reflect::set_bool(vm, this, {c}, value)")),
            ),
            // Limited to only non-negative numbers (`maxLength`).
            (TypeKind::Integer(IntKind::Long), false) if ext.has("ReflectNonNegative") => (
                Some(format!(
                    "Ok({rt}::reflect::get_long_non_negative(vm, this, {c}, {}))",
                    num("-1")
                )),
                Some(format!(
                    "{rt}::reflect::set_long_non_negative(vm, this, {c}, value)"
                )),
            ),
            (TypeKind::Integer(IntKind::Long), false) => (
                Some(format!(
                    "Ok({rt}::reflect::get_long(vm, this, {c}, {}))",
                    num("0")
                )),
                Some(format!("{rt}::reflect::set_long(vm, this, {c}, value)")),
            ),
            // Optionally limited to only positive numbers (with fallback)
            // or clamped to a range (`[ReflectRange=(min, max)]`).
            (TypeKind::Integer(IntKind::UnsignedLong), false) => {
                let positive = ext.has("ReflectPositive");
                let minimum = if positive || ext.has("ReflectPositiveWithFallback") {
                    "1"
                } else {
                    "0"
                };
                let range = ext.get_attr("ReflectRange").and_then(|r| match &r.value {
                    ExtAttrValue::IdentList(l) if l.len() == 2 => {
                        Some((l[0].clone(), l[1].clone()))
                    }
                    _ => None,
                });
                let (min, max, clamped) = match &range {
                    Some((lo, hi)) => (lo.as_str(), hi.as_str(), true),
                    None => (minimum, "u32::MAX", false),
                };
                let default = default
                    .as_ref()
                    .map_or_else(|| "None".to_owned(), |d| format!("Some({d})"));
                (
                    Some(format!(
                        "Ok({rt}::reflect::get_unsigned_long_limited(vm, this, {c}, {min}, {max}, {default}, {clamped}))"
                    )),
                    Some(format!(
                        "{rt}::reflect::set_unsigned_long_limited(vm, this, {c}, value, {minimum}, {default}, {positive})"
                    )),
                )
            }
            // Limited to only positive numbers (`HTMLProgressElement.max`).
            (TypeKind::Float { .. }, false) if ext.has("ReflectPositive") => (
                Some(format!(
                    "Ok({rt}::reflect::get_double_positive(vm, this, {c}, {} as f64))",
                    num("0.0")
                )),
                Some(format!(
                    "{rt}::reflect::set_double_positive(vm, this, {c}, value)"
                )),
            ),
            (TypeKind::Float { .. }, false) => (
                Some(format!(
                    "Ok({rt}::reflect::get_double(vm, this, {c}, {} as f64))",
                    num("0.0")
                )),
                Some(format!("{rt}::reflect::set_double(vm, this, {c}, value)")),
            ),
            (TypeKind::Named(n), false) if n == "DOMTokenList" => (
                Some(format!("{rt}::reflect::token_list(vm, this, {c})")),
                None,
            ),
            _ => (None, None),
        }
    }

    fn emit_dictionaries(&mut self) {
        let rt = self.cfg.rt.clone();
        let mut s = String::new();
        let _ = writeln!(
            s,
            "/// Generated WebIDL dictionaries.\npub mod dicts {{\n    #![allow(unused_imports, clippy::all)]\n    use super::*;"
        );
        for name in self.dicts.clone() {
            let chain: Vec<DictionaryMember> = self
                .m
                .dict_chain(&name)
                .iter()
                .flat_map(|d| {
                    let mut ms = d.members.clone();
                    ms.sort_by(|a, b| a.name.cmp(&b.name));
                    ms
                })
                .filter(|mm| self.supported(&mm.ty))
                .collect();
            let _ = writeln!(
                s,
                "    /// The `{name}` dictionary.\n    #[derive(Debug, Clone)]\n    pub struct {name} {{"
            );
            let mut fields = Vec::new();
            for mm in &chain {
                let f = ident(&mm.name);
                let r = self.rty(&mm.ty);
                let n = self.norm(&mm.ty);
                let ty = if mm.required || mm.default.is_some() || (r == "Value" && !n.nullable) {
                    r
                } else {
                    format!("Option<{r}>")
                };
                let _ = writeln!(s, "        /// `{}`\n        pub {f}: {ty},", mm.name);
                fields.push((mm, f, ty));
            }
            let _ = writeln!(s, "    }}");
            let _ = writeln!(
                s,
                "    impl {name} {{\n        /// Converts a JS value to this dictionary (WebIDL §3.2.18).\n        pub fn from_js(vm: &mut Vm, v: &Value) -> JsResult<Self> {{"
            );
            let _ = writeln!(
                s,
                "            let __obj = match v {{ Value::Undefined | Value::Null => None, Value::Object(o) => Some(*o), _ => return Err({rt}::type_error(vm, \"Failed to convert value to '{name}': not an object.\")) }};"
            );
            for (mm, f, ty) in &fields {
                let getv = format!(
                    "{{ let __v = match __obj {{ Some(o) => vm.get_prop(o, {})?, None => Value::Undefined }}; vm.root(&__v); __v }}",
                    rust_str(&mm.name)
                );
                let conv = self.conv(&mm.ty, "&__v");
                let body = if mm.required {
                    format!(
                        "if __v.is_undefined() {{ return Err({rt}::type_error(vm, \"Failed to read the '{}' property from '{name}': Required member is undefined.\")); }} {conv}",
                        mm.name
                    )
                } else if let Some(d) = &mm.default {
                    format!(
                        "let __d; let __v: &Value = if __v.is_undefined() {{ __d = {}; &__d }} else {{ &__v }}; {}",
                        self.default_js(d),
                        self.conv(&mm.ty, "__v")
                    )
                } else if ty.starts_with("Option<") {
                    format!("if __v.is_undefined() {{ None }} else {{ Some({conv}) }}")
                } else {
                    conv
                };
                let _ = writeln!(s, "            let {f} = {{ let __v = {getv}; {body} }};");
            }
            let names: Vec<&str> = fields.iter().map(|(_, f, _)| f.as_str()).collect();
            let _ = writeln!(
                s,
                "            Ok(Self {{ {} }})\n        }}\n    }}",
                names.join(", ")
            );
            // IntoJs
            let _ = writeln!(
                s,
                "    impl {rt}::IntoJs for {name} {{\n        fn into_js(self, vm: &mut Vm) -> Value {{\n            let o = vm.new_object();"
            );
            for (mm, f, _) in &fields {
                let _ = writeln!(
                    s,
                    "            {{ let v = {rt}::IntoJs::into_js(self.{f}, vm); {rt}::define_data(vm, o, {}, v); }}",
                    rust_str(&mm.name)
                );
            }
            let _ = writeln!(s, "            Value::Object(o)\n        }}\n    }}");
        }
        let _ = writeln!(s, "}}");
        self.out.push_str(&s);
    }

    fn emit_enums(&mut self) {
        let rt = self.cfg.rt.clone();
        let mut s = String::new();
        let _ = writeln!(
            s,
            "/// Generated WebIDL enumerations.\npub mod enums {{\n    #![allow(unused_imports, clippy::all)]\n    use super::*;"
        );
        for name in &self.enums {
            let values = &self.m.enums[name];
            let _ = writeln!(
                s,
                "    /// The `{name}` enumeration.\n    #[derive(Debug, Clone, Copy, PartialEq, Eq)]\n    pub enum {name} {{"
            );
            let mut variants = Vec::new();
            for v in values {
                let mut var = camel(v);
                while variants.iter().any(|(x, _): &(String, &String)| *x == var) {
                    var.push('_');
                }
                let _ = writeln!(s, "        /// `{v:?}`\n        {var},");
                variants.push((var, v));
            }
            let _ = writeln!(s, "    }}");
            let _ = writeln!(
                s,
                "    impl {name} {{\n        /// Parses an enumeration value.\n        pub fn parse(s: &str) -> Option<Self> {{\n            match s {{"
            );
            for (var, v) in &variants {
                let _ = writeln!(s, "                {} => Some(Self::{var}),", rust_str(v));
            }
            let _ = writeln!(s, "                _ => None,\n            }}\n        }}");
            let _ = writeln!(
                s,
                "        /// The enumeration value.\n        pub fn as_str(self) -> &'static str {{\n            match self {{"
            );
            for (var, v) in &variants {
                let _ = writeln!(s, "                Self::{var} => {},", rust_str(v));
            }
            let _ = writeln!(s, "            }}\n        }}");
            let _ = writeln!(
                s,
                "        /// Converts a JS value (ToString, then must be a valid value).\n        pub fn from_js(vm: &mut Vm, v: &Value) -> JsResult<Self> {{\n            let s = {rt}::conv::dom_string(vm, v, false)?;\n            match Self::parse(&s) {{ Some(e) => Ok(e), None => Err({rt}::type_error(vm, &format!(\"The provided value '{{s}}' is not a valid enum value of type {name}.\"))) }}\n        }}\n    }}"
            );
            let _ = writeln!(
                s,
                "    impl {rt}::IntoJs for {name} {{\n        fn into_js(self, _vm: &mut Vm) -> Value {{ Value::str(self.as_str()) }}\n    }}"
            );
        }
        let _ = writeln!(s, "}}");
        self.out.push_str(&s);
    }

    fn emit_unions(&mut self) {
        let rt = self.cfg.rt.clone();
        let mut s = String::new();
        let _ = writeln!(
            s,
            "/// Generated WebIDL union types.\npub mod unions {{\n    #![allow(unused_imports, clippy::all)]\n    use super::*;"
        );
        for (name, members) in self.unions.clone() {
            let _ = writeln!(
                s,
                "    /// A WebIDL union value.\n    #[derive(Debug, Clone)]\n    pub enum {name} {{"
            );
            let mut variants: Vec<(String, Type)> = Vec::new();
            for m in &members {
                let mut vname = self.type_name(m);
                if vname.is_empty() {
                    vname = "Value".into();
                }
                let r = self.rty(m);
                let _ = writeln!(s, "        /// `{vname}`\n        {vname}({r}),");
                variants.push((vname, m.clone()));
            }
            let _ = writeln!(s, "    }}");
            let _ = writeln!(
                s,
                "    impl {name} {{\n        /// Converts a JS value (WebIDL §3.2.24, simplified).\n        pub fn from_js(vm: &mut Vm, v: &Value) -> JsResult<Self> {{"
            );
            let cat = |t: &Type| -> &'static str {
                match &t.kind {
                    TypeKind::Named(n) => match self.m.named_kind(n) {
                        NamedKind::Interface(_) => "iface",
                        NamedKind::Dictionary => "dict",
                        NamedKind::Callback => "callback",
                        NamedKind::CallbackInterface => "cbiface",
                        NamedKind::Enum => "string",
                        NamedKind::Unknown => "object",
                    },
                    TypeKind::Object => "object",
                    TypeKind::Sequence(_)
                    | TypeKind::FrozenArray(_)
                    | TypeKind::ObservableArray(_) => "seq",
                    TypeKind::Record(..) => "record",
                    TypeKind::Boolean => "bool",
                    TypeKind::Integer(_) | TypeKind::Float { .. } => "num",
                    TypeKind::DomString | TypeKind::UsvString | TypeKind::ByteString => "string",
                    TypeKind::Undefined => "undefined",
                    TypeKind::BigInt => "bigint",
                    _ => "object",
                }
            };
            let find = |c: &str| variants.iter().find(|(_, t)| cat(t) == c);
            if let Some((vn, _)) = find("undefined") {
                let _ = writeln!(
                    s,
                    "            if v.is_undefined() {{ return Ok(Self::{vn}(())); }}"
                );
            }
            if let Some((vn, t)) = find("dict") {
                let _ = writeln!(
                    s,
                    "            if v.is_nullish() {{ return Ok(Self::{vn}({})); }}",
                    self.conv(t, "v")
                );
            }
            let _ = writeln!(s, "            if let Value::Object(__o) = v {{");
            for (vn, t) in variants.iter().filter(|(_, t)| cat(t) == "iface") {
                if let TypeKind::Named(i) = &t.kind {
                    let _ = writeln!(
                        s,
                        "                if {rt}::implements(vm, *__o, &{}_CLASS) {{ return Ok(Self::{vn}({})); }}",
                        upper(i),
                        self.conv(t, "v")
                    );
                }
            }
            if let Some((vn, _)) = find("callback") {
                let _ = writeln!(
                    s,
                    "                if vm.is_callable(v) {{ return Ok(Self::{vn}(v.clone())); }}"
                );
            }
            if let Some((vn, t)) = find("seq") {
                let _ = writeln!(
                    s,
                    "                if {rt}::conv::has_iterator(vm, v)? {{ return Ok(Self::{vn}({})); }}",
                    self.conv(t, "v")
                );
            }
            for c in ["dict", "record", "cbiface"] {
                if let Some((vn, t)) = find(c) {
                    let _ = writeln!(
                        s,
                        "                return Ok(Self::{vn}({}));",
                        self.conv(t, "v")
                    );
                }
            }
            if let Some((vn, _)) = find("object") {
                let _ = writeln!(s, "                return Ok(Self::{vn}(*__o));");
            }
            let _ = writeln!(s, "            }}");
            if let Some((vn, _)) = find("bool") {
                let _ = writeln!(
                    s,
                    "            if let Value::Bool(b) = v {{ return Ok(Self::{vn}(*b)); }}"
                );
            }
            if let Some((vn, t)) = find("num") {
                let _ = writeln!(
                    s,
                    "            if let Value::Number(_) = v {{ return Ok(Self::{vn}({})); }}",
                    self.conv(t, "v")
                );
            }
            if let Some((vn, t)) = find("string") {
                let _ = writeln!(
                    s,
                    "            return Ok(Self::{vn}({}));",
                    self.conv(t, "v")
                );
            } else if let Some((vn, t)) = find("num") {
                let _ = writeln!(
                    s,
                    "            return Ok(Self::{vn}({}));",
                    self.conv(t, "v")
                );
            } else if let Some((vn, _)) = find("bool") {
                let _ = writeln!(s, "            return Ok(Self::{vn}(v.to_boolean()));");
            } else {
                let _ = writeln!(
                    s,
                    "            #[allow(unreachable_code)] Err({rt}::type_error(vm, \"The provided value is not of type '{name}'.\"))"
                );
            }
            let _ = writeln!(s, "        }}\n    }}");
            let _ = writeln!(
                s,
                "    impl {rt}::IntoJs for {name} {{\n        fn into_js(self, vm: &mut Vm) -> Value {{\n            match self {{"
            );
            for (vn, _) in &variants {
                let _ = writeln!(
                    s,
                    "                Self::{vn}(x) => {rt}::IntoJs::into_js(x, vm),"
                );
            }
            let _ = writeln!(s, "            }}\n        }}\n    }}");
        }
        let _ = writeln!(s, "}}");
        self.out.push_str(&s);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallKind {
    Regular,
    Static,
    Constructor,
}

/// Generates the binding glue for the interfaces selected by `cfg`.
pub fn generate(model: &Model, cfg: &Config) -> Result<String, String> {
    let mut g = Gen {
        m: model,
        cfg,
        selected: BTreeSet::new(),
        order: Vec::new(),
        unions: BTreeMap::new(),
        dicts: BTreeSet::new(),
        enums: BTreeSet::new(),
        out: String::new(),
        warnings: Vec::new(),
        omitted: Vec::new(),
        sink: std::cell::RefCell::new(None),
    };
    g.select()?;
    let rt = cfg.rt.clone();
    g.w("// @generated by rustomium-webidl-codegen from resources/webidl/*.webidl. Do not edit.");
    g.w(&format!(
        "#[allow(unused_imports)]\nuse {rt}::{{CallCtx, JsResult, NodeId, ObjRef, PropertyDescriptor, PropertyKey, Value, Vm}};"
    ));
    for name in g.order.clone() {
        g.emit_interface(&name);
    }
    g.emit_dictionaries();
    g.emit_enums();
    g.emit_unions();
    let specs: Vec<String> = g
        .order
        .iter()
        .map(|n| format!("&{}_SPEC", upper(n)))
        .collect();
    let _ = writeln!(
        g.out,
        "/// Every generated interface, parents before children.\npub static INTERFACES: &[&{rt}::InterfaceSpec] = &[{}];",
        specs.join(", ")
    );
    for w in &g.warnings {
        let _ = writeln!(g.out, "// warning: {w}");
    }
    for o in &g.omitted {
        let _ = writeln!(g.out, "// omitted: {o}");
    }
    Ok(g.out)
}
