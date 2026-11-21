//! Parsing tokens into component values, rules and declarations.
//!
//! <https://www.w3.org/TR/css-syntax-3/#parsing>
//!
//! The input is first turned into a tree of [`ComponentValue`]s (blocks and
//! functions matched), and the rule/declaration algorithms then run over
//! slices of that tree. This is equivalent to the specification's
//! token-stream formulation, because "consume a component value" on a
//! `{`/`[`/`(`/function token always consumes the whole block.

use crate::tokenizer::{
    ErrorKind, ParseError, SourceLocation, Token, Tokenizer, TokenizerOptions, preprocess,
};

/// The kind of a simple block, by its opening token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockKind {
    /// `{ … }`
    Curly,
    /// `[ … ]`
    Square,
    /// `( … )`
    Paren,
}

/// A simple block.
///
/// <https://www.w3.org/TR/css-syntax-3/#simple-block>
#[derive(Debug, Clone, PartialEq)]
pub struct SimpleBlock {
    /// The associated token.
    pub kind: BlockKind,
    /// The block's contents.
    pub contents: Vec<ComponentValue>,
    /// Location of the opening token.
    pub location: SourceLocation,
}

/// A function.
///
/// <https://www.w3.org/TR/css-syntax-3/#function>
#[derive(Debug, Clone, PartialEq)]
pub struct Function {
    /// The function name (as written; compare ASCII case-insensitively).
    pub name: Box<str>,
    /// The arguments, as component values (commas included).
    pub arguments: Vec<ComponentValue>,
    /// Location of the function token.
    pub location: SourceLocation,
}

/// Drops nested component values iteratively, so arbitrarily deep trees
/// (e.g. 100 000 `(`) don't overflow the stack.
fn drop_iteratively(values: &mut Vec<ComponentValue>) {
    if !values
        .iter()
        .any(|v| matches!(v, ComponentValue::Block(_) | ComponentValue::Function(_)))
    {
        return;
    }
    let mut stack = std::mem::take(values);
    while let Some(v) = stack.pop() {
        match v {
            ComponentValue::Block(mut b) => stack.append(&mut b.contents),
            ComponentValue::Function(mut f) => stack.append(&mut f.arguments),
            ComponentValue::Token(..) => {}
        }
    }
}

impl Drop for SimpleBlock {
    fn drop(&mut self) {
        drop_iteratively(&mut self.contents);
    }
}

impl Drop for Function {
    fn drop(&mut self) {
        drop_iteratively(&mut self.arguments);
    }
}

/// A component value: a preserved token, a function or a simple block.
///
/// <https://www.w3.org/TR/css-syntax-3/#component-value>
#[derive(Debug, Clone, PartialEq)]
pub enum ComponentValue {
    /// A preserved token (never [`Token::Function`] or an opening bracket).
    Token(Token, SourceLocation),
    /// A function.
    Function(Function),
    /// A simple block.
    Block(SimpleBlock),
}

impl ComponentValue {
    /// The preserved token, if this is one.
    pub fn token(&self) -> Option<&Token> {
        match self {
            ComponentValue::Token(t, _) => Some(t),
            _ => None,
        }
    }

    /// Where this component value starts.
    pub fn location(&self) -> SourceLocation {
        match self {
            ComponentValue::Token(_, l) => *l,
            ComponentValue::Function(f) => f.location,
            ComponentValue::Block(b) => b.location,
        }
    }

    /// Whether this is a `<whitespace-token>`.
    pub fn is_whitespace(&self) -> bool {
        matches!(self, ComponentValue::Token(Token::Whitespace, _))
    }

    /// The identifier, if this is an `<ident-token>`.
    pub fn ident(&self) -> Option<&str> {
        match self {
            ComponentValue::Token(Token::Ident(s), _) => Some(s),
            _ => None,
        }
    }

    /// Whether this is an `<ident-token>` matching `name` ASCII case-insensitively.
    pub fn is_ident(&self, name: &str) -> bool {
        self.ident().is_some_and(|s| s.eq_ignore_ascii_case(name))
    }

    /// Whether this is the `<delim-token>` `c`.
    pub fn is_delim(&self, c: char) -> bool {
        matches!(self, ComponentValue::Token(Token::Delim(d), _) if *d == c)
    }

    /// The function, if this is one.
    pub fn function(&self) -> Option<&Function> {
        match self {
            ComponentValue::Function(f) => Some(f),
            _ => None,
        }
    }

    /// The block, if this is one.
    pub fn block(&self) -> Option<&SimpleBlock> {
        match self {
            ComponentValue::Block(b) => Some(b),
            _ => None,
        }
    }
}

/// A qualified rule (e.g. a style rule): prelude and `{}` block contents.
///
/// <https://www.w3.org/TR/css-syntax-3/#qualified-rule>
#[derive(Debug, Clone, PartialEq)]
pub struct QualifiedRule {
    /// The prelude (e.g. the selector), whitespace preserved.
    pub prelude: Vec<ComponentValue>,
    /// The raw contents of the `{}` block; parse them with [`parse_block_contents`].
    pub block: Vec<ComponentValue>,
    /// Location of the rule's first token.
    pub location: SourceLocation,
}

/// An at-rule.
///
/// <https://www.w3.org/TR/css-syntax-3/#at-rule>
#[derive(Debug, Clone, PartialEq)]
pub struct AtRule {
    /// The name, without `@`.
    pub name: Box<str>,
    /// The prelude.
    pub prelude: Vec<ComponentValue>,
    /// The raw contents of the `{}` block, if it has one.
    pub block: Option<Vec<ComponentValue>>,
    /// Location of the at-keyword.
    pub location: SourceLocation,
}

/// A rule.
#[derive(Debug, Clone, PartialEq)]
pub enum Rule {
    /// A qualified rule.
    Qualified(QualifiedRule),
    /// An at-rule.
    At(AtRule),
}

/// A declaration.
///
/// <https://www.w3.org/TR/css-syntax-3/#declaration>
#[derive(Debug, Clone, PartialEq)]
pub struct Declaration {
    /// The property name (as written).
    pub name: Box<str>,
    /// The value, with `!important` and surrounding whitespace removed.
    pub value: Vec<ComponentValue>,
    /// The `!important` flag.
    pub important: bool,
    /// Location of the name.
    pub location: SourceLocation,
}

/// An item in a block's contents (or a list of declarations).
#[derive(Debug, Clone, PartialEq)]
pub enum BlockItem {
    /// A declaration.
    Declaration(Declaration),
    /// A nested rule.
    Rule(Rule),
    /// Something invalid that was skipped.
    Error(ParseError),
}

/// The result of a parsing entry point, plus all parse errors recorded.
#[derive(Debug, Clone, PartialEq)]
pub struct Parsed<T> {
    /// The result.
    pub output: T,
    /// Parse errors (tokenizer and parser), in source order of detection.
    pub errors: Vec<ParseError>,
}

/// Turns text into a component value tree (iteratively: nesting depth is unbounded).
fn build(input: &str, options: TokenizerOptions) -> (Vec<ComponentValue>, Vec<ParseError>) {
    let text = preprocess(input);
    let mut tok = Tokenizer::with_options(&text, options);
    enum Open {
        Block(BlockKind, SourceLocation),
        Function(Box<str>, SourceLocation),
    }
    let mut stack: Vec<(Open, Vec<ComponentValue>)> = Vec::new();
    let mut current: Vec<ComponentValue> = Vec::new();
    let mut errors = Vec::new();
    while let Some((token, start)) = tok.next_token() {
        let loc = tok.location_of(start);
        let closes = |open: &Open| -> bool {
            matches!(
                (open, &token),
                (Open::Block(BlockKind::Curly, _), Token::CloseCurly)
                    | (Open::Block(BlockKind::Square, _), Token::CloseSquare)
                    | (Open::Block(BlockKind::Paren, _), Token::CloseParen)
                    | (Open::Function(..), Token::CloseParen)
            )
        };
        match token {
            Token::OpenCurly => {
                stack.push((
                    Open::Block(BlockKind::Curly, loc),
                    std::mem::take(&mut current),
                ));
            }
            Token::OpenSquare => {
                stack.push((
                    Open::Block(BlockKind::Square, loc),
                    std::mem::take(&mut current),
                ));
            }
            Token::OpenParen => {
                stack.push((
                    Open::Block(BlockKind::Paren, loc),
                    std::mem::take(&mut current),
                ));
            }
            Token::Function(ref name) => {
                stack.push((
                    Open::Function(name.clone(), loc),
                    std::mem::take(&mut current),
                ));
            }
            _ if stack.last().is_some_and(|(open, _)| closes(open)) => {
                let Some((open, parent)) = stack.pop() else {
                    unreachable!()
                };
                let contents = std::mem::replace(&mut current, parent);
                current.push(close(open, contents));
            }
            Token::CloseCurly | Token::CloseSquare | Token::CloseParen => {
                errors.push(ParseError {
                    kind: ErrorKind::UnmatchedClose,
                    location: loc,
                });
                current.push(ComponentValue::Token(token, loc));
            }
            token => current.push(ComponentValue::Token(token, loc)),
        }
    }
    fn close(open: Open, contents: Vec<ComponentValue>) -> ComponentValue {
        match open {
            Open::Block(kind, location) => ComponentValue::Block(SimpleBlock {
                kind,
                contents,
                location,
            }),
            Open::Function(name, location) => ComponentValue::Function(Function {
                name,
                arguments: contents,
                location,
            }),
        }
    }
    let eof = tok.location_of(text.len());
    while let Some((open, parent)) = stack.pop() {
        errors.push(ParseError {
            kind: ErrorKind::EofInBlock,
            location: eof,
        });
        let contents = std::mem::replace(&mut current, parent);
        current.push(close(open, contents));
    }
    let mut all = tok.take_errors();
    all.extend(errors);
    all.sort_by_key(|e| e.location.offset);
    (current, all)
}

/// A cursor that owns a list of component values and moves them out as it
/// advances (so large or deeply nested values are never cloned).
#[derive(Debug)]
struct Cursor {
    items: Vec<ComponentValue>,
    pos: usize,
    /// Location used for errors at the end of input.
    eof: SourceLocation,
}

impl Cursor {
    fn new(items: Vec<ComponentValue>) -> Self {
        let eof = items.last().map(|c| c.location()).unwrap_or_default();
        Cursor { items, pos: 0, eof }
    }

    fn peek(&self) -> Option<&ComponentValue> {
        self.items.get(self.pos)
    }

    fn peek_at(&self, i: usize) -> Option<&ComponentValue> {
        self.items.get(i)
    }

    fn peek_token(&self) -> Option<&Token> {
        self.peek().and_then(ComponentValue::token)
    }

    /// Moves the next item out.
    fn next(&mut self) -> Option<ComponentValue> {
        let slot = self.items.get_mut(self.pos)?;
        self.pos += 1;
        let loc = slot.location();
        Some(std::mem::replace(
            slot,
            ComponentValue::Token(Token::Whitespace, loc),
        ))
    }

    fn skip(&mut self) {
        if self.pos < self.items.len() {
            self.pos += 1;
        }
    }

    fn skip_whitespace(&mut self) {
        while self.peek().is_some_and(ComponentValue::is_whitespace) {
            self.pos += 1;
        }
    }

    fn location(&self) -> SourceLocation {
        self.peek().map_or(self.eof, ComponentValue::location)
    }

    fn at_end(&self) -> bool {
        self.pos >= self.items.len()
    }
}

fn err(kind: ErrorKind, location: SourceLocation) -> ParseError {
    ParseError { kind, location }
}

/// <https://www.w3.org/TR/css-syntax-3/#consume-list-of-rules>
fn consume_rule_list(c: &mut Cursor, top_level: bool) -> Vec<Result<Rule, ParseError>> {
    let mut rules = Vec::new();
    loop {
        match c.peek_token() {
            None if c.at_end() => return rules,
            Some(Token::Whitespace) => c.skip(),
            Some(Token::Cdo | Token::Cdc) if top_level => c.skip(),
            Some(Token::AtKeyword(_)) => rules.push(Ok(consume_at_rule(c, false))),
            _ => rules.push(consume_qualified_rule(c, false, false).map(Rule::Qualified)),
        }
    }
}

/// Moves a `{}` block's contents out of the cursor.
fn take_block(c: &mut Cursor) -> Vec<ComponentValue> {
    match c.next() {
        Some(ComponentValue::Block(mut b)) => std::mem::take(&mut b.contents),
        _ => Vec::new(),
    }
}

/// <https://www.w3.org/TR/css-syntax-3/#consume-at-rule>
fn consume_at_rule(c: &mut Cursor, nested: bool) -> Rule {
    let location = c.location();
    let name = match c.next() {
        Some(ComponentValue::Token(Token::AtKeyword(n), _)) => n,
        _ => Box::from(""),
    };
    let mut prelude = Vec::new();
    loop {
        match c.peek() {
            None => break,
            Some(ComponentValue::Token(Token::Semicolon, _)) => {
                c.skip();
                break;
            }
            Some(ComponentValue::Token(Token::CloseCurly, _)) if nested => break,
            Some(ComponentValue::Block(b)) if b.kind == BlockKind::Curly => {
                let block = take_block(c);
                return Rule::At(AtRule {
                    name,
                    prelude,
                    block: Some(block),
                    location,
                });
            }
            Some(_) => prelude.extend(c.next()),
        }
    }
    Rule::At(AtRule {
        name,
        prelude,
        block: None,
        location,
    })
}

/// Whether the prelude starts like a custom property declaration (`--x:`).
fn looks_like_custom_property(prelude: &[ComponentValue]) -> bool {
    let mut it = prelude.iter().filter(|c| !c.is_whitespace());
    matches!(
        (it.next(), it.next()),
        (Some(ComponentValue::Token(Token::Ident(n), _)), Some(ComponentValue::Token(Token::Colon, _)))
            if n.starts_with("--")
    )
}

/// <https://www.w3.org/TR/css-syntax-3/#consume-a-qualified-rule>
fn consume_qualified_rule(
    c: &mut Cursor,
    nested: bool,
    stop_at_semicolon: bool,
) -> Result<QualifiedRule, ParseError> {
    let location = c.location();
    let mut prelude = Vec::new();
    loop {
        match c.peek() {
            None => return Err(err(ErrorKind::InvalidRule, location)),
            Some(ComponentValue::Token(Token::Semicolon, _)) if stop_at_semicolon => {
                return Err(err(ErrorKind::InvalidRule, location));
            }
            Some(ComponentValue::Token(Token::CloseCurly, _)) if nested => {
                return Err(err(ErrorKind::InvalidRule, location));
            }
            Some(ComponentValue::Block(b)) if b.kind == BlockKind::Curly => {
                let block = take_block(c);
                if looks_like_custom_property(&prelude) {
                    if nested {
                        consume_bad_declaration_remnants(c, nested);
                    }
                    return Err(err(ErrorKind::InvalidRule, location));
                }
                return Ok(QualifiedRule {
                    prelude,
                    block,
                    location,
                });
            }
            Some(_) => prelude.extend(c.next()),
        }
    }
}

/// <https://www.w3.org/TR/css-syntax-3/#consume-the-remnants-of-a-bad-declaration>
fn consume_bad_declaration_remnants(c: &mut Cursor, nested: bool) {
    loop {
        match c.peek_token() {
            None if c.at_end() => return,
            Some(Token::Semicolon) => {
                c.skip();
                return;
            }
            Some(Token::CloseCurly) if nested => return,
            _ => c.skip(),
        }
    }
}

/// Checks, without consuming, whether a declaration starts at the cursor;
/// returns the index just past its value.
///
/// `stop_at_semicolon` is false only for "parse a declaration", which takes
/// the whole input as the value.
fn declaration_end(c: &Cursor, nested: bool, stop_at_semicolon: bool) -> Option<usize> {
    let name = match c.peek_token() {
        Some(Token::Ident(n)) => n,
        _ => return None,
    };
    let mut i = c.pos + 1;
    while c.peek_at(i).is_some_and(ComponentValue::is_whitespace) {
        i += 1;
    }
    if !matches!(
        c.peek_at(i).and_then(ComponentValue::token),
        Some(Token::Colon)
    ) {
        return None;
    }
    i += 1;
    let value_start = i;
    loop {
        match c.peek_at(i) {
            None => break,
            Some(ComponentValue::Token(Token::Semicolon, _)) if stop_at_semicolon => break,
            Some(ComponentValue::Token(Token::CloseCurly, _)) if nested => break,
            Some(_) => i += 1,
        }
    }
    if !name.starts_with("--") {
        // A top-level {}-block is only allowed as the entire value.
        let value = &c.items[value_start..i];
        let is_curly = |v: &ComponentValue| matches!(v, ComponentValue::Block(b) if b.kind == BlockKind::Curly);
        if value.iter().any(is_curly) {
            let mut significant = value.iter().filter(|v| !v.is_whitespace());
            let only_block = significant.next().is_some_and(is_curly) && {
                // Allow a trailing `!important`.
                let rest: Vec<&ComponentValue> = significant.collect();
                rest.is_empty()
                    || (rest.len() == 2 && rest[0].is_delim('!') && rest[1].is_ident("important"))
            };
            if !only_block {
                return None;
            }
        }
    }
    Some(i)
}

/// <https://www.w3.org/TR/css-syntax-3/#consume-a-declaration>
fn consume_declaration(
    c: &mut Cursor,
    nested: bool,
    stop_at_semicolon: bool,
) -> Option<Declaration> {
    let Some(end) = declaration_end(c, nested, stop_at_semicolon) else {
        consume_bad_declaration_remnants(c, nested);
        return None;
    };
    let location = c.location();
    let name = match c.next() {
        Some(ComponentValue::Token(Token::Ident(n), _)) => n,
        _ => Box::from(""),
    };
    c.skip_whitespace();
    c.skip(); // the colon
    c.skip_whitespace();
    let mut value = Vec::new();
    while c.pos < end {
        value.extend(c.next());
    }
    let important = strip_important(&mut value);
    while value.last().is_some_and(ComponentValue::is_whitespace) {
        value.pop();
    }
    Some(Declaration {
        name,
        value,
        important,
        location,
    })
}

/// Removes a trailing `! important` (ASCII case-insensitive) and returns whether it was there.
fn strip_important(value: &mut Vec<ComponentValue>) -> bool {
    let non_ws: Vec<usize> = value
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, v)| !v.is_whitespace())
        .map(|(i, _)| i)
        .take(2)
        .collect();
    if let [last, prev] = non_ws[..]
        && value[last].is_ident("important")
        && value[prev].is_delim('!')
    {
        value.truncate(prev);
        return true;
    }
    false
}

/// <https://www.w3.org/TR/css-syntax-3/#consume-block-contents>
fn consume_block_contents(c: &mut Cursor) -> Vec<BlockItem> {
    let mut items = Vec::new();
    loop {
        match c.peek_token() {
            None if c.at_end() => return items,
            Some(Token::Whitespace | Token::Semicolon) => c.skip(),
            Some(Token::CloseCurly) => {
                // Only reachable at the top level of a string input: the
                // specification returns here, dropping the rest.
                return items;
            }
            Some(Token::AtKeyword(_)) => items.push(BlockItem::Rule(consume_at_rule(c, true))),
            _ => {
                if declaration_end(c, true, true).is_some() {
                    if let Some(decl) = consume_declaration(c, true, true) {
                        items.push(BlockItem::Declaration(decl));
                    }
                    continue;
                }
                match consume_qualified_rule(c, true, true) {
                    Ok(rule) => items.push(BlockItem::Rule(Rule::Qualified(rule))),
                    Err(e) => items.push(BlockItem::Error(e)),
                }
            }
        }
    }
}

/// The CSS Syntax 2021 "consume a list of declarations" (declarations and
/// at-rules; anything else is skipped up to the next `;`).
fn consume_declaration_list(c: &mut Cursor) -> Vec<BlockItem> {
    let mut items = Vec::new();
    loop {
        match c.peek_token() {
            None if c.at_end() => return items,
            Some(Token::Whitespace | Token::Semicolon) => c.skip(),
            Some(Token::AtKeyword(_)) => items.push(BlockItem::Rule(consume_at_rule(c, false))),
            Some(Token::Ident(_)) => {
                let location = c.location();
                let mut temp = Vec::new();
                while !matches!(c.peek_token(), Some(Token::Semicolon)) && !c.at_end() {
                    temp.extend(c.next());
                }
                let mut sub = Cursor::new(temp);
                match consume_declaration(&mut sub, false, false) {
                    Some(d) => items.push(BlockItem::Declaration(d)),
                    None => items.push(BlockItem::Error(err(
                        ErrorKind::InvalidDeclaration,
                        location,
                    ))),
                }
            }
            _ => {
                let location = c.location();
                while !matches!(c.peek_token(), Some(Token::Semicolon)) && !c.at_end() {
                    c.skip();
                }
                items.push(BlockItem::Error(err(
                    ErrorKind::InvalidDeclaration,
                    location,
                )));
            }
        }
    }
}

fn collect_errors<T>(output: T, mut errors: Vec<ParseError>, extra: &[ParseError]) -> Parsed<T> {
    errors.extend_from_slice(extra);
    Parsed { output, errors }
}

fn rule_errors(rules: &[Result<Rule, ParseError>]) -> Vec<ParseError> {
    rules
        .iter()
        .filter_map(|r| r.as_ref().err().copied())
        .collect()
}

fn item_errors(items: &[BlockItem]) -> Vec<ParseError> {
    items
        .iter()
        .filter_map(|i| match i {
            BlockItem::Error(e) => Some(*e),
            _ => None,
        })
        .collect()
}

/// Parses `input` into a list of component values.
///
/// <https://www.w3.org/TR/css-syntax-3/#parse-a-list-of-component-values>
pub fn parse_component_values(input: &str) -> Parsed<Vec<ComponentValue>> {
    parse_component_values_with_options(input, TokenizerOptions::default())
}

/// [`parse_component_values`] with tokenizer options.
pub fn parse_component_values_with_options(
    input: &str,
    options: TokenizerOptions,
) -> Parsed<Vec<ComponentValue>> {
    let (output, errors) = build(input, options);
    Parsed { output, errors }
}

/// Parses a single component value (surrounding whitespace allowed).
///
/// <https://www.w3.org/TR/css-syntax-3/#parse-a-component-value>
pub fn parse_one_component_value(input: &str) -> Parsed<Result<ComponentValue, ParseError>> {
    let (cvs, errors) = build(input, TokenizerOptions::default());
    let mut c = Cursor::new(cvs);
    c.skip_whitespace();
    let result = match c.next() {
        None => Err(err(ErrorKind::Empty, c.eof)),
        Some(v) => {
            c.skip_whitespace();
            if c.at_end() {
                Ok(v)
            } else {
                Err(err(ErrorKind::ExtraInput, c.location()))
            }
        }
    };
    let extra: Vec<ParseError> = result.as_ref().err().copied().into_iter().collect();
    collect_errors(result, errors, &extra)
}

/// Parses a stylesheet (top level: `<!--`/`-->` are ignored between rules).
/// Invalid rules are returned as `Err` items in place.
///
/// <https://www.w3.org/TR/css-syntax-3/#parse-a-stylesheet>
pub fn parse_stylesheet(input: &str) -> Parsed<Vec<Result<Rule, ParseError>>> {
    let (cvs, errors) = build(input, TokenizerOptions::default());
    let rules = consume_rule_list(&mut Cursor::new(cvs), true);
    let extra = rule_errors(&rules);
    collect_errors(rules, errors, &extra)
}

/// Parses a list of rules (not top level).
///
/// <https://www.w3.org/TR/css-syntax-3/#parse-a-list-of-rules>
pub fn parse_rule_list(input: &str) -> Parsed<Vec<Result<Rule, ParseError>>> {
    let (cvs, errors) = build(input, TokenizerOptions::default());
    let rules = consume_rule_list(&mut Cursor::new(cvs), false);
    let extra = rule_errors(&rules);
    collect_errors(rules, errors, &extra)
}

/// Parses a list of rules from component values (e.g. an at-rule's block).
pub fn parse_rule_list_from(values: Vec<ComponentValue>) -> Vec<Result<Rule, ParseError>> {
    consume_rule_list(&mut Cursor::new(values), false)
}

/// Parses a single rule.
///
/// <https://www.w3.org/TR/css-syntax-3/#parse-a-rule>
pub fn parse_one_rule(input: &str) -> Parsed<Result<Rule, ParseError>> {
    let (cvs, errors) = build(input, TokenizerOptions::default());
    let mut c = Cursor::new(cvs);
    c.skip_whitespace();
    let result = if c.at_end() {
        Err(err(ErrorKind::Empty, c.eof))
    } else {
        let rule = if matches!(c.peek_token(), Some(Token::AtKeyword(_))) {
            Ok(consume_at_rule(&mut c, false))
        } else {
            consume_qualified_rule(&mut c, false, false).map(Rule::Qualified)
        };
        c.skip_whitespace();
        match rule {
            Ok(_) if !c.at_end() => Err(err(ErrorKind::ExtraInput, c.location())),
            other => other,
        }
    };
    let extra: Vec<ParseError> = result.as_ref().err().copied().into_iter().collect();
    collect_errors(result, errors, &extra)
}

/// Parses a single declaration; the value extends to the end of input.
///
/// <https://www.w3.org/TR/css-syntax-3/#parse-a-declaration>
pub fn parse_one_declaration(input: &str) -> Parsed<Result<Declaration, ParseError>> {
    let (cvs, errors) = build(input, TokenizerOptions::default());
    let mut c = Cursor::new(cvs);
    c.skip_whitespace();
    let result = if c.at_end() {
        Err(err(ErrorKind::Empty, c.eof))
    } else {
        let location = c.location();
        consume_declaration(&mut c, false, false)
            .ok_or(err(ErrorKind::InvalidDeclaration, location))
    };
    let extra: Vec<ParseError> = result.as_ref().err().copied().into_iter().collect();
    collect_errors(result, errors, &extra)
}

/// Parses a block's contents: declarations interleaved with nested rules
/// (CSS Nesting aware). Use this for style rule blocks and `style` attributes.
///
/// <https://www.w3.org/TR/css-syntax-3/#parse-block-contents>
pub fn parse_block_contents(input: &str) -> Parsed<Vec<BlockItem>> {
    let (cvs, errors) = build(input, TokenizerOptions::default());
    let items = consume_block_contents(&mut Cursor::new(cvs));
    let extra = item_errors(&items);
    collect_errors(items, errors, &extra)
}

/// [`parse_block_contents`] over already parsed component values (e.g. a
/// [`QualifiedRule::block`]).
pub fn parse_block_contents_from(values: Vec<ComponentValue>) -> Vec<BlockItem> {
    consume_block_contents(&mut Cursor::new(values))
}

/// The legacy (CSS Syntax 2021) "parse a list of declarations": declarations
/// and at-rules only; anything else is skipped up to the next `;`.
///
/// <https://www.w3.org/TR/2021/CRD-css-syntax-3-20211224/#parse-list-of-declarations>
pub fn parse_declaration_list(input: &str) -> Parsed<Vec<BlockItem>> {
    let (cvs, errors) = build(input, TokenizerOptions::default());
    let items = consume_declaration_list(&mut Cursor::new(cvs));
    let extra = item_errors(&items);
    collect_errors(items, errors, &extra)
}
