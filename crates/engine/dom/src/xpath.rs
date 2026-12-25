//! XPath 1.0 (<https://www.w3.org/TR/1999/REC-xpath-19991116/>) over the
//! DOM, for `document.evaluate()`
//! (<https://dom.spec.whatwg.org/#xpath>).
//!
//! In HTML documents, a name without a prefix matches HTML elements,
//! whatever its case, as in other browsers. The namespace axis is empty,
//! and document types are not in the tree XPath sees.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::fmt;

use crate::{Dom, Namespace, NodeData, NodeId};

/// Deepest nesting of an expression in parentheses, predicates and
/// arguments. Each adds a few levels at most to the parsed tree (one per
/// precedence level: chains of operators are lists), so this bounds the
/// recursion over it.
const MAX_DEPTH: usize = 128;

/// Why an expression cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// It does not follow the grammar, or it uses an unknown function or a
    /// variable.
    Syntax,
    /// A prefix has no namespace.
    Namespace,
    /// A value that is not a node-set is used as one.
    Type,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::Syntax => "not a valid XPath expression",
            Error::Namespace => "a namespace prefix cannot be resolved",
            Error::Type => "a value is not a node-set",
        })
    }
}

impl std::error::Error for Error {}

/// A node of the XPath data model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum XNode {
    /// A node of the tree (or an attribute node without an element).
    Node(NodeId),
    /// The attribute of an element, by its index.
    Attribute(NodeId, usize),
}

/// The value of an expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// A node-set, in document order.
    Nodes(Vec<XNode>),
    /// A boolean.
    Boolean(bool),
    /// A number.
    Number(f64),
    /// A string.
    String(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Axis {
    Ancestor,
    AncestorOrSelf,
    Attribute,
    Child,
    Descendant,
    DescendantOrSelf,
    Following,
    FollowingSibling,
    Namespace,
    Parent,
    Preceding,
    PrecedingSibling,
    Itself,
}

impl Axis {
    fn from_name(name: &str) -> Option<Axis> {
        Some(match name {
            "ancestor" => Axis::Ancestor,
            "ancestor-or-self" => Axis::AncestorOrSelf,
            "attribute" => Axis::Attribute,
            "child" => Axis::Child,
            "descendant" => Axis::Descendant,
            "descendant-or-self" => Axis::DescendantOrSelf,
            "following" => Axis::Following,
            "following-sibling" => Axis::FollowingSibling,
            "namespace" => Axis::Namespace,
            "parent" => Axis::Parent,
            "preceding" => Axis::Preceding,
            "preceding-sibling" => Axis::PrecedingSibling,
            "self" => Axis::Itself,
            _ => return None,
        })
    }

    /// Whether its nodes come in reverse document order.
    fn is_reverse(self) -> bool {
        matches!(
            self,
            Axis::Ancestor | Axis::AncestorOrSelf | Axis::Preceding | Axis::PrecedingSibling
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
enum NodeTest {
    /// `node()`.
    Node,
    /// `text()`.
    Text,
    /// `comment()`.
    Comment,
    /// `processing-instruction()`, with a target.
    Instruction(Option<String>),
    /// `*`, or `prefix:*` in a namespace.
    Any(Option<Option<Namespace>>),
    /// A name; the namespace of its prefix, if it has one.
    Name(Option<Option<Namespace>>, String),
}

#[derive(Debug, Clone, PartialEq)]
struct Step {
    axis: Axis,
    test: NodeTest,
    predicates: Vec<Expr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Union,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Function {
    Last,
    Position,
    Count,
    Id,
    LocalName,
    NamespaceUri,
    Name,
    String,
    Concat,
    StartsWith,
    Contains,
    SubstringBefore,
    SubstringAfter,
    Substring,
    StringLength,
    NormalizeSpace,
    Translate,
    Boolean,
    Not,
    True,
    False,
    Lang,
    Number,
    Sum,
    Floor,
    Ceiling,
    Round,
}

impl Function {
    /// The function and how many arguments it takes.
    fn from_name(name: &str) -> Option<(Function, usize, usize)> {
        Some(match name {
            "last" => (Function::Last, 0, 0),
            "position" => (Function::Position, 0, 0),
            "count" => (Function::Count, 1, 1),
            "id" => (Function::Id, 1, 1),
            "local-name" => (Function::LocalName, 0, 1),
            "namespace-uri" => (Function::NamespaceUri, 0, 1),
            "name" => (Function::Name, 0, 1),
            "string" => (Function::String, 0, 1),
            "concat" => (Function::Concat, 2, usize::MAX),
            "starts-with" => (Function::StartsWith, 2, 2),
            "contains" => (Function::Contains, 2, 2),
            "substring-before" => (Function::SubstringBefore, 2, 2),
            "substring-after" => (Function::SubstringAfter, 2, 2),
            "substring" => (Function::Substring, 2, 3),
            "string-length" => (Function::StringLength, 0, 1),
            "normalize-space" => (Function::NormalizeSpace, 0, 1),
            "translate" => (Function::Translate, 3, 3),
            "boolean" => (Function::Boolean, 1, 1),
            "not" => (Function::Not, 1, 1),
            "true" => (Function::True, 0, 0),
            "false" => (Function::False, 0, 0),
            "lang" => (Function::Lang, 1, 1),
            "number" => (Function::Number, 0, 1),
            "sum" => (Function::Sum, 1, 1),
            "floor" => (Function::Floor, 1, 1),
            "ceiling" => (Function::Ceiling, 1, 1),
            "round" => (Function::Round, 1, 1),
            _ => return None,
        })
    }

    fn gives_number(self) -> bool {
        matches!(
            self,
            Function::Last
                | Function::Position
                | Function::Count
                | Function::StringLength
                | Function::Number
                | Function::Sum
                | Function::Floor
                | Function::Ceiling
                | Function::Round
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Start {
    /// The context node.
    Context,
    /// The root of its tree.
    Root,
    /// The nodes of an expression, filtered by predicates.
    Filter(Box<Expr>, Vec<Expr>),
}

#[derive(Debug, Clone, PartialEq)]
enum Expr {
    Number(f64),
    Literal(String),
    /// Operators of one precedence level, applied from the left.
    Chain(Box<Expr>, Vec<(Op, Expr)>),
    Negate(Box<Expr>),
    Call(Function, Vec<Expr>),
    Path(Start, Vec<Step>),
}

impl Expr {
    fn chain(first: Expr, rest: Vec<(Op, Expr)>) -> Expr {
        if rest.is_empty() {
            first
        } else {
            Expr::Chain(Box::new(first), rest)
        }
    }

    /// Whether its value as a predicate depends on the context position or
    /// size: it is a number, or it asks for them.
    fn is_positional(&self) -> bool {
        self.gives_number() || self.reads_position()
    }

    fn gives_number(&self) -> bool {
        match self {
            Expr::Number(_) | Expr::Negate(_) => true,
            Expr::Chain(_, rest) => rest.first().is_some_and(|(op, _)| {
                matches!(op, Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod)
            }),
            Expr::Call(f, _) => f.gives_number(),
            Expr::Literal(_) | Expr::Path(..) => false,
        }
    }

    fn reads_position(&self) -> bool {
        match self {
            Expr::Number(_) | Expr::Literal(_) => false,
            Expr::Chain(first, rest) => {
                first.reads_position() || rest.iter().any(|(_, e)| e.reads_position())
            }
            Expr::Negate(e) => e.reads_position(),
            Expr::Call(Function::Last | Function::Position, _) => true,
            Expr::Call(_, args) => args.iter().any(Expr::reads_position),
            // (Predicates have a context of their own.)
            Expr::Path(Start::Filter(e, _), _) => e.reads_position(),
            Expr::Path(..) => false,
        }
    }
}

// ---------------------------------------------------------------- tokens

#[derive(Debug, Clone, PartialEq)]
enum Token {
    /// One of `( ) [ ] . .. @ , ::` and `/ //`.
    Punctuation(&'static str),
    Operator(Op),
    Number(f64),
    Literal(String),
    /// `*` as a name test.
    Star,
    /// `prefix:*`.
    PrefixStar(String),
    /// A name with its prefix.
    Name(Option<String>, String),
}

fn is_name_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || (c as u32 >= 0x80 && !c.is_whitespace())
}

fn is_name_char(c: char) -> bool {
    is_name_start(c) || c.is_numeric() || matches!(c, '-' | '.' | '\u{b7}')
}

fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

fn ncname(s: &str) -> &str {
    if !s.starts_with(is_name_start) {
        return "";
    }
    &s[..s.find(|c| !is_name_char(c)).unwrap_or(s.len())]
}

fn tokenize(text: &str) -> Result<Vec<Token>, Error> {
    const PUNCTUATION: [&str; 11] = ["::", "//", "..", "(", ")", "[", "]", "@", ",", "/", "."];
    const OPERATORS: [(&str, Op); 9] = [
        ("!=", Op::Ne),
        ("<=", Op::Le),
        (">=", Op::Ge),
        ("=", Op::Eq),
        ("<", Op::Lt),
        (">", Op::Gt),
        ("|", Op::Union),
        ("+", Op::Add),
        ("-", Op::Sub),
    ];
    let mut out: Vec<Token> = Vec::new();
    let mut rest = text.trim_start_matches(is_space);
    while let Some(c) = rest.chars().next() {
        // §3.7: after an operand, `*` and names are operators.
        let after_operand = match out.last() {
            None | Some(Token::Operator(_)) => false,
            Some(Token::Punctuation(p)) => matches!(*p, ")" | "]" | "." | ".."),
            Some(_) => true,
        };
        let digits = |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let used;
        if c.is_ascii_digit() || (c == '.' && digits(&rest[1..]) > 0) {
            let mut n = digits(rest);
            if rest[n..].starts_with('.') {
                n += 1 + digits(&rest[n + 1..]);
            }
            out.push(Token::Number(rest[..n].parse().map_err(|_| Error::Syntax)?));
            used = n;
        } else if c == '"' || c == '\'' {
            let end = rest[1..].find(c).ok_or(Error::Syntax)?;
            out.push(Token::Literal(rest[1..=end].to_owned()));
            used = end + 2;
        } else if c == '*' {
            out.push(if after_operand {
                Token::Operator(Op::Mul)
            } else {
                Token::Star
            });
            used = 1;
        } else if let Some(p) = PUNCTUATION.iter().find(|p| rest.starts_with(**p)) {
            out.push(Token::Punctuation(p));
            used = p.len();
        } else if let Some((p, op)) = OPERATORS.iter().find(|(p, _)| rest.starts_with(p)) {
            out.push(Token::Operator(*op));
            used = p.len();
        } else {
            let name = ncname(rest);
            if name.is_empty() {
                return Err(Error::Syntax);
            }
            if after_operand {
                out.push(Token::Operator(match name {
                    "or" => Op::Or,
                    "and" => Op::And,
                    "div" => Op::Div,
                    "mod" => Op::Mod,
                    _ => return Err(Error::Syntax),
                }));
                used = name.len();
            } else {
                let after = &rest[name.len()..];
                match after.strip_prefix(':') {
                    Some(local) if !local.starts_with(':') => {
                        if local.starts_with('*') {
                            out.push(Token::PrefixStar(name.to_owned()));
                            used = name.len() + 2;
                        } else {
                            let local = ncname(local);
                            if local.is_empty() {
                                return Err(Error::Syntax);
                            }
                            out.push(Token::Name(Some(name.to_owned()), local.to_owned()));
                            used = name.len() + 1 + local.len();
                        }
                    }
                    _ => {
                        out.push(Token::Name(None, name.to_owned()));
                        used = name.len();
                    }
                }
            }
        }
        rest = rest[used..].trim_start_matches(is_space);
    }
    Ok(out)
}

// ---------------------------------------------------------------- parser

struct Parser<'a> {
    tokens: Vec<Token>,
    /// The index of the next token (those before it are taken).
    at: usize,
    resolve: &'a mut dyn FnMut(&str) -> Option<String>,
    depth: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at)
    }

    /// The token after the next one.
    fn peek_second(&self) -> Option<&Token> {
        self.tokens.get(self.at + 1)
    }

    fn next(&mut self) -> Option<Token> {
        let t = self.tokens.get_mut(self.at)?;
        self.at += 1;
        Some(std::mem::replace(t, Token::Star))
    }

    fn next_if(&mut self, f: impl FnOnce(&Token) -> bool) -> Option<Token> {
        if self.peek().is_some_and(f) {
            self.next()
        } else {
            None
        }
    }

    fn eat(&mut self, p: &str) -> bool {
        self.next_if(|t| matches!(t, Token::Punctuation(q) if *q == p))
            .is_some()
    }

    fn expect(&mut self, p: &str) -> Result<(), Error> {
        if self.eat(p) {
            Ok(())
        } else {
            Err(Error::Syntax)
        }
    }

    fn namespace(&mut self, prefix: &str) -> Result<Option<Namespace>, Error> {
        if prefix == "xml" {
            return Ok(Some(Namespace::Xml));
        }
        match (self.resolve)(prefix) {
            Some(url) if url.is_empty() => Ok(None),
            Some(url) => Ok(Some(Namespace::from_url(&url))),
            None => Err(Error::Namespace),
        }
    }

    fn expr(&mut self) -> Result<Expr, Error> {
        if self.depth >= MAX_DEPTH {
            return Err(Error::Syntax);
        }
        self.depth += 1;
        let e = self.binary(0);
        self.depth -= 1;
        e
    }

    /// The operators from precedence level `level` up (§3.4, §3.5).
    fn binary(&mut self, level: usize) -> Result<Expr, Error> {
        const LEVELS: [&[Op]; 6] = [
            &[Op::Or],
            &[Op::And],
            &[Op::Eq, Op::Ne],
            &[Op::Lt, Op::Le, Op::Gt, Op::Ge],
            &[Op::Add, Op::Sub],
            &[Op::Mul, Op::Div, Op::Mod],
        ];
        let Some(ops) = LEVELS.get(level) else {
            return self.unary();
        };
        let first = self.binary(level + 1)?;
        let mut rest = Vec::new();
        while let Some(Token::Operator(op)) =
            self.next_if(|t| matches!(t, Token::Operator(op) if ops.contains(op)))
        {
            rest.push((op, self.binary(level + 1)?));
        }
        Ok(Expr::chain(first, rest))
    }

    fn unary(&mut self) -> Result<Expr, Error> {
        let mut minus = 0;
        while self.next_if(|t| *t == Token::Operator(Op::Sub)).is_some() {
            minus += 1;
        }
        let first = self.path()?;
        let mut rest = Vec::new();
        while self.next_if(|t| *t == Token::Operator(Op::Union)).is_some() {
            rest.push((Op::Union, self.path()?));
        }
        let e = Expr::chain(first, rest);
        Ok(match minus {
            0 => e,
            // (Two are the conversion to a number.)
            n if n % 2 == 0 => Expr::Negate(Box::new(Expr::Negate(Box::new(e)))),
            _ => Expr::Negate(Box::new(e)),
        })
    }

    fn predicates(&mut self) -> Result<Vec<Expr>, Error> {
        let mut out = Vec::new();
        while self.eat("[") {
            out.push(self.expr()?);
            self.expect("]")?;
        }
        Ok(out)
    }

    fn path(&mut self) -> Result<Expr, Error> {
        let mut steps = Vec::new();
        let start = match self.peek() {
            Some(Token::Punctuation("/")) => {
                self.next();
                if !self.at_step() {
                    return Ok(Expr::Path(Start::Root, steps));
                }
                Start::Root
            }
            Some(Token::Punctuation("//")) => {
                self.next();
                steps.push(DESCENDANTS);
                Start::Root
            }
            Some(Token::Number(_) | Token::Literal(_) | Token::Punctuation("(")) => {
                match self.filter()? {
                    Ok(start) => start,
                    Err(e) => return Ok(e),
                }
            }
            Some(Token::Name(_, name)) => {
                let node_type = matches!(
                    name.as_str(),
                    "comment" | "text" | "processing-instruction" | "node"
                );
                if self.peek_second() == Some(&Token::Punctuation("(")) && !node_type {
                    match self.filter()? {
                        Ok(start) => start,
                        Err(e) => return Ok(e),
                    }
                } else {
                    Start::Context
                }
            }
            _ => Start::Context,
        };
        if !matches!(start, Start::Filter(..)) {
            self.step(&mut steps)?;
        }
        loop {
            if self.eat("//") {
                steps.push(DESCENDANTS);
            } else if !self.eat("/") {
                break;
            }
            self.step(&mut steps)?;
        }
        Ok(Expr::Path(start, steps))
    }

    /// A primary expression: with predicates or steps after it, the start
    /// of a path; else itself (`Err`).
    fn filter(&mut self) -> Result<Result<Start, Expr>, Error> {
        let e = match self.next() {
            Some(Token::Number(n)) => Expr::Number(n),
            Some(Token::Literal(s)) => Expr::Literal(s),
            Some(Token::Punctuation("(")) => {
                let e = self.expr()?;
                self.expect(")")?;
                e
            }
            Some(Token::Name(None, name)) => {
                let (f, least, most) = Function::from_name(&name).ok_or(Error::Syntax)?;
                self.expect("(")?;
                let mut args = Vec::new();
                if !self.eat(")") {
                    loop {
                        args.push(self.expr()?);
                        if !self.eat(",") {
                            break;
                        }
                    }
                    self.expect(")")?;
                }
                if !(least..=most).contains(&args.len()) {
                    return Err(Error::Syntax);
                }
                Expr::Call(f, args)
            }
            _ => return Err(Error::Syntax),
        };
        let predicates = self.predicates()?;
        let goes_on = matches!(self.peek(), Some(Token::Punctuation("/" | "//")));
        Ok(if predicates.is_empty() && !goes_on {
            Err(e)
        } else {
            Ok(Start::Filter(Box::new(e), predicates))
        })
    }

    fn at_step(&mut self) -> bool {
        matches!(
            self.peek(),
            Some(
                Token::Punctuation("." | ".." | "@")
                    | Token::Star
                    | Token::PrefixStar(_)
                    | Token::Name(..)
            )
        )
    }

    fn step(&mut self, steps: &mut Vec<Step>) -> Result<(), Error> {
        for (p, axis) in [(".", Axis::Itself), ("..", Axis::Parent)] {
            if self.eat(p) {
                steps.push(Step {
                    axis,
                    test: NodeTest::Node,
                    predicates: Vec::new(),
                });
                return Ok(());
            }
        }
        let mut axis = Axis::Child;
        if self.eat("@") {
            axis = Axis::Attribute;
        } else if let Some(Token::Name(None, name)) = self.peek()
            && self.peek_second() == Some(&Token::Punctuation("::"))
        {
            axis = Axis::from_name(name).ok_or(Error::Syntax)?;
            self.next();
            self.next();
        }
        let test = match self.next() {
            Some(Token::Star) => NodeTest::Any(None),
            Some(Token::PrefixStar(p)) => NodeTest::Any(Some(self.namespace(&p)?)),
            Some(Token::Name(None, name)) if self.eat("(") => {
                let test = match name.as_str() {
                    "node" => NodeTest::Node,
                    "text" => NodeTest::Text,
                    "comment" => NodeTest::Comment,
                    "processing-instruction" => {
                        let target = self.next_if(|t| matches!(t, Token::Literal(_)));
                        NodeTest::Instruction(match target {
                            Some(Token::Literal(s)) => Some(s),
                            _ => None,
                        })
                    }
                    _ => return Err(Error::Syntax),
                };
                self.expect(")")?;
                test
            }
            Some(Token::Name(prefix, name)) => {
                let ns = match prefix {
                    Some(p) => Some(self.namespace(&p)?),
                    None => None,
                };
                NodeTest::Name(ns, name)
            }
            _ => return Err(Error::Syntax),
        };
        let predicates = self.predicates()?;
        // `//x` as one step, where positions do not matter.
        if axis == Axis::Child
            && steps.last() == Some(&DESCENDANTS)
            && !predicates.iter().any(Expr::is_positional)
        {
            steps.pop();
            axis = Axis::Descendant;
        }
        steps.push(Step {
            axis,
            test,
            predicates,
        });
        Ok(())
    }
}

/// `descendant-or-self::node()`, which `//` stands for.
const DESCENDANTS: Step = Step {
    axis: Axis::DescendantOrSelf,
    test: NodeTest::Node,
    predicates: Vec::new(),
};

/// A parsed expression.
#[derive(Debug, Clone, PartialEq)]
pub struct Expression(Expr);

impl Expression {
    /// Parses an expression; `resolve` gives the namespace URL of a prefix
    /// (`None`: it has none, an error).
    pub fn parse(
        text: &str,
        resolve: &mut dyn FnMut(&str) -> Option<String>,
    ) -> Result<Expression, Error> {
        let mut p = Parser {
            tokens: tokenize(text)?,
            at: 0,
            resolve,
            depth: 0,
        };
        let e = p.expr()?;
        if p.next().is_some() {
            return Err(Error::Syntax);
        }
        Ok(Expression(e))
    }

    /// Its value for the context node `node`.
    pub fn evaluate(&self, dom: &Dom, node: NodeId) -> Result<Value, Error> {
        // An attribute node stands for the attribute of its element.
        let start = match dom.data(node) {
            NodeData::Attr(a) => {
                a.owner
                    .and_then(|owner| {
                        let i = dom.element(owner)?.attributes.iter().position(|x| {
                            x.local_name == a.local_name && x.namespace == a.namespace
                        })?;
                        Some(XNode::Attribute(owner, i))
                    })
                    .unwrap_or(XNode::Node(node))
            }
            _ => XNode::Node(node),
        };
        let owner = match start {
            XNode::Node(n) | XNode::Attribute(n, _) => n,
        };
        let e = Evaluator {
            dom,
            root: dom.root(owner),
            html: dom.is_html_document(dom.node_document(owner)),
            order: OnceCell::new(),
        };
        e.value(
            &self.0,
            Context {
                node: start,
                position: 1,
                size: 1,
            },
        )
    }
}

// ------------------------------------------------------------ evaluation

#[derive(Debug, Clone, Copy)]
struct Context {
    node: XNode,
    position: usize,
    size: usize,
}

struct Evaluator<'a> {
    dom: &'a Dom,
    root: NodeId,
    html: bool,
    /// The positions of the nodes in the tree, once a set needs sorting.
    order: OnceCell<HashMap<NodeId, usize>>,
}

/// `number()` of a string (§4.4).
fn to_number(s: &str) -> f64 {
    let s = s.trim_matches(is_space);
    let digits = s.strip_prefix('-').unwrap_or(s);
    let valid = digits.contains(|c: char| c.is_ascii_digit())
        && digits.chars().all(|c| c.is_ascii_digit() || c == '.')
        && digits.matches('.').count() <= 1;
    if valid {
        s.parse().unwrap_or(f64::NAN)
    } else {
        f64::NAN
    }
}

/// `string()` of a number (§4.2).
fn number_text(n: f64) -> String {
    if n.is_nan() {
        "NaN".into()
    } else if n.is_infinite() {
        if n > 0.0 { "Infinity" } else { "-Infinity" }.into()
    } else if n == 0.0 {
        "0".into()
    } else {
        n.to_string()
    }
}

/// `round()`: the closest integer, the greater of two (§4.4).
fn round(n: f64) -> f64 {
    if !n.is_finite() || n == n.trunc() {
        n
    } else if (-0.5..0.0).contains(&n) {
        -0.0
    } else {
        (n + 0.5).floor()
    }
}

fn compare_numbers(op: Op, a: f64, b: f64) -> bool {
    match op {
        Op::Eq => a == b,
        Op::Ne => a != b,
        Op::Lt => a < b,
        Op::Le => a <= b,
        Op::Gt => a > b,
        Op::Ge => a >= b,
        _ => false,
    }
}

/// The string value of a node (§5).
fn string_of(dom: &Dom, n: XNode) -> String {
    match n {
        XNode::Attribute(el, i) => dom
            .element(el)
            .and_then(|e| e.attributes.get(i))
            .map(|a| a.value.clone())
            .unwrap_or_default(),
        XNode::Node(n) => match dom.data(n) {
            NodeData::Text(s) | NodeData::Comment(s) => s.clone(),
            NodeData::ProcessingInstruction { data, .. } => data.clone(),
            NodeData::Attr(a) => a.value.clone(),
            _ => {
                let mut out = String::new();
                for d in dom.descendants(n) {
                    if let NodeData::Text(s) = dom.data(d) {
                        out.push_str(s);
                    }
                }
                out
            }
        },
    }
}

/// `string()` of a value.
pub fn string(dom: &Dom, v: &Value) -> String {
    match v {
        Value::Nodes(n) => n.first().map(|&n| string_of(dom, n)).unwrap_or_default(),
        Value::Boolean(b) => b.to_string(),
        Value::Number(n) => number_text(*n),
        Value::String(s) => s.clone(),
    }
}

/// `number()` of a value.
pub fn number(dom: &Dom, v: &Value) -> f64 {
    match v {
        Value::Boolean(b) => f64::from(u8::from(*b)),
        Value::Number(n) => *n,
        v => to_number(&string(dom, v)),
    }
}

/// `boolean()` of a value.
pub fn boolean(v: &Value) -> bool {
    match v {
        Value::Nodes(n) => !n.is_empty(),
        Value::Boolean(b) => *b,
        Value::Number(n) => *n != 0.0 && !n.is_nan(),
        Value::String(s) => !s.is_empty(),
    }
}

/// What a function answers of a name: its namespace, prefix and local name.
type NamePart = dyn Fn(Option<&Namespace>, Option<&str>, &str) -> String;

impl Evaluator<'_> {
    fn string_of(&self, n: XNode) -> String {
        string_of(self.dom, n)
    }

    fn string(&self, v: &Value) -> String {
        string(self.dom, v)
    }

    fn number(&self, v: &Value) -> f64 {
        number(self.dom, v)
    }

    /// Comparisons (§3.4).
    fn compare(&self, op: Op, a: &Value, b: &Value) -> bool {
        let equality = matches!(op, Op::Eq | Op::Ne);
        match (a, b) {
            (Value::Nodes(x), Value::Nodes(y)) => {
                let y: Vec<String> = y.iter().map(|&n| self.string_of(n)).collect();
                if op == Op::Eq {
                    let y: HashSet<String> = y.into_iter().collect();
                    return x.iter().any(|&n| y.contains(&self.string_of(n)));
                }
                x.iter().any(|&n| {
                    let s = self.string_of(n);
                    y.iter().any(|t| {
                        if equality {
                            s != *t
                        } else {
                            compare_numbers(op, to_number(&s), to_number(t))
                        }
                    })
                })
            }
            (Value::Nodes(_), Value::Boolean(_)) | (Value::Boolean(_), Value::Nodes(_)) => {
                let n = |v| f64::from(u8::from(boolean(v)));
                compare_numbers(op, n(a), n(b))
            }
            (Value::Nodes(x), other) => x
                .iter()
                .any(|&n| self.compare(op, &Value::String(self.string_of(n)), other)),
            (other, Value::Nodes(y)) => y
                .iter()
                .any(|&n| self.compare(op, other, &Value::String(self.string_of(n)))),
            _ if equality => {
                let equal = if matches!(a, Value::Boolean(_)) || matches!(b, Value::Boolean(_)) {
                    boolean(a) == boolean(b)
                } else if matches!(a, Value::Number(_)) || matches!(b, Value::Number(_)) {
                    self.number(a) == self.number(b)
                } else {
                    self.string(a) == self.string(b)
                };
                equal == (op == Op::Eq)
            }
            _ => compare_numbers(op, self.number(a), self.number(b)),
        }
    }

    fn value(&self, e: &Expr, cx: Context) -> Result<Value, Error> {
        Ok(match e {
            Expr::Number(n) => Value::Number(*n),
            Expr::Literal(s) => Value::String(s.clone()),
            Expr::Negate(e) => Value::Number(-self.number(&self.value(e, cx)?)),
            Expr::Chain(first, rest) => self.chain(first, rest, cx)?,
            Expr::Call(f, args) => self.call(*f, args, cx)?,
            Expr::Path(start, steps) => self.path(start, steps, cx)?,
        })
    }

    fn path(&self, start: &Start, steps: &[Step], cx: Context) -> Result<Value, Error> {
        let mut set = match start {
            Start::Context => vec![cx.node],
            Start::Root => vec![XNode::Node(self.root)],
            Start::Filter(e, predicates) => {
                let mut set = self.nodes(e, cx)?;
                for p in predicates {
                    set = self.filter(set, p)?;
                }
                set
            }
        };
        for s in steps {
            set = self.step(s, &set)?;
        }
        Ok(Value::Nodes(set))
    }

    /// Operators of one precedence level, from the left.
    fn chain(&self, first: &Expr, rest: &[(Op, Expr)], cx: Context) -> Result<Value, Error> {
        let mut left = self.value(first, cx)?;
        match rest.first() {
            Some((op @ (Op::Or | Op::And), _)) => {
                // (The first that decides ends it.)
                let decides = *op == Op::Or;
                let mut last = boolean(&left);
                for (_, e) in rest {
                    if last == decides {
                        break;
                    }
                    last = boolean(&self.value(e, cx)?);
                }
                left = Value::Boolean(last);
            }
            Some((Op::Union, _)) => {
                let Value::Nodes(all) = &mut left else {
                    return Err(Error::Type);
                };
                for (_, e) in rest {
                    all.extend(self.nodes(e, cx)?);
                }
                self.sort(all);
            }
            _ => {
                for (op, e) in rest {
                    let right = self.value(e, cx)?;
                    left = self.apply(*op, &left, &right);
                }
            }
        }
        Ok(left)
    }

    /// An arithmetic operator or a comparison.
    fn apply(&self, op: Op, a: &Value, b: &Value) -> Value {
        let numbers = || (self.number(a), self.number(b));
        Value::Number(match op {
            Op::Add => numbers().0 + numbers().1,
            Op::Sub => numbers().0 - numbers().1,
            Op::Mul => numbers().0 * numbers().1,
            Op::Div => numbers().0 / numbers().1,
            Op::Mod => numbers().0 % numbers().1,
            _ => return Value::Boolean(self.compare(op, a, b)),
        })
    }

    fn nodes(&self, e: &Expr, cx: Context) -> Result<Vec<XNode>, Error> {
        match self.value(e, cx)? {
            Value::Nodes(n) => Ok(n),
            _ => Err(Error::Type),
        }
    }

    /// The nodes of `set` (in the order their positions are counted) for
    /// which the predicate holds.
    fn filter(&self, set: Vec<XNode>, p: &Expr) -> Result<Vec<XNode>, Error> {
        let size = set.len();
        let mut out = Vec::new();
        for (i, node) in set.into_iter().enumerate() {
            let position = i + 1;
            let keep = match self.value(
                p,
                Context {
                    node,
                    position,
                    size,
                },
            )? {
                Value::Number(n) => n == position as f64,
                v => boolean(&v),
            };
            if keep {
                out.push(node);
            }
        }
        Ok(out)
    }

    fn step(&self, s: &Step, from: &[XNode]) -> Result<Vec<XNode>, Error> {
        let mut out = Vec::new();
        for &n in from {
            let mut set = Vec::new();
            self.axis(s.axis, n, &mut |m| {
                if self.matches(s, m) {
                    set.push(m);
                }
            });
            for p in &s.predicates {
                set = self.filter(set, p)?;
            }
            if s.axis.is_reverse() {
                set.reverse();
            }
            out.append(&mut set);
        }
        // (The nodes from one node are in order; so are children and
        // attributes of nodes that are in order, unless one has another.)
        let ordered = from.len() < 2 || matches!(s.axis, Axis::Attribute | Axis::Itself);
        if !ordered {
            self.sort(&mut out);
        }
        Ok(out)
    }

    /// Puts a set in document order, each node once.
    fn sort(&self, set: &mut Vec<XNode>) {
        if set.len() < 2 {
            return;
        }
        let order = self.order.get_or_init(|| {
            std::iter::once(self.root)
                .chain(self.dom.descendants(self.root))
                .enumerate()
                .map(|(i, n)| (n, i))
                .collect()
        });
        let at = |n: &NodeId| order.get(n).copied().unwrap_or(usize::MAX);
        set.sort_by_key(|n| match n {
            XNode::Node(n) => (at(n), 0),
            XNode::Attribute(n, i) => (at(n), i + 1),
        });
        set.dedup();
    }

    /// Calls `f` for the nodes of an axis, in its order.
    fn axis(&self, axis: Axis, from: XNode, f: &mut dyn FnMut(XNode)) {
        let dom = self.dom;
        let visible = |n: &NodeId| !matches!(dom.data(*n), NodeData::DocumentType { .. });
        let node = |n: NodeId| XNode::Node(n);
        // The parent, for which the attributes' is their element.
        let parent = |n: XNode| match n {
            XNode::Node(n) => dom.parent(n),
            XNode::Attribute(el, _) => Some(el),
        };
        match axis {
            Axis::Namespace => {}
            Axis::Itself => f(from),
            Axis::Parent => {
                if let Some(p) = parent(from) {
                    f(node(p));
                }
            }
            Axis::Ancestor | Axis::AncestorOrSelf => {
                if axis == Axis::AncestorOrSelf {
                    f(from);
                }
                let mut cur = parent(from);
                while let Some(n) = cur {
                    f(node(n));
                    cur = dom.parent(n);
                }
            }
            Axis::Attribute => {
                if let XNode::Node(n) = from
                    && let Some(e) = dom.element(n)
                {
                    for (i, a) in e.attributes.iter().enumerate() {
                        // (Namespace declarations are not attributes.)
                        if a.namespace != Some(Namespace::Xmlns) {
                            f(XNode::Attribute(n, i));
                        }
                    }
                }
            }
            Axis::Child => {
                if let XNode::Node(n) = from {
                    dom.children(n).filter(visible).map(node).for_each(f);
                }
            }
            Axis::Descendant | Axis::DescendantOrSelf => {
                if axis == Axis::DescendantOrSelf {
                    f(from);
                }
                if let XNode::Node(n) = from {
                    dom.descendants(n).filter(visible).map(node).for_each(f);
                }
            }
            Axis::FollowingSibling | Axis::PrecedingSibling => {
                let XNode::Node(n) = from else { return };
                let next = |n| {
                    if axis == Axis::FollowingSibling {
                        dom.next_sibling(n)
                    } else {
                        dom.previous_sibling(n)
                    }
                };
                let mut cur = next(n);
                while let Some(n) = cur {
                    if visible(&n) {
                        f(node(n));
                    }
                    cur = next(n);
                }
            }
            Axis::Following => {
                let mut cur = match from {
                    XNode::Node(n) => Some(n),
                    XNode::Attribute(el, _) => {
                        dom.descendants(el)
                            .filter(visible)
                            .map(node)
                            .for_each(&mut *f);
                        Some(el)
                    }
                };
                while let Some(n) = cur {
                    let mut sibling = dom.next_sibling(n);
                    while let Some(s) = sibling {
                        if visible(&s) {
                            f(node(s));
                            dom.descendants(s).map(node).for_each(&mut *f);
                        }
                        sibling = dom.next_sibling(s);
                    }
                    cur = dom.parent(n);
                }
            }
            Axis::Preceding => {
                let mut cur = match from {
                    XNode::Node(n) | XNode::Attribute(n, _) => Some(n),
                };
                while let Some(n) = cur {
                    let mut sibling = dom.previous_sibling(n);
                    while let Some(s) = sibling {
                        if visible(&s) {
                            let inside: Vec<NodeId> = dom.descendants(s).collect();
                            inside.into_iter().rev().map(node).for_each(&mut *f);
                            f(node(s));
                        }
                        sibling = dom.previous_sibling(s);
                    }
                    cur = dom.parent(n);
                }
            }
        }
    }

    fn matches(&self, s: &Step, n: XNode) -> bool {
        // The name of the principal node type of the axis (§2.3).
        let attribute = |ns: &Option<Namespace>, local: &str| match &s.test {
            NodeTest::Node => true,
            NodeTest::Any(t) => t.as_ref().is_none_or(|t| t == ns),
            NodeTest::Name(t, name) => {
                name == local && t.as_ref().map_or(ns.is_none(), |t| t == ns)
            }
            _ => false,
        };
        let id = match n {
            XNode::Attribute(el, i) => {
                let Some(a) = self.dom.element(el).and_then(|e| e.attributes.get(i)) else {
                    return false;
                };
                return if s.axis == Axis::Attribute {
                    attribute(&a.namespace, &a.local_name)
                } else {
                    s.test == NodeTest::Node
                };
            }
            XNode::Node(n) => n,
        };
        let data = self.dom.data(id);
        match (&s.test, data) {
            (NodeTest::Node, _)
            | (NodeTest::Text, NodeData::Text(_))
            | (NodeTest::Comment, NodeData::Comment(_)) => true,
            (NodeTest::Instruction(t), NodeData::ProcessingInstruction { target, .. }) => {
                t.as_ref().is_none_or(|t| **t == **target)
            }
            (NodeTest::Any(t), NodeData::Element(e)) => {
                t.as_ref().is_none_or(|t| *t == e.namespace)
            }
            (NodeTest::Name(t, name), NodeData::Element(e)) => {
                if self.html && e.namespace == Some(Namespace::Html) {
                    name.eq_ignore_ascii_case(&e.local_name)
                        && t.as_ref().is_none_or(|t| *t == e.namespace)
                } else {
                    **name == *e.local_name
                        && t.as_ref()
                            .map_or(e.namespace.is_none(), |t| *t == e.namespace)
                }
            }
            _ => false,
        }
    }

    fn call(&self, f: Function, args: &[Expr], cx: Context) -> Result<Value, Error> {
        let args: Result<Vec<Value>, Error> = args.iter().map(|e| self.value(e, cx)).collect();
        self.function(f, &args?, cx)
    }

    /// The function library (§4). (Apart from [`Evaluator::call`], which
    /// recurses: this one needs much more stack.)
    fn function(&self, f: Function, args: &[Value], cx: Context) -> Result<Value, Error> {
        let text = |i: usize| self.string(&args[i]);
        let nodes = || match &args[0] {
            Value::Nodes(n) => Ok(n),
            _ => Err(Error::Type),
        };
        // The argument, or the context node.
        let text_or_node = || {
            if args.is_empty() {
                self.string_of(cx.node)
            } else {
                text(0)
            }
        };
        let named = |pick: &NamePart| {
            let n = if args.is_empty() {
                Some(cx.node)
            } else {
                nodes()?.first().copied()
            };
            Ok(Value::String(
                match n {
                    Some(XNode::Attribute(el, i)) => self
                        .dom
                        .element(el)
                        .and_then(|e| e.attributes.get(i))
                        .map(|a| pick(a.namespace.as_ref(), a.prefix.as_deref(), &a.local_name)),
                    Some(XNode::Node(n)) => match self.dom.data(n) {
                        NodeData::Element(e) => Some(pick(
                            e.namespace.as_ref(),
                            e.prefix.as_deref(),
                            &e.local_name,
                        )),
                        NodeData::Attr(a) => Some(pick(
                            a.namespace.as_ref(),
                            a.prefix.as_deref(),
                            &a.local_name,
                        )),
                        NodeData::ProcessingInstruction { target, .. } => {
                            Some(pick(None, None, target))
                        }
                        _ => None,
                    },
                    None => None,
                }
                .unwrap_or_default(),
            ))
        };
        Ok(match f {
            Function::Last => Value::Number(cx.size as f64),
            Function::Position => Value::Number(cx.position as f64),
            Function::Count => Value::Number(nodes()?.len() as f64),
            Function::Id => {
                let ids = match &args[0] {
                    Value::Nodes(n) => n
                        .iter()
                        .map(|&n| self.string_of(n))
                        .collect::<Vec<_>>()
                        .join(" "),
                    v => self.string(v),
                };
                let mut wanted: HashSet<&str> =
                    ids.split(is_space).filter(|s| !s.is_empty()).collect();
                let mut found = Vec::new();
                if !wanted.is_empty() {
                    for n in std::iter::once(self.root).chain(self.dom.descendants(self.root)) {
                        // (The first element with an id has it.)
                        if let Some(id) = self.dom.get_attribute(n, "id")
                            && wanted.remove(id)
                        {
                            found.push(XNode::Node(n));
                        }
                    }
                }
                Value::Nodes(found)
            }
            Function::LocalName => named(&|_, _, local| local.to_owned())?,
            Function::NamespaceUri => {
                named(&|ns, _, _| ns.map(|n| n.url().to_owned()).unwrap_or_default())?
            }
            Function::Name => named(&|_, prefix, local| match prefix {
                Some(p) => format!("{p}:{local}"),
                None => local.to_owned(),
            })?,
            Function::String => Value::String(text_or_node()),
            Function::Concat => {
                let mut out = String::new();
                for i in 0..args.len() {
                    out.push_str(&text(i));
                }
                Value::String(out)
            }
            Function::StartsWith => Value::Boolean(text(0).starts_with(&text(1))),
            Function::Contains => Value::Boolean(text(0).contains(&text(1))),
            Function::SubstringBefore => {
                let s = text(0);
                let end = s.find(&text(1)).unwrap_or(0);
                Value::String(s[..end].to_owned())
            }
            Function::SubstringAfter => {
                let (s, t) = (text(0), text(1));
                Value::String(
                    s.find(&t)
                        .map(|i| s[i + t.len()..].to_owned())
                        .unwrap_or_default(),
                )
            }
            Function::Substring => {
                let s = text(0);
                let from = round(self.number(&args[1]));
                let to = match args.get(2) {
                    Some(_) => from + round(self.number(&args[2])),
                    None => f64::INFINITY,
                };
                Value::String(
                    s.chars()
                        .enumerate()
                        .filter(|(i, _)| {
                            let p = (i + 1) as f64;
                            p >= from && p < to
                        })
                        .map(|(_, c)| c)
                        .collect(),
                )
            }
            Function::StringLength => Value::Number(text_or_node().chars().count() as f64),
            Function::NormalizeSpace => Value::String(
                text_or_node()
                    .split(is_space)
                    .filter(|w| !w.is_empty())
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            Function::Translate => {
                let (s, from) = (text(0), text(1));
                let to: Vec<char> = text(2).chars().collect();
                let mut map: HashMap<char, Option<char>> = HashMap::new();
                for (i, c) in from.chars().enumerate() {
                    map.entry(c).or_insert_with(|| to.get(i).copied());
                }
                Value::String(
                    s.chars()
                        .filter_map(|c| map.get(&c).copied().unwrap_or(Some(c)))
                        .collect(),
                )
            }
            Function::Boolean => Value::Boolean(boolean(&args[0])),
            Function::Not => Value::Boolean(!boolean(&args[0])),
            Function::True => Value::Boolean(true),
            Function::False => Value::Boolean(false),
            Function::Lang => {
                let wanted = text(0).to_ascii_lowercase();
                let mut cur = match cx.node {
                    XNode::Node(n) | XNode::Attribute(n, _) => Some(n),
                };
                let mut lang = None;
                while let Some(n) = cur {
                    if let Some(e) = self.dom.element(n) {
                        let html = e.namespace == Some(Namespace::Html);
                        lang = e
                            .attributes
                            .iter()
                            .find(|a| {
                                &*a.local_name == "lang"
                                    && (a.namespace == Some(Namespace::Xml)
                                        || (html && a.namespace.is_none()))
                            })
                            .map(|a| a.value.to_ascii_lowercase());
                        if lang.is_some() {
                            break;
                        }
                    }
                    cur = self.dom.parent(n);
                }
                Value::Boolean(lang.is_some_and(|l| {
                    l.strip_prefix(&wanted)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
                }))
            }
            Function::Number => Value::Number(if args.is_empty() {
                to_number(&self.string_of(cx.node))
            } else {
                self.number(&args[0])
            }),
            Function::Sum => Value::Number(
                nodes()?
                    .iter()
                    .map(|&n| to_number(&self.string_of(n)))
                    .sum(),
            ),
            Function::Floor => Value::Number(self.number(&args[0]).floor()),
            Function::Ceiling => Value::Number(self.number(&args[0]).ceil()),
            Function::Round => Value::Number(round(self.number(&args[0]))),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "<!DOCTYPE html><html lang=en-GB><body><!-- c --><div id=a class=x><p>One \
        <b>two</b></p><p title=t>3</p><p>4.5</p></div><div id=b><ul><li>1<li>2<li>3</ul>\
        <svg><rect id=r /></svg></div></body></html>";

    fn eval(text: &str) -> Result<Value, Error> {
        let mut dom = Dom::new();
        let document = crate::parse_document(&mut dom, PAGE, crate::ParseOptions::default());
        Expression::parse(text, &mut |p| match p {
            "svg" => Some("http://www.w3.org/2000/svg".into()),
            "h" => Some("http://www.w3.org/1999/xhtml".into()),
            _ => None,
        })?
        .evaluate(&dom, document)
    }

    /// `string()` of the nodes, joined.
    fn strings(text: &str) -> String {
        let count = match eval(text) {
            Ok(Value::Nodes(n)) => n.len(),
            other => return format!("{other:?}"),
        };
        (1..=count)
            .map(|i| match eval(&format!("string(({text})[{i}])")) {
                Ok(Value::String(s)) => s,
                other => format!("{other:?}"),
            })
            .collect::<Vec<_>>()
            .join("|")
    }

    fn number(text: &str) -> f64 {
        match eval(text) {
            Ok(Value::Number(n)) => n,
            other => panic!("{text}: {other:?}"),
        }
    }

    #[test]
    fn location_paths() {
        assert_eq!(strings("//p"), "One two|3|4.5");
        assert_eq!(strings("//P[2]"), "3");
        assert_eq!(strings("/html/body/div/p[last()]"), "4.5");
        assert_eq!(strings("//li[position() > 1]"), "2|3");
        assert_eq!(strings("//b/ancestor::div/@id"), "a");
        assert_eq!(strings("//li[2]/preceding-sibling::li[1]"), "1");
        assert_eq!(strings("//li[3]/preceding::p[1]"), "4.5");
        assert_eq!(strings("//p[@title]/following::li"), "1|2|3");
        assert_eq!(strings("//li[3] | //p[1] | //li[3]"), "One two|3");
        assert_eq!(strings("(//p)[2]/../@class"), "x");
        assert_eq!(strings("id('b a')/@id"), "a|b");
        assert_eq!(strings("//comment()"), " c ");
        assert_eq!(strings("//div[ul]//text()[. = '2']"), "2");
        assert_eq!(strings("//div/*[self::p or self::ul][1]"), "One two|123");
        assert_eq!(strings("//rect"), "");
        assert_eq!(strings("//svg:rect/@id"), "r");
        assert_eq!(strings("//h:b"), "two");
        assert_eq!(number("count(/node())"), 1.0);
        assert_eq!(number("count(//li/ancestor-or-self::*)"), 7.0);
        assert_eq!(number("count(//*[lang('en')])"), number("count(//*)"));
    }

    #[test]
    fn values_and_functions() {
        assert_eq!(number("1 + 2 * 3 - 8 div 4 mod 3"), 5.0);
        assert_eq!(number("- - 2 + sum(//li)"), 8.0);
        assert_eq!(number("round(-2.5) + round(2.5) + floor(-0.5)"), 0.0);
        assert!(number("number('1e3')").is_nan());
        assert_eq!(number("string-length('\u{1F600}a')"), 2.0);
        let string = |text: &str| match eval(text) {
            Ok(Value::String(s)) => s,
            other => format!("{other:?}"),
        };
        assert_eq!(string("substring('12345', 1.5, 2.6)"), "234");
        assert_eq!(string("substring('12345', 0 div 0, 3)"), "");
        assert_eq!(string("substring-before('a-b', '-')"), "a");
        assert_eq!(string("substring-after('a-b', '-')"), "b");
        assert_eq!(string("translate('bar', 'abc', 'AB')"), "BAr");
        assert_eq!(string("normalize-space('  a \n b ')"), "a b");
        assert_eq!(
            string("concat(1 div 0, 0.5, true(), -0)"),
            "Infinity0.5true0"
        );
        assert_eq!(string("name(//svg:rect)"), "rect");
        let truth = |text: &str| eval(text) == Ok(Value::Boolean(true));
        assert!(truth("//li = 2 and //li != 2 and not(//li = 4)"));
        assert!(truth("'a' = 'a' and 1 < 2 and true() = 'x' and //li > 2"));
        assert!(truth(
            "boolean(//li) and not(boolean(//nothing)) and //li = //li[2]"
        ));
        // Names that are operators elsewhere.
        assert!(truth(
            "not(div) and count(//div) div 2 = 1 and * mod 1 != 0 or true()"
        ));
    }

    #[test]
    fn errors() {
        for bad in [
            "",
            "//",
            "a b",
            "p[",
            "p]",
            "1 +",
            "foo()",
            "count()",
            "$x",
            "'a",
            "a::b",
            "@@a",
            "position(1)",
            "#",
            "..[1]",
        ] {
            assert_eq!(eval(bad), Err(Error::Syntax), "{bad}");
        }
        assert_eq!(eval("//q:p"), Err(Error::Namespace));
        assert_eq!(eval("count(1)"), Err(Error::Type));
        assert_eq!(eval("1 | 2"), Err(Error::Type));
        let deep = "(".repeat(100_000);
        assert_eq!(eval(&deep), Err(Error::Syntax));
    }

    // (Looking a token ahead costs the same wherever it is: this takes
    // minutes if it does not.)
    #[test]
    fn long_argument_lists() {
        let names = vec!["title"; 50_000].join(",");
        assert_eq!(
            eval(&format!("concat({names})")),
            Ok(Value::String(String::new()))
        );
        let steps = vec!["self::node()"; 50_000].join("/");
        assert_eq!(eval(&steps).map(|v| boolean(&v)), Ok(true));
    }

    #[test]
    fn long_chains() {
        assert_eq!(number(&vec!["1"; 100_000].join("+")), 100_000.0);
        assert_eq!(number(&format!("9{}", " - 1 + 1".repeat(50_000))), 9.0);
        assert_eq!(
            eval(&vec!["//p"; 1000].join("|")).map(|v| boolean(&v)),
            Ok(true)
        );
        assert_eq!(
            eval(&format!("{}true()", "false() or ".repeat(50_000))),
            Ok(Value::Boolean(true))
        );
        // The first operand that decides ends the evaluation.
        assert_eq!(
            eval("1 = 1 or count(1) or count(2)"),
            Ok(Value::Boolean(true))
        );
        assert_eq!(eval("1 and 0 and count(1)"), Ok(Value::Boolean(false)));
        assert_eq!(eval("0 or 0 or count(1)"), Err(Error::Type));
        assert_eq!(number("100 div 5 div 2 * 3 mod 4"), 2.0);
        assert_eq!(eval("3 > 2 > 1"), Ok(Value::Boolean(false)));
        assert_eq!(eval("//p | 1"), Err(Error::Type));
    }

    /// Runs `f` on a thread with `stack` bytes of stack.
    fn on_stack(stack: usize, f: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(stack)
            .spawn(f)
            .expect("spawns")
            .join()
            .expect("does not panic");
    }

    /// Expressions nested `depth` deep in every way that nests, with chains
    /// `length` long on every precedence level at each depth.
    fn nested(depth: usize, length: usize) -> Vec<String> {
        let chains: String = ["* 1", "+ 1", "< 1", "= 1", "and 1", "or 1"]
            .iter()
            .map(|op| format!(" {op}").repeat(length))
            .collect();
        // (With how many expressions each is inside the one around it.)
        [
            ("(", ")", 1),
            ("- (", ")", 1),
            ("- string(", ")", 1),
            ("- concat('', ", ")", 1),
            ("- count((//p)[", "][1]/. | //b)", 2),
            ("- count(//p[", "] | //b)", 2),
        ]
        .iter()
        .map(|(open, close, levels)| {
            let n = depth / levels;
            format!(
                "{}1{}",
                open.repeat(n),
                format!("{chains}{close}").repeat(n)
            )
        })
        .collect()
    }

    // Half the stack of a renderer (8 MiB): scripts may have used the rest.
    #[test]
    fn nested_chains_do_not_overflow_the_stack() {
        for (depth, length) in [(MAX_DEPTH - 2, 1), (MAX_DEPTH - 2, 40), (5000, 3)] {
            for text in nested(depth, length) {
                let start = text[..12].to_owned();
                on_stack(4 << 20, move || {
                    let parsed = Expression::parse(&text, &mut |_| None);
                    if depth >= MAX_DEPTH {
                        assert_eq!(parsed, Err(Error::Syntax), "{start}");
                        return;
                    }
                    let parsed = parsed.expect("parses");
                    assert_eq!(parsed.clone(), parsed);
                    let mut dom = Dom::new();
                    // (One node a set, or the time grows with the depth's power.)
                    let page = "<p><b>1</b></p>";
                    let options = crate::ParseOptions::default();
                    let document = crate::parse_document(&mut dom, page, options);
                    assert!(parsed.evaluate(&dom, document).is_ok(), "{start}");
                });
            }
        }
    }
}
