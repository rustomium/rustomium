//! The abstract syntax tree.
//!
//! Nodes live in typed arenas inside [`Ast`] and refer to each other by
//! index ([`ExprId`], [`StmtId`], [`PatId`], [`FuncId`], [`ClassId`]). This
//! keeps the tree compact, avoids recursive drops on deeply nested input and
//! lets later passes (scope analysis, bytecode generation) attach side
//! tables keyed by node id. Every node carries a byte-offset [`Span`].
//!
//! Node shapes follow the grammar of
//! [ECMA-262](https://tc39.es/ecma262/#sec-ecmascript-language-expressions)
//! closely; parenthesized expressions are kept ([`ExprKind::Paren`]) because
//! they matter for early errors and function naming.

use std::ops::{Index, IndexMut};

use crate::atom::Atom;
use crate::span::Span;

macro_rules! id_type {
    ($(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(pub u32);

        impl $name {
            /// The arena index.
            pub fn index(self) -> usize {
                self.0 as usize
            }
        }
    };
}

id_type!(
    /// Index of an [`Expr`] in [`Ast::exprs`].
    ExprId
);
id_type!(
    /// Index of a [`Stmt`] in [`Ast::stmts`].
    StmtId
);
id_type!(
    /// Index of a [`Pat`] in [`Ast::pats`].
    PatId
);
id_type!(
    /// Index of a [`Function`] in [`Ast::functions`].
    FuncId
);
id_type!(
    /// Index of a [`Class`] in [`Ast::classes`].
    ClassId
);

/// Node arenas.
#[derive(Debug, Default)]
pub struct Ast {
    /// Expressions.
    pub exprs: Vec<Expr>,
    /// Statements and declarations.
    pub stmts: Vec<Stmt>,
    /// Binding and assignment patterns.
    pub pats: Vec<Pat>,
    /// Functions, methods, arrows, getters/setters.
    pub functions: Vec<Function>,
    /// Classes.
    pub classes: Vec<Class>,
}

fn id(len: usize) -> u32 {
    u32::try_from(len).expect("fewer than 2^32 AST nodes")
}

impl Ast {
    /// Empty arenas sized for about `source_len` bytes of source, so large
    /// scripts do not copy their arenas while they grow: minified bundles
    /// have up to one expression per 3.5 bytes (and a statement per 50, a
    /// pattern per 30, a function per 150). The estimates err on the large
    /// side (pages never written to are never touched) and
    /// [`Ast::shrink_to_fit`] returns the excess after parsing.
    pub(crate) fn with_capacity_for(source_len: usize) -> Ast {
        Ast {
            exprs: Vec::with_capacity(source_len / 3),
            stmts: Vec::with_capacity(source_len / 32),
            pats: Vec::with_capacity(source_len / 16),
            functions: Vec::with_capacity(source_len / 96),
            classes: Vec::new(),
        }
    }

    /// Releases the unused capacity of the arenas (the tree of a script
    /// lives as long as its lazily compiled functions).
    pub(crate) fn shrink_to_fit(&mut self) {
        self.exprs.shrink_to_fit();
        self.stmts.shrink_to_fit();
        self.pats.shrink_to_fit();
        self.functions.shrink_to_fit();
        self.classes.shrink_to_fit();
    }

    /// Approximate bytes held by the arenas (node storage; lists and
    /// boxes owned by nodes are not counted).
    pub fn heap_bytes(&self) -> usize {
        use std::mem::size_of;
        self.exprs.capacity() * size_of::<Expr>()
            + self.stmts.capacity() * size_of::<Stmt>()
            + self.pats.capacity() * size_of::<Pat>()
            + self.functions.capacity() * size_of::<Function>()
            + self.classes.capacity() * size_of::<Class>()
    }

    pub(crate) fn expr(&mut self, span: Span, kind: ExprKind) -> ExprId {
        let i = ExprId(id(self.exprs.len()));
        self.exprs.push(Expr { span, kind });
        i
    }

    pub(crate) fn stmt(&mut self, span: Span, kind: StmtKind) -> StmtId {
        let i = StmtId(id(self.stmts.len()));
        self.stmts.push(Stmt { span, kind });
        i
    }

    pub(crate) fn pat(&mut self, span: Span, kind: PatKind) -> PatId {
        let i = PatId(id(self.pats.len()));
        self.pats.push(Pat { span, kind });
        i
    }

    pub(crate) fn function(&mut self, f: Function) -> FuncId {
        let i = FuncId(id(self.functions.len()));
        self.functions.push(f);
        i
    }

    pub(crate) fn class(&mut self, c: Class) -> ClassId {
        let i = ClassId(id(self.classes.len()));
        self.classes.push(c);
        i
    }
}

macro_rules! arena_index {
    ($id:ty, $node:ty, $field:ident) => {
        impl Index<$id> for Ast {
            type Output = $node;
            fn index(&self, i: $id) -> &$node {
                &self.$field[i.index()]
            }
        }
        impl IndexMut<$id> for Ast {
            fn index_mut(&mut self, i: $id) -> &mut $node {
                &mut self.$field[i.index()]
            }
        }
    };
}

arena_index!(ExprId, Expr, exprs);
arena_index!(StmtId, Stmt, stmts);
arena_index!(PatId, Pat, pats);
arena_index!(FuncId, Function, functions);
arena_index!(ClassId, Class, classes);

/// An identifier with its location (binding names, labels, export names).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ident {
    /// The (escape-decoded) name.
    pub name: Atom,
    /// Location in the source.
    pub span: Span,
}

// ---------------------------------------------------------------- Expressions

/// An expression node.
#[derive(Debug, Clone, PartialEq)]
pub struct Expr {
    /// Location in the source.
    pub span: Span,
    /// What kind of expression.
    pub kind: ExprKind,
}

/// Expression kinds ([§13](https://tc39.es/ecma262/#sec-ecmascript-language-expressions)).
#[derive(Debug, Clone, PartialEq)]
pub enum ExprKind {
    /// An `IdentifierReference`.
    Ident(Atom),
    /// `this`.
    This,
    /// `null`.
    Null,
    /// `true` / `false`.
    Bool(bool),
    /// A numeric literal.
    Number(f64),
    /// A BigInt literal: the digits without separators or the `n` suffix,
    /// keeping any `0x`/`0o`/`0b` prefix (lower-cased).
    BigInt(Atom),
    /// A string literal (cooked value).
    String(Atom),
    /// A regular expression literal (validated at parse time).
    RegExp {
        /// Body text between the slashes.
        pattern: Atom,
        /// Flags text.
        flags: Atom,
    },
    /// A template literal without a tag.
    Template(Template),
    /// A tagged template `tag`\`…\``.
    TaggedTemplate {
        /// The tag function expression.
        tag: ExprId,
        /// The template.
        quasi: Template,
    },
    /// An array literal.
    Array(Box<[ArrayElement]>),
    /// An object literal.
    Object(Box<[ObjectMember]>),
    /// A function expression (also object literal methods/accessors).
    Function(FuncId),
    /// An arrow function.
    Arrow(FuncId),
    /// A class expression.
    Class(ClassId),
    /// A unary operator.
    Unary {
        /// Operator.
        op: UnaryOp,
        /// Operand.
        argument: ExprId,
    },
    /// `++` / `--`.
    Update {
        /// Operator.
        op: UpdateOp,
        /// Whether the operator precedes the operand.
        prefix: bool,
        /// Operand (a simple assignment target).
        argument: ExprId,
    },
    /// A binary (non-short-circuiting) operator.
    Binary {
        /// Operator.
        op: BinaryOp,
        /// Left operand.
        left: ExprId,
        /// Right operand.
        right: ExprId,
    },
    /// `&&`, `||`, `??`.
    Logical {
        /// Operator.
        op: LogicalOp,
        /// Left operand.
        left: ExprId,
        /// Right operand.
        right: ExprId,
    },
    /// `#x in obj`.
    PrivateIn {
        /// The private name (without `#`).
        name: Ident,
        /// Right operand.
        right: ExprId,
    },
    /// Assignment, including compound and logical assignment.
    Assign {
        /// Operator.
        op: AssignOp,
        /// Target: a simple target ([`PatKind::Ident`]/[`PatKind::Expr`]) or,
        /// for `=`, a destructuring pattern.
        target: PatId,
        /// Assigned value.
        value: ExprId,
    },
    /// `test ? consequent : alternate`.
    Conditional {
        /// Condition.
        test: ExprId,
        /// Value if truthy.
        consequent: ExprId,
        /// Value if falsy.
        alternate: ExprId,
    },
    /// A call. `optional` is true for `f?.()`.
    Call {
        /// Callee.
        callee: ExprId,
        /// Arguments.
        arguments: Box<[Argument]>,
        /// Whether this link is `?.(`.
        optional: bool,
    },
    /// `new callee(arguments)`.
    New {
        /// Constructor expression.
        callee: ExprId,
        /// Arguments (empty for `new X`).
        arguments: Box<[Argument]>,
    },
    /// Property access. `optional` is true for `a?.b`.
    Member {
        /// Object expression.
        object: ExprId,
        /// Property.
        property: MemberProp,
        /// Whether this link is `?.`.
        optional: bool,
    },
    /// Delimits an optional chain (`a?.b.c`): short-circuiting stops here.
    OptionalChain(ExprId),
    /// `super.x` / `super[x]`.
    SuperMember(MemberProp),
    /// `super(…)`.
    SuperCall(Box<[Argument]>),
    /// `new.target`.
    NewTarget,
    /// `import.meta`.
    ImportMeta,
    /// `import(source, options)`, `import.source(…)`, `import.defer(…)`.
    ImportCall {
        /// Module specifier expression.
        source: ExprId,
        /// Options argument.
        options: Option<ExprId>,
        /// Import phase.
        phase: ImportPhase,
    },
    /// Comma expression.
    Sequence(Box<[ExprId]>),
    /// Parenthesized expression.
    Paren(ExprId),
    /// `yield` / `yield*`.
    Yield {
        /// Operand.
        argument: Option<ExprId>,
        /// `yield*`.
        delegate: bool,
    },
    /// `await x`.
    Await(ExprId),
}

/// A property reference in a member expression.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MemberProp {
    /// `.name`.
    Name(Ident),
    /// `[expr]`.
    Computed(ExprId),
    /// `.#name` (without `#`).
    Private(Ident),
}

/// An element of an array literal.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ArrayElement {
    /// An elision.
    Hole,
    /// An expression.
    Expr(ExprId),
    /// `...expr`.
    Spread(ExprId),
}

/// A call argument.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Argument {
    /// An expression.
    Expr(ExprId),
    /// `...expr`.
    Spread(ExprId),
}

/// A member of an object literal.
#[derive(Debug, Clone, PartialEq)]
pub enum ObjectMember {
    /// A property definition.
    Property(Property),
    /// `...expr`.
    Spread(ExprId),
}

/// A property definition in an object literal.
#[derive(Debug, Clone, PartialEq)]
pub struct Property {
    /// Location of the whole definition.
    pub span: Span,
    /// The key.
    pub key: PropKey,
    /// Location of the key.
    pub key_span: Span,
    /// The kind of definition.
    pub kind: PropKind,
    /// The value. For methods and accessors this is an
    /// [`ExprKind::Function`].
    pub value: ExprId,
}

/// Kinds of object literal properties.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropKind {
    /// `key: value`.
    Init,
    /// `{ x }`.
    Shorthand,
    /// `key() {}` (also generators and async methods).
    Method,
    /// `get key() {}`.
    Get,
    /// `set key(v) {}`.
    Set,
}

/// A property name ([§13.2.5](https://tc39.es/ecma262/#prod-PropertyName)).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PropKey {
    /// An `IdentifierName` (reserved words allowed).
    Ident(Atom),
    /// A string literal.
    String(Atom),
    /// A numeric literal.
    Number(f64),
    /// A BigInt literal (see [`ExprKind::BigInt`]).
    BigInt(Atom),
    /// `[expr]`.
    Computed(ExprId),
    /// `#name` (classes only; without `#`).
    Private(Atom),
}

/// A template literal.
#[derive(Debug, Clone, PartialEq)]
pub struct Template {
    /// The string parts; always one more than `expressions`.
    pub quasis: Box<[TemplateElement]>,
    /// The substitutions.
    pub expressions: Box<[ExprId]>,
}

/// A string part of a template.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TemplateElement {
    /// Location of the raw text.
    pub span: Span,
    /// The cooked value; `None` if it contains an invalid escape (only
    /// allowed in tagged templates).
    pub cooked: Option<Atom>,
    /// The raw value (line terminators normalized to LF).
    pub raw: Atom,
}

/// Unary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    /// `-`
    Minus,
    /// `+`
    Plus,
    /// `!`
    Not,
    /// `~`
    BitNot,
    /// `typeof`
    Typeof,
    /// `void`
    Void,
    /// `delete`
    Delete,
}

/// Update operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateOp {
    /// `++`
    Increment,
    /// `--`
    Decrement,
}

/// Binary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum BinaryOp {
    Eq,
    NotEq,
    StrictEq,
    StrictNotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Shl,
    Shr,
    UShr,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Exp,
    BitOr,
    BitXor,
    BitAnd,
    In,
    Instanceof,
}

/// Short-circuiting operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogicalOp {
    /// `&&`
    And,
    /// `||`
    Or,
    /// `??`
    Coalesce,
}

/// Assignment operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum AssignOp {
    Assign,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Exp,
    Shl,
    Shr,
    UShr,
    BitOr,
    BitXor,
    BitAnd,
    And,
    Or,
    Coalesce,
}

// ------------------------------------------------------------------- Patterns

/// A binding or assignment pattern.
#[derive(Debug, Clone, PartialEq)]
pub struct Pat {
    /// Location in the source.
    pub span: Span,
    /// What kind of pattern.
    pub kind: PatKind,
}

/// Pattern kinds ([§14.3.3](https://tc39.es/ecma262/#sec-destructuring-binding-patterns),
/// [§13.15.5](https://tc39.es/ecma262/#sec-destructuring-assignment)).
#[derive(Debug, Clone, PartialEq)]
pub enum PatKind {
    /// A binding identifier or identifier assignment target.
    Ident(Atom),
    /// A non-identifier assignment target (member expression, or a call in
    /// sloppy mode for web compatibility). Only in assignment patterns.
    Expr(ExprId),
    /// `[a, , b, ...rest]`.
    Array {
        /// Elements; `None` for elisions.
        elements: Box<[Option<PatId>]>,
        /// Rest element.
        rest: Option<PatId>,
    },
    /// `{ a, b: c, ...rest }`.
    Object {
        /// Properties.
        properties: Box<[PatProp]>,
        /// Rest element.
        rest: Option<PatId>,
    },
    /// `target = default`.
    Assign {
        /// The pattern being defaulted.
        target: PatId,
        /// The default value.
        default: ExprId,
    },
}

/// A property in an object pattern.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PatProp {
    /// Location of the property.
    pub span: Span,
    /// The key.
    pub key: PropKey,
    /// Location of the key.
    pub key_span: Span,
    /// The value pattern (for shorthand, an identifier pattern, possibly
    /// wrapped in [`PatKind::Assign`]).
    pub value: PatId,
    /// `{ x }` / `{ x = 1 }`.
    pub shorthand: bool,
}

// ----------------------------------------------------------------- Statements

/// A statement or declaration.
#[derive(Debug, Clone, PartialEq)]
pub struct Stmt {
    /// Location in the source.
    pub span: Span,
    /// What kind of statement.
    pub kind: StmtKind,
}

/// Statement kinds ([§14](https://tc39.es/ecma262/#sec-ecmascript-language-statements-and-declarations)).
#[derive(Debug, Clone, PartialEq)]
pub enum StmtKind {
    /// An expression statement (also directives such as `"use strict"`).
    Expr(ExprId),
    /// `{ … }`.
    Block(Box<[StmtId]>),
    /// `;`.
    Empty,
    /// `debugger;`.
    Debugger,
    /// `var`/`let`/`const`/`using`/`await using`.
    Var(VarDecl),
    /// A function declaration (including generators and async functions).
    Function(FuncId),
    /// A class declaration.
    Class(ClassId),
    /// `if`.
    If {
        /// Condition.
        test: ExprId,
        /// Then branch.
        consequent: StmtId,
        /// Else branch.
        alternate: Option<StmtId>,
    },
    /// `for (init; test; update)`.
    For {
        /// Initializer.
        init: Option<ForInit>,
        /// Condition.
        test: Option<ExprId>,
        /// Update.
        update: Option<ExprId>,
        /// Body.
        body: StmtId,
    },
    /// `for (left in right)`.
    ForIn {
        /// Left-hand side.
        left: ForHead,
        /// Object.
        right: ExprId,
        /// Body.
        body: StmtId,
    },
    /// `for (left of right)` / `for await (…)`.
    ForOf {
        /// Left-hand side.
        left: ForHead,
        /// Iterable.
        right: ExprId,
        /// Body.
        body: StmtId,
        /// `for await`.
        is_await: bool,
    },
    /// `while`.
    While {
        /// Condition.
        test: ExprId,
        /// Body.
        body: StmtId,
    },
    /// `do … while`.
    DoWhile {
        /// Body.
        body: StmtId,
        /// Condition.
        test: ExprId,
    },
    /// `continue label;`.
    Continue(Option<Ident>),
    /// `break label;`.
    Break(Option<Ident>),
    /// `return expr;`.
    Return(Option<ExprId>),
    /// `with (object) body` (sloppy mode only).
    With {
        /// Object.
        object: ExprId,
        /// Body.
        body: StmtId,
    },
    /// `switch`.
    Switch {
        /// Discriminant.
        discriminant: ExprId,
        /// Cases in source order.
        cases: Box<[SwitchCase]>,
    },
    /// `label: body`.
    Labeled {
        /// Label.
        label: Ident,
        /// Labelled statement.
        body: StmtId,
    },
    /// `throw expr;`.
    Throw(ExprId),
    /// `try`.
    Try {
        /// The protected block (a [`StmtKind::Block`]).
        block: StmtId,
        /// `catch` clause.
        handler: Option<CatchClause>,
        /// `finally` block (a [`StmtKind::Block`]).
        finalizer: Option<StmtId>,
    },
    /// An import declaration (modules only).
    Import(ImportDecl),
    /// An export declaration (modules only).
    Export(ExportDecl),
}

/// Declaration keyword.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VarKind {
    /// `var`
    Var,
    /// `let`
    Let,
    /// `const`
    Const,
    /// `using`
    Using,
    /// `await using`
    AwaitUsing,
}

/// A variable declaration list.
#[derive(Debug, Clone, PartialEq)]
pub struct VarDecl {
    /// Location of the declaration.
    pub span: Span,
    /// Keyword.
    pub kind: VarKind,
    /// Declarators.
    pub declarations: Box<[Declarator]>,
}

/// One `target = init` in a declaration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Declarator {
    /// Location.
    pub span: Span,
    /// Bound pattern.
    pub target: PatId,
    /// Initializer.
    pub init: Option<ExprId>,
}

/// The initializer of a C-style `for`.
#[derive(Debug, Clone, PartialEq)]
pub enum ForInit {
    /// A declaration.
    Var(VarDecl),
    /// An expression.
    Expr(ExprId),
}

/// The left-hand side of `for-in`/`for-of`.
#[derive(Debug, Clone, PartialEq)]
pub enum ForHead {
    /// A declaration with exactly one declarator (an initializer is only
    /// possible for Annex B `for (var x = 1 in o)`).
    Var(VarDecl),
    /// An assignment target.
    Pat(PatId),
}

/// A `case`/`default` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct SwitchCase {
    /// Location.
    pub span: Span,
    /// `None` for `default`.
    pub test: Option<ExprId>,
    /// Statements.
    pub body: Box<[StmtId]>,
}

/// A `catch` clause.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CatchClause {
    /// Location.
    pub span: Span,
    /// The parameter (absent for `catch {}`).
    pub param: Option<PatId>,
    /// The body (a [`StmtKind::Block`]).
    pub body: StmtId,
}

// -------------------------------------------------------------------- Modules

/// A module export/import name: an identifier or a string literal.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModuleExportName {
    /// The name.
    pub name: Atom,
    /// Location.
    pub span: Span,
    /// Whether it was written as a string literal.
    pub is_string: bool,
}

/// `import … from "source" with { … }`.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportDecl {
    /// Import phase (`import source x`, `import defer * as x`).
    pub phase: ImportPhase,
    /// Imported bindings (empty for `import "x"`).
    pub specifiers: Box<[ImportSpecifier]>,
    /// Module specifier.
    pub source: Atom,
    /// Import attributes.
    pub attributes: Box<[ImportAttribute]>,
}

/// The phase of an import (source phase imports and `import defer`
/// proposals).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImportPhase {
    /// An ordinary import (the module is evaluated).
    #[default]
    Evaluation,
    /// `import source x from …` / `import.source(…)`.
    Source,
    /// `import defer * as x from …` / `import.defer(…)`.
    Defer,
}

/// One imported binding.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ImportSpecifier {
    /// `import x from …`.
    Default(Ident),
    /// `import * as x from …`.
    Namespace(Ident),
    /// `import { a as x } from …`.
    Named {
        /// The exported name in the source module.
        imported: ModuleExportName,
        /// The local binding.
        local: Ident,
    },
}

/// `key: "value"` in `with { … }`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImportAttribute {
    /// Location.
    pub span: Span,
    /// Key (identifier name or string).
    pub key: Atom,
    /// Value.
    pub value: Atom,
}

/// Export declarations ([§16.2.3](https://tc39.es/ecma262/#sec-exports)).
#[derive(Debug, Clone, PartialEq)]
pub enum ExportDecl {
    /// `export { a as b }` / `export { a } from "m"`.
    Named {
        /// Specifiers.
        specifiers: Box<[ExportSpecifier]>,
        /// Source module for re-exports.
        source: Option<Atom>,
        /// Import attributes for re-exports.
        attributes: Box<[ImportAttribute]>,
    },
    /// `export * from "m"` / `export * as ns from "m"`.
    All {
        /// `as` name.
        exported: Option<ModuleExportName>,
        /// Source module.
        source: Atom,
        /// Import attributes.
        attributes: Box<[ImportAttribute]>,
    },
    /// `export var/let/const/function/class …`.
    Declaration(StmtId),
    /// `export default expr;`.
    DefaultExpr(ExprId),
    /// `export default function …`.
    DefaultFunction(FuncId),
    /// `export default class …`.
    DefaultClass(ClassId),
}

/// `local as exported`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExportSpecifier {
    /// Location.
    pub span: Span,
    /// Local name (or imported name for re-exports).
    pub local: ModuleExportName,
    /// Exported name.
    pub exported: ModuleExportName,
}

// ------------------------------------------------------- Functions & classes

/// What kind of function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunctionKind {
    /// Function declaration or expression.
    Normal,
    /// Arrow function.
    Arrow,
    /// Object literal or class method.
    Method,
    /// Getter.
    Getter,
    /// Setter.
    Setter,
    /// Class constructor (base class).
    ClassConstructor,
    /// Class constructor of a class with `extends`.
    DerivedConstructor,
}

/// A function body.
#[derive(Debug, Clone, PartialEq)]
pub enum FunctionBody {
    /// `{ statements }` (directives included as expression statements).
    Block(Box<[StmtId]>),
    /// Concise arrow body.
    Expr(ExprId),
}

/// Any function-like node.
#[derive(Debug, Clone, PartialEq)]
pub struct Function {
    /// Location of the whole function.
    pub span: Span,
    /// Name (declarations and named expressions).
    pub name: Option<Ident>,
    /// Kind.
    pub kind: FunctionKind,
    /// `async`.
    pub is_async: bool,
    /// Generator (`function*`, `*method`).
    pub is_generator: bool,
    /// Formal parameters (defaults are [`PatKind::Assign`]).
    pub params: Box<[PatId]>,
    /// Rest parameter.
    pub rest: Option<PatId>,
    /// Body.
    pub body: FunctionBody,
    /// Whether the function's code is strict mode code.
    pub strict: bool,
    /// Whether the parameter list is `IsSimpleParameterList`.
    pub simple_params: bool,
}

/// A class declaration or expression.
#[derive(Debug, Clone, PartialEq)]
pub struct Class {
    /// Location.
    pub span: Span,
    /// Name.
    pub name: Option<Ident>,
    /// `extends` expression.
    pub super_class: Option<ExprId>,
    /// Elements in source order.
    pub body: Box<[ClassElement]>,
}

/// Method kinds in classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MethodKind {
    /// Ordinary method (also generators/async).
    Method,
    /// Getter.
    Get,
    /// Setter.
    Set,
    /// The constructor.
    Constructor,
}

/// A class element ([§15.7](https://tc39.es/ecma262/#sec-class-definitions)).
#[derive(Debug, Clone, PartialEq)]
pub enum ClassElement {
    /// A method, accessor or the constructor.
    Method {
        /// Location.
        span: Span,
        /// Name.
        key: PropKey,
        /// Location of the name.
        key_span: Span,
        /// `static`.
        is_static: bool,
        /// Kind.
        kind: MethodKind,
        /// The function.
        value: FuncId,
    },
    /// A field definition. The initializer is evaluated like a method body
    /// (own `this`, no `arguments`).
    Field {
        /// Location.
        span: Span,
        /// Name.
        key: PropKey,
        /// Location of the name.
        key_span: Span,
        /// `static`.
        is_static: bool,
        /// Initializer.
        value: Option<ExprId>,
    },
    /// `static { … }`.
    StaticBlock {
        /// Location.
        span: Span,
        /// Statements.
        body: Box<[StmtId]>,
    },
}
