//! The WebIDL abstract syntax tree.
//!
//! <https://webidl.spec.whatwg.org/#idl-grammar>

/// An extended attribute, e.g. `[Exposed=Window]` or `[Reflect]`.
///
/// <https://webidl.spec.whatwg.org/#idl-extended-attributes>
#[derive(Debug, Clone, PartialEq)]
pub struct ExtAttr {
    /// The attribute name.
    pub name: String,
    /// Its value form.
    pub value: ExtAttrValue,
}

/// The value forms of an extended attribute.
#[derive(Debug, Clone, PartialEq)]
pub enum ExtAttrValue {
    /// `[A]`
    None,
    /// `[A=B]`
    Ident(String),
    /// `[A=(B,C)]`
    IdentList(Vec<String>),
    /// `[A="s"]`
    String(String),
    /// `[A=*]`
    Wildcard,
    /// `[A(args)]`
    ArgList(Vec<Argument>),
    /// `[A=B(args)]`
    NamedArgList(String, Vec<Argument>),
    /// `[A=1]` and other literal values.
    Literal(String),
}

/// Helpers over a list of extended attributes.
pub trait ExtAttrs {
    /// The attribute named `name`.
    fn get_attr(&self, name: &str) -> Option<&ExtAttr>;
    /// Whether an attribute named `name` is present.
    fn has(&self, name: &str) -> bool {
        self.get_attr(name).is_some()
    }
    /// The identifier value of `[name=Value]`.
    fn ident(&self, name: &str) -> Option<&str> {
        match &self.get_attr(name)?.value {
            ExtAttrValue::Ident(s) | ExtAttrValue::String(s) => Some(s),
            _ => None,
        }
    }
}

impl ExtAttrs for [ExtAttr] {
    fn get_attr(&self, name: &str) -> Option<&ExtAttr> {
        self.iter().find(|a| a.name == name)
    }
}

impl ExtAttrs for Vec<ExtAttr> {
    fn get_attr(&self, name: &str) -> Option<&ExtAttr> {
        self.iter().find(|a| a.name == name)
    }
}

/// Integer types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntKind {
    /// `byte`
    Byte,
    /// `octet`
    Octet,
    /// `short`
    Short,
    /// `unsigned short`
    UnsignedShort,
    /// `long`
    Long,
    /// `unsigned long`
    UnsignedLong,
    /// `long long`
    LongLong,
    /// `unsigned long long`
    UnsignedLongLong,
}

/// A WebIDL type.
#[derive(Debug, Clone, PartialEq)]
pub struct Type {
    /// What kind of type.
    pub kind: TypeKind,
    /// `T?`
    pub nullable: bool,
    /// Extended attributes applying to the type (`[EnforceRange] long`).
    pub ext_attrs: Vec<ExtAttr>,
}

impl Type {
    /// A non-nullable type without extended attributes.
    pub fn new(kind: TypeKind) -> Type {
        Type {
            kind,
            nullable: false,
            ext_attrs: Vec::new(),
        }
    }
}

/// Type kinds.
#[derive(Debug, Clone, PartialEq)]
pub enum TypeKind {
    /// `any`
    Any,
    /// `undefined`
    Undefined,
    /// `boolean`
    Boolean,
    /// Integer types.
    Integer(IntKind),
    /// `float`, `double` and their `unrestricted` forms.
    Float {
        /// `unrestricted`
        unrestricted: bool,
        /// `double` (vs `float`)
        double: bool,
    },
    /// `bigint`
    BigInt,
    /// `DOMString`
    DomString,
    /// `ByteString`
    ByteString,
    /// `USVString`
    UsvString,
    /// `object`
    Object,
    /// `symbol`
    Symbol,
    /// An identifier: interface, dictionary, enum, callback or typedef.
    Named(String),
    /// `sequence<T>`
    Sequence(Box<Type>),
    /// `FrozenArray<T>`
    FrozenArray(Box<Type>),
    /// `ObservableArray<T>`
    ObservableArray(Box<Type>),
    /// `record<K, V>`
    Record(Box<Type>, Box<Type>),
    /// `Promise<T>`
    Promise(Box<Type>),
    /// `(A or B)`
    Union(Vec<Type>),
}

/// An operation or constructor argument.
#[derive(Debug, Clone, PartialEq)]
pub struct Argument {
    /// The argument name.
    pub name: String,
    /// Its type.
    pub ty: Type,
    /// `optional`
    pub optional: bool,
    /// `...`
    pub variadic: bool,
    /// The default value of an optional argument.
    pub default: Option<DefaultValue>,
    /// Extended attributes on the argument.
    pub ext_attrs: Vec<ExtAttr>,
}

/// Default and constant values.
#[derive(Debug, Clone, PartialEq)]
pub enum DefaultValue {
    /// `true` / `false`
    Bool(bool),
    /// An integer literal.
    Integer(i64),
    /// A float literal (also `Infinity`, `-Infinity`, `NaN`).
    Float(f64),
    /// A string literal.
    String(String),
    /// `null`
    Null,
    /// `undefined`
    Undefined,
    /// `[]`
    EmptySequence,
    /// `{}`
    EmptyDictionary,
}

/// Special operation keywords.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Special {
    /// `getter`
    Getter,
    /// `setter`
    Setter,
    /// `deleter`
    Deleter,
}

/// An interface (or mixin / namespace / callback interface) member.
#[derive(Debug, Clone, PartialEq)]
pub enum Member {
    /// `const T NAME = value;`
    Const {
        /// Name.
        name: String,
        /// Type.
        ty: Type,
        /// Value.
        value: DefaultValue,
        /// Extended attributes.
        ext_attrs: Vec<ExtAttr>,
    },
    /// An attribute.
    Attribute(Attribute),
    /// A regular, static or special operation.
    Operation(Operation),
    /// `constructor(args);`
    Constructor {
        /// Arguments.
        args: Vec<Argument>,
        /// Extended attributes.
        ext_attrs: Vec<ExtAttr>,
    },
    /// `iterable<V>` / `iterable<K, V>` / `async iterable<…>`.
    Iterable {
        /// Key type for pair iterators.
        key: Option<Type>,
        /// Value type.
        value: Type,
        /// `async`
        is_async: bool,
    },
    /// `maplike<K, V>`
    Maplike {
        /// `readonly`
        readonly: bool,
        /// Key type.
        key: Type,
        /// Value type.
        value: Type,
    },
    /// `setlike<T>`
    Setlike {
        /// `readonly`
        readonly: bool,
        /// Value type.
        value: Type,
    },
    /// A bare `stringifier;`.
    Stringifier,
}

/// An attribute member.
#[derive(Debug, Clone, PartialEq)]
pub struct Attribute {
    /// Name.
    pub name: String,
    /// Type.
    pub ty: Type,
    /// `readonly`
    pub readonly: bool,
    /// `static`
    pub is_static: bool,
    /// `stringifier`
    pub stringifier: bool,
    /// `inherit`
    pub inherit: bool,
    /// Extended attributes.
    pub ext_attrs: Vec<ExtAttr>,
}

/// An operation member.
#[derive(Debug, Clone, PartialEq)]
pub struct Operation {
    /// Name (`None` for unnamed special operations).
    pub name: Option<String>,
    /// Return type.
    pub ret: Type,
    /// Arguments.
    pub args: Vec<Argument>,
    /// Special keywords.
    pub specials: Vec<Special>,
    /// `static`
    pub is_static: bool,
    /// `stringifier`
    pub stringifier: bool,
    /// Extended attributes.
    pub ext_attrs: Vec<ExtAttr>,
}

/// What kind of interface-like definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterfaceKind {
    /// `interface`
    Interface,
    /// `interface mixin`
    Mixin,
    /// `callback interface`
    Callback,
    /// `namespace`
    Namespace,
}

/// An interface-like definition.
#[derive(Debug, Clone, PartialEq)]
pub struct Interface {
    /// Kind.
    pub kind: InterfaceKind,
    /// Name.
    pub name: String,
    /// Inherited interface.
    pub inherits: Option<String>,
    /// Members.
    pub members: Vec<Member>,
    /// `partial`
    pub partial: bool,
    /// Extended attributes.
    pub ext_attrs: Vec<ExtAttr>,
}

/// A dictionary member.
#[derive(Debug, Clone, PartialEq)]
pub struct DictionaryMember {
    /// Name.
    pub name: String,
    /// Type.
    pub ty: Type,
    /// `required`
    pub required: bool,
    /// Default value.
    pub default: Option<DefaultValue>,
    /// Extended attributes.
    pub ext_attrs: Vec<ExtAttr>,
}

/// A dictionary.
#[derive(Debug, Clone, PartialEq)]
pub struct Dictionary {
    /// Name.
    pub name: String,
    /// Inherited dictionary.
    pub inherits: Option<String>,
    /// Members.
    pub members: Vec<DictionaryMember>,
    /// `partial`
    pub partial: bool,
    /// Extended attributes.
    pub ext_attrs: Vec<ExtAttr>,
}

/// A top-level definition.
#[derive(Debug, Clone, PartialEq)]
pub enum Definition {
    /// An interface, mixin, callback interface or namespace.
    Interface(Interface),
    /// A dictionary.
    Dictionary(Dictionary),
    /// `enum Name { "a", "b" };`
    Enum {
        /// Name.
        name: String,
        /// Values.
        values: Vec<String>,
        /// Extended attributes.
        ext_attrs: Vec<ExtAttr>,
    },
    /// `callback Name = Ret (args);`
    Callback {
        /// Name.
        name: String,
        /// Return type.
        ret: Type,
        /// Arguments.
        args: Vec<Argument>,
        /// Extended attributes.
        ext_attrs: Vec<ExtAttr>,
    },
    /// `typedef T Name;`
    Typedef {
        /// Name.
        name: String,
        /// Type.
        ty: Type,
    },
    /// `A includes B;`
    Includes {
        /// The interface.
        target: String,
        /// The mixin.
        mixin: String,
    },
}
