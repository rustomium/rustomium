//! A small cursor over component values used by all value parsers.

use rustomium_css_parser::{ComponentValue, Function, Numeric, SimpleBlock, Token};

/// A cursor over a slice of component values.
#[derive(Debug, Clone, Copy)]
pub struct Input<'a> {
    values: &'a [ComponentValue],
    pos: usize,
}

impl<'a> Input<'a> {
    /// A cursor at the start of `values`.
    pub fn new(values: &'a [ComponentValue]) -> Self {
        Input { values, pos: 0 }
    }

    /// Skips whitespace.
    pub fn skip_ws(&mut self) {
        while self.values.get(self.pos).is_some_and(|v| v.is_whitespace()) {
            self.pos += 1;
        }
    }

    /// The next non-whitespace value, without consuming it.
    pub fn peek(&self) -> Option<&'a ComponentValue> {
        let mut c = *self;
        c.skip_ws();
        c.values.get(c.pos)
    }

    /// The next value including whitespace, without consuming it.
    pub fn peek_raw(&self) -> Option<&'a ComponentValue> {
        self.values.get(self.pos)
    }

    /// Consumes and returns the next non-whitespace value.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<&'a ComponentValue> {
        self.skip_ws();
        let v = self.values.get(self.pos)?;
        self.pos += 1;
        Some(v)
    }

    /// Consumes and returns the next value including whitespace.
    pub fn next_raw(&mut self) -> Option<&'a ComponentValue> {
        let v = self.values.get(self.pos)?;
        self.pos += 1;
        Some(v)
    }

    /// Whether only whitespace remains.
    pub fn is_exhausted(&self) -> bool {
        self.peek().is_none()
    }

    /// Runs `f`; restores the position if it returns `None`.
    pub fn try_parse<T>(&mut self, f: impl FnOnce(&mut Input<'a>) -> Option<T>) -> Option<T> {
        let saved = self.pos;
        let r = f(self);
        if r.is_none() {
            self.pos = saved;
        }
        r
    }

    /// The remaining values (including leading whitespace).
    pub fn rest(&self) -> &'a [ComponentValue] {
        &self.values[self.pos.min(self.values.len())..]
    }

    /// Current position (for [`Input::reset`]).
    pub fn position(&self) -> usize {
        self.pos
    }

    /// Moves back to a position returned by [`Input::position`].
    pub fn reset(&mut self, pos: usize) {
        self.pos = pos;
    }

    /// Consumes the next token if it is an identifier and returns it.
    pub fn ident(&mut self) -> Option<&'a str> {
        self.try_parse(|i| i.next()?.ident())
    }

    /// Consumes the identifier `name` (ASCII case-insensitive).
    pub fn expect_ident(&mut self, name: &str) -> bool {
        self.try_parse(|i| i.next()?.is_ident(name).then_some(()))
            .is_some()
    }

    /// Consumes a comma.
    pub fn comma(&mut self) -> bool {
        self.try_parse(|i| matches!(i.next()?.token()?, Token::Comma).then_some(()))
            .is_some()
    }

    /// Consumes the delimiter `c`.
    pub fn delim(&mut self, c: char) -> bool {
        self.try_parse(|i| i.next()?.is_delim(c).then_some(()))
            .is_some()
    }

    /// Consumes a `<string-token>`.
    pub fn string(&mut self) -> Option<&'a str> {
        self.try_parse(|i| match i.next()?.token()? {
            Token::String(s) => Some(&**s),
            _ => None,
        })
    }

    /// Consumes a `<number-token>`.
    pub fn number_token(&mut self) -> Option<&'a Numeric> {
        self.try_parse(|i| match i.next()?.token()? {
            Token::Number(n) => Some(n),
            _ => None,
        })
    }

    /// Consumes a function (any name) and returns it.
    pub fn function(&mut self) -> Option<&'a Function> {
        self.try_parse(|i| i.next()?.function())
    }

    /// Consumes a block and returns it.
    pub fn block(&mut self) -> Option<&'a SimpleBlock> {
        self.try_parse(|i| i.next()?.block())
    }
}

/// Splits values at top-level commas.
pub fn split_commas(values: &[ComponentValue]) -> Vec<&[ComponentValue]> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, v) in values.iter().enumerate() {
        if matches!(v.token(), Some(Token::Comma)) {
            out.push(&values[start..i]);
            start = i + 1;
        }
    }
    out.push(&values[start..]);
    out
}

/// Whether `values` contain a `var()` (or `env()`/`attr()`) function anywhere.
pub fn contains_var(values: &[ComponentValue]) -> bool {
    values.iter().any(|v| match v {
        ComponentValue::Function(f) => {
            f.name.eq_ignore_ascii_case("var")
                || f.name.eq_ignore_ascii_case("env")
                || contains_var(&f.arguments)
        }
        ComponentValue::Block(b) => contains_var(&b.contents),
        ComponentValue::Token(..) => false,
    })
}
