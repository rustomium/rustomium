//! A fast path for the values scripts write most through the CSSOM
//! (`el.style.left = x + 'px'`, `el.style.transform = 'rotate(…deg)'`,
//! `el.style.backgroundColor = 'hsla(…)'`, `el.style.opacity = o`).
//!
//! [`parse`] reads the value's bytes directly, without the general
//! tokenizer's component-value tree, and builds the specified value of a
//! few kinds of longhands: lengths, percentages and numbers, transform
//! lists of the common functions, `rgb()`/`rgba()`/`hsl()`/`hsla()` and
//! hex colours. A value that is a single identifier (keywords, CSS-wide
//! keywords, named colours) is handed to the general grammar as one
//! identifier token, without tokenizing. It answers only for values it
//! fully understands and that are valid: anything else (`calc()`,
//! `var()`, comments, escapes, strings, non-ASCII, units it does not
//! know, an invalid value, …) gets `None`, and the caller parses the value
//! with the general parser. What it returns is exactly what the general
//! parser gives (a test compares the two over many generated values).
//!
//! `RUSTOMIUM_CSSOM_FAST=0` turns it off.

use std::sync::{Arc, LazyLock};

use rustomium_css_parser::{ComponentValue, SourceLocation, Token};

use crate::color::{Channel, SpecifiedColor};
use crate::computed::TransformFunction;
use crate::properties::{
    Declaration, DeclaredValue, LPAuto, LineWidth, LonghandId, MaxSizeSpec, PropertyDeclaration,
    SizeSpec, SpecifiedValue,
};
use crate::transform::TransformValue;
use crate::values::{Length, LengthUnit, SpecifiedLP, angle_to_deg};

use LonghandId as L;

/// Whether the fast path is on (`RUSTOMIUM_CSSOM_FAST=0` turns it off).
pub fn enabled() -> bool {
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var("RUSTOMIUM_CSSOM_FAST").map_or(true, |v| v.trim() != "0"));
    *ON
}

/// At most this many transform functions are kept per value (as the
/// general parser keeps): longer lists go to it.
const MAX_FUNCTIONS: usize = 64;

/// What declaration `property: value` (with ` !important` if `important`)
/// parses to, when the fast path understands it (`None`: parse it with
/// the general parser; it may be valid or not). `property` is lowercase.
pub fn parse(property: &str, value: &str, important: bool) -> Option<Arc<[Declaration]>> {
    if !enabled() {
        return None;
    }
    parse_always(property, value, important)
}

/// [`parse`] whatever the knob says (tests).
pub(crate) fn parse_always(
    property: &str,
    value: &str,
    important: bool,
) -> Option<Arc<[Declaration]>> {
    if property.starts_with("--") || property.bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let decl = |decl| Declaration { decl, important };
    // A single identifier: the general grammar, on one token.
    if is_single_ident(value) {
        let cv = ComponentValue::Token(
            Token::Ident(value.into()),
            SourceLocation {
                offset: 0,
                line: 1,
                column: 1,
            },
        );
        let decls = crate::properties::parse_property_declaration(property, &[cv]);
        if decls.is_empty() {
            return None;
        }
        return Some(decls.into_iter().map(decl).collect());
    }
    let id = LonghandId::from_name(crate::properties::alias(property))?;
    let v = parse_value(id, value)?;
    Some(Arc::new([decl(PropertyDeclaration::Longhand(
        id,
        DeclaredValue::Value(v),
    ))]))
}

/// Whether `value` is exactly one ASCII `<ident-token>` (no white space
/// around it).
fn is_single_ident(value: &str) -> bool {
    let b = value.as_bytes();
    let start = match b {
        [c, ..] if c.is_ascii_alphabetic() || *c == b'_' => true,
        [b'-', c, ..] => c.is_ascii_alphabetic() || *c == b'_' || *c == b'-',
        _ => false,
    };
    start && b.iter().all(|&c| is_name(c))
}

fn is_name(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

fn is_ident_start(c: Option<u8>) -> bool {
    c.is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
}

/// The specified value of longhand `id`, for the kinds of values handled.
fn parse_value(id: LonghandId, value: &str) -> Option<SpecifiedValue> {
    use SpecifiedValue as V;
    let mut lx = Lexer::new(value)?;
    let v = match id {
        L::Top
        | L::Right
        | L::Bottom
        | L::Left
        | L::MarginTop
        | L::MarginRight
        | L::MarginBottom
        | L::MarginLeft
        | L::InsetBlockStart
        | L::InsetBlockEnd
        | L::InsetInlineStart
        | L::InsetInlineEnd
        | L::MarginBlockStart
        | L::MarginBlockEnd
        | L::MarginInlineStart
        | L::MarginInlineEnd => V::LPAuto(LPAuto::LP(lp(lx.single_number()?)?)),
        L::Width
        | L::Height
        | L::MinWidth
        | L::MinHeight
        | L::InlineSize
        | L::BlockSize
        | L::MinInlineSize
        | L::MinBlockSize => V::Size(SizeSpec::LP(non_negative(lp(lx.single_number()?)?)?)),
        L::MaxWidth | L::MaxHeight | L::MaxInlineSize | L::MaxBlockSize => {
            V::MaxSize(MaxSizeSpec::LP(non_negative(lp(lx.single_number()?)?)?))
        }
        L::PaddingTop
        | L::PaddingRight
        | L::PaddingBottom
        | L::PaddingLeft
        | L::PaddingBlockStart
        | L::PaddingBlockEnd
        | L::PaddingInlineStart
        | L::PaddingInlineEnd => V::LP(non_negative(lp(lx.single_number()?)?)?),
        L::BorderTopWidth
        | L::BorderRightWidth
        | L::BorderBottomWidth
        | L::BorderLeftWidth
        | L::BorderBlockStartWidth
        | L::BorderBlockEndWidth
        | L::BorderInlineStartWidth
        | L::BorderInlineEndWidth => V::LineWidth(LineWidth::Length(non_negative(length(
            lx.single_number()?,
        )?)?)),
        L::TextIndent => V::LP(lp(lx.single_number()?)?),
        L::Opacity => {
            let n = lx.single_number()?;
            let v = match n.kind {
                Kind::Number => n.f32(),
                Kind::Percent => n.f32() / 100.0,
                Kind::Dim(_) => return None,
            };
            V::Opacity(v.clamp(0.0, 1.0))
        }
        L::FlexGrow | L::FlexShrink => {
            let n = lx.single_number()?;
            let v = number(n)?;
            if v < 0.0 {
                return None;
            }
            V::Number(v)
        }
        L::ZIndex => V::ZIndex(Some(integer(lx.single_number()?)?)),
        L::Order => V::Integer(integer(lx.single_number()?)?),
        L::BorderTopColor
        | L::BorderRightColor
        | L::BorderBottomColor
        | L::BorderLeftColor
        | L::BorderBlockStartColor
        | L::BorderBlockEndColor
        | L::BorderInlineStartColor
        | L::BorderInlineEndColor
        | L::BackgroundColor
        | L::TextDecorationColor
        | L::Color => V::Color(color(&mut lx)?),
        L::Transform => crate::transform::value(TransformValue::List(transform_list(&mut lx)?)),
        _ => return None,
    };
    Some(v)
}

// ------------------------------------------------------------------ tokens

/// The kind of a numeric token.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind<'a> {
    Number,
    Percent,
    Dim(&'a str),
}

/// A `<number-token>`, `<percentage-token>` or `<dimension-token>`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Num<'a> {
    value: f64,
    is_integer: bool,
    kind: Kind<'a>,
}

impl Num<'_> {
    fn f32(&self) -> f32 {
        self.value as f32
    }
}

/// The tokens handled (white space is skipped).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Tok<'a> {
    Num(Num<'a>),
    Ident(&'a str),
    /// A function token (name; the `(` is consumed).
    Func(&'a str),
    /// `#` and an identifier sequence.
    Hash(&'a str),
    Comma,
    Slash,
    Close,
}

/// A cursor over a value of plain ASCII: letters, digits, white space
/// (no line breaks) and `.,+-%#()_/`. Anything the general tokenizer
/// would turn into another kind of token is an error (`None`).
struct Lexer<'a> {
    s: &'a str,
    pos: usize,
}

impl<'a> Lexer<'a> {
    fn new(s: &'a str) -> Option<Self> {
        s.bytes()
            .all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b' ' | b'\t'
                            | b'.'
                            | b','
                            | b'+'
                            | b'-'
                            | b'%'
                            | b'#'
                            | b'('
                            | b')'
                            | b'_'
                            | b'/'
                    )
            })
            .then_some(Lexer { s, pos: 0 })
    }

    fn byte(&self, i: usize) -> Option<u8> {
        self.s.as_bytes().get(i).copied()
    }

    /// The next token (`Ok(None)` at the end; `Err`: not handled).
    fn next(&mut self) -> Result<Option<Tok<'a>>, ()> {
        while matches!(self.byte(self.pos), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
        let Some(c) = self.byte(self.pos) else {
            return Ok(None);
        };
        let at = self.pos;
        let tok = match c {
            b'0'..=b'9' => self.numeric(),
            b'+' | b'.' => {
                if self.starts_number(at) {
                    self.numeric()
                } else {
                    return Err(());
                }
            }
            b'-' => {
                if self.starts_number(at) {
                    self.numeric()
                } else if self.starts_ident(at) {
                    self.ident_like()?
                } else {
                    // `->` (CDC) or a delimiter.
                    return Err(());
                }
            }
            b'#' => {
                if self.byte(at + 1).is_some_and(is_name) {
                    self.pos += 1;
                    Tok::Hash(self.name())
                } else {
                    return Err(());
                }
            }
            b',' => {
                self.pos += 1;
                Tok::Comma
            }
            b'/' => {
                self.pos += 1;
                Tok::Slash
            }
            b')' => {
                self.pos += 1;
                Tok::Close
            }
            c if c.is_ascii_alphabetic() || c == b'_' => self.ident_like()?,
            // `(`, `%`: blocks and delimiters.
            _ => return Err(()),
        };
        Ok(Some(tok))
    }

    /// <https://www.w3.org/TR/css-syntax-3/#starts-with-a-number>
    fn starts_number(&self, i: usize) -> bool {
        let digit = |j: usize| self.byte(j).is_some_and(|b| b.is_ascii_digit());
        match self.byte(i) {
            Some(b'+' | b'-') => digit(i + 1) || (self.byte(i + 1) == Some(b'.') && digit(i + 2)),
            Some(b'.') => digit(i + 1),
            Some(b) => b.is_ascii_digit(),
            None => false,
        }
    }

    /// <https://www.w3.org/TR/css-syntax-3/#would-start-an-identifier>
    /// (escapes and non-ASCII never get here).
    fn starts_ident(&self, i: usize) -> bool {
        match self.byte(i) {
            Some(b'-') => {
                let b = self.byte(i + 1);
                is_ident_start(b) || b == Some(b'-')
            }
            b => is_ident_start(b),
        }
    }

    /// An identifier sequence.
    fn name(&mut self) -> &'a str {
        let start = self.pos;
        while self.byte(self.pos).is_some_and(is_name) {
            self.pos += 1;
        }
        &self.s[start..self.pos]
    }

    /// An identifier or a function token (`url(` is not handled).
    fn ident_like(&mut self) -> Result<Tok<'a>, ()> {
        let name = self.name();
        if self.byte(self.pos) == Some(b'(') {
            if name.eq_ignore_ascii_case("url") {
                return Err(());
            }
            self.pos += 1;
            return Ok(Tok::Func(name));
        }
        Ok(Tok::Ident(name))
    }

    /// <https://www.w3.org/TR/css-syntax-3/#consume-numeric-token>, as the
    /// tokenizer does it (the value is the source text parsed as `f64`).
    fn numeric(&mut self) -> Tok<'a> {
        let start = self.pos;
        let mut i = start;
        let digit = |j: usize| self.byte(j).is_some_and(|b| b.is_ascii_digit());
        let mut is_integer = true;
        if matches!(self.byte(i), Some(b'+' | b'-')) {
            i += 1;
        }
        while digit(i) {
            i += 1;
        }
        if self.byte(i) == Some(b'.') && digit(i + 1) {
            is_integer = false;
            i += 2;
            while digit(i) {
                i += 1;
            }
        }
        if matches!(self.byte(i), Some(b'e' | b'E')) {
            let j = if matches!(self.byte(i + 1), Some(b'+' | b'-')) {
                i + 2
            } else {
                i + 1
            };
            if digit(j) {
                is_integer = false;
                i = j;
                while digit(i) {
                    i += 1;
                }
            }
        }
        let value = self.s[start..i].parse::<f64>().unwrap_or(0.0);
        let value = if value.is_finite() {
            value
        } else {
            value.signum() * f64::MAX
        };
        self.pos = i;
        let kind = if self.starts_ident(i) {
            Kind::Dim(self.name())
        } else if self.byte(i) == Some(b'%') {
            self.pos += 1;
            Kind::Percent
        } else {
            Kind::Number
        };
        Tok::Num(Num {
            value,
            is_integer,
            kind,
        })
    }

    /// The value as exactly one numeric token.
    fn single_number(&mut self) -> Option<Num<'a>> {
        match (self.next(), self.next()) {
            (Ok(Some(Tok::Num(n))), Ok(None)) => Some(n),
            _ => None,
        }
    }

    /// The arguments of a function whose token was read, up to its `)`:
    /// numeric tokens (at most `N`) separated by commas or by white space,
    /// with a `/` before the last ones when `slash` (modern colours; not
    /// after commas). Returns the arguments, whether commas separated
    /// them, and the index of the first argument after the `/`.
    fn arguments<const N: usize>(&mut self, slash: bool) -> Option<Args<'a, N>> {
        let mut args = arrayvec::ArgList::new();
        let mut commas = false;
        let mut spaces = false;
        let mut after_slash = None;
        let Tok::Num(first) = self.next().ok()?? else {
            return None;
        };
        args.push(first)?;
        loop {
            match self.next().ok()?? {
                Tok::Close => break,
                Tok::Comma if !spaces && after_slash.is_none() => {
                    commas = true;
                    let Tok::Num(n) = self.next().ok()?? else {
                        return None;
                    };
                    args.push(n)?;
                }
                Tok::Slash if slash && !commas && after_slash.is_none() => {
                    after_slash = Some(args.len());
                    let Tok::Num(n) = self.next().ok()?? else {
                        return None;
                    };
                    args.push(n)?;
                }
                Tok::Num(n) if !commas && after_slash.is_none() => {
                    spaces = true;
                    args.push(n)?;
                }
                _ => return None,
            }
        }
        Some((args, commas, after_slash))
    }
}

/// A function's arguments, whether commas separated them, and where the
/// arguments after a `/` start (see [`Lexer::arguments`]).
type Args<'a, const N: usize> = (arrayvec::ArgList<'a, N>, bool, Option<usize>);

/// A small fixed-capacity list of arguments.
mod arrayvec {
    use super::Num;

    pub(super) struct ArgList<'a, const N: usize> {
        items: [Option<Num<'a>>; N],
        len: usize,
    }

    impl<'a, const N: usize> ArgList<'a, N> {
        pub(super) fn new() -> Self {
            ArgList {
                items: [None; N],
                len: 0,
            }
        }

        /// Appends `n` (`None`: full).
        pub(super) fn push(&mut self, n: Num<'a>) -> Option<()> {
            *self.items.get_mut(self.len)? = Some(n);
            self.len += 1;
            Some(())
        }

        pub(super) fn len(&self) -> usize {
            self.len
        }

        pub(super) fn get(&self, i: usize) -> Option<Num<'a>> {
            if i < self.len { self.items[i] } else { None }
        }
    }
}

// ------------------------------------------------------------------ values

/// `<length-percentage>` (a unitless zero is a length; no math functions).
fn lp(n: Num<'_>) -> Option<SpecifiedLP> {
    match n.kind {
        Kind::Percent => Some(SpecifiedLP::Percentage(n.f32())),
        _ => length(n),
    }
}

/// `<length>`.
fn length(n: Num<'_>) -> Option<SpecifiedLP> {
    match n.kind {
        Kind::Dim(unit) => Some(SpecifiedLP::Length(Length {
            value: n.f32(),
            unit: LengthUnit::from_name(unit)?,
        })),
        Kind::Number if n.f32() == 0.0 => Some(SpecifiedLP::ZERO),
        _ => None,
    }
}

fn non_negative(v: SpecifiedLP) -> Option<SpecifiedLP> {
    (!v.is_negative()).then_some(v)
}

/// `<number>`.
fn number(n: Num<'_>) -> Option<f32> {
    (n.kind == Kind::Number).then(|| n.f32())
}

/// `<integer>`.
fn integer(n: Num<'_>) -> Option<i32> {
    (n.kind == Kind::Number && n.is_integer)
        .then(|| n.value.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32)
}

/// `<number> | <percentage>` as a factor.
fn number_or_percent(n: Num<'_>) -> Option<f32> {
    match n.kind {
        Kind::Number => Some(n.f32()),
        Kind::Percent => Some(n.f32() / 100.0),
        Kind::Dim(_) => None,
    }
}

/// `<angle>` in degrees, a unitless zero allowed.
fn angle(n: Num<'_>) -> Option<f32> {
    match n.kind {
        Kind::Dim(unit) => angle_to_deg(n.f32(), unit),
        Kind::Number if n.value == 0.0 => Some(0.0),
        _ => None,
    }
}

/// A hex colour or an `rgb()`/`rgba()`/`hsl()`/`hsla()` of numbers,
/// percentages and angles (named colours are single identifiers, which
/// the general grammar takes).
fn color(lx: &mut Lexer<'_>) -> Option<SpecifiedColor> {
    let c = match lx.next().ok()?? {
        Tok::Hash(h) => crate::color::parse_hex(h)?,
        Tok::Func(name) => {
            let name = lower::<8>(name)?;
            let name = name.as_str();
            if !matches!(name, "rgb" | "rgba" | "hsl" | "hsla") {
                return None;
            }
            let (args, legacy, slash) = lx.arguments::<4>(true)?;
            let channel = |n: Num<'_>| -> Option<Channel> {
                Some(match n.kind {
                    Kind::Number => Channel::Number(n.f32()),
                    Kind::Percent => Channel::Percentage(n.f32()),
                    Kind::Dim(unit) => Channel::Angle(angle_to_deg(n.f32(), unit)?),
                })
            };
            let alpha_at = if legacy {
                (args.len() == 4).then_some(3)
            } else {
                // Modern: three channels, then `/ alpha`.
                match slash {
                    Some(3) if args.len() == 4 => Some(3),
                    None if args.len() == 3 => None,
                    _ => return None,
                }
            };
            if args.len() < 3 {
                return None;
            }
            let channels = [
                channel(args.get(0)?)?,
                channel(args.get(1)?)?,
                channel(args.get(2)?)?,
            ];
            let alpha = match alpha_at {
                Some(i) => Some(channel(args.get(i)?)?),
                None => None,
            };
            crate::color::rgb_or_hsl(name, legacy, &channels, alpha)?
        }
        _ => return None,
    };
    matches!(lx.next(), Ok(None)).then_some(c)
}

/// `name` in ASCII lowercase, when at most `N` bytes long.
fn lower<const N: usize>(name: &str) -> Option<Lower<N>> {
    let b = name.as_bytes();
    if b.len() > N {
        return None;
    }
    let mut out = Lower {
        bytes: [0; N],
        len: b.len(),
    };
    for (o, c) in out.bytes.iter_mut().zip(b) {
        *o = c.to_ascii_lowercase();
    }
    Some(out)
}

/// A short lowercase name (see [`lower`]).
struct Lower<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> Lower<N> {
    fn as_str(&self) -> &str {
        // (ASCII from a `&str`.)
        std::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}

/// A `<transform-list>` of `matrix()`, `translate*()`, `scale*()`,
/// `rotate*()` and `skew*()` with numeric arguments (`none` is a single
/// identifier).
fn transform_list(lx: &mut Lexer<'_>) -> Option<Vec<TransformFunction<SpecifiedLP>>> {
    let mut out = Vec::new();
    loop {
        let name = match lx.next().ok()? {
            None => break,
            Some(Tok::Func(name)) => name,
            Some(_) => return None,
        };
        let name = lower::<12>(name)?;
        let f = if name.as_str() == "matrix" {
            let (a, legacy, _) = lx.arguments::<6>(false)?;
            if !legacy || a.len() != 6 {
                return None;
            }
            let mut m = [0.0; 6];
            for (k, v) in m.iter_mut().enumerate() {
                *v = number(a.get(k)?)?;
            }
            TransformFunction::Matrix(m)
        } else {
            let (a, legacy, _) = lx.arguments::<4>(false)?;
            if !legacy && a.len() > 1 {
                return None;
            }
            transform_function(name.as_str(), &a)?
        };
        if out.len() == MAX_FUNCTIONS {
            return None;
        }
        out.push(f);
    }
    (!out.is_empty()).then_some(out)
}

/// One transform function other than `matrix()` (see the general
/// parser's `transform_function`).
fn transform_function(
    name: &str,
    a: &arrayvec::ArgList<'_, 4>,
) -> Option<TransformFunction<SpecifiedLP>> {
    use TransformFunction as T;
    let zero = || SpecifiedLP::ZERO;
    let arg = |k: usize| a.get(k);
    Some(match (name, a.len()) {
        ("translate", 1) | ("translatex", 1) => T::Translate(lp(arg(0)?)?, zero(), zero()),
        ("translate", 2) => T::Translate(lp(arg(0)?)?, lp(arg(1)?)?, zero()),
        ("translatey", 1) => T::Translate(zero(), lp(arg(0)?)?, zero()),
        ("translatez", 1) => T::Translate(zero(), zero(), length(arg(0)?)?),
        ("translate3d", 3) => T::Translate(lp(arg(0)?)?, lp(arg(1)?)?, length(arg(2)?)?),
        ("scale", 1) => {
            let s = number_or_percent(arg(0)?)?;
            T::Scale(s, s, 1.0)
        }
        ("scale", 2) => T::Scale(
            number_or_percent(arg(0)?)?,
            number_or_percent(arg(1)?)?,
            1.0,
        ),
        ("scalex", 1) => T::Scale(number_or_percent(arg(0)?)?, 1.0, 1.0),
        ("scaley", 1) => T::Scale(1.0, number_or_percent(arg(0)?)?, 1.0),
        ("scalez", 1) => T::Scale(1.0, 1.0, number_or_percent(arg(0)?)?),
        ("scale3d", 3) => T::Scale(
            number_or_percent(arg(0)?)?,
            number_or_percent(arg(1)?)?,
            number_or_percent(arg(2)?)?,
        ),
        ("rotate" | "rotatez", 1) => T::Rotate(angle(arg(0)?)?),
        ("rotatex", 1) => T::Rotate3d(1.0, 0.0, 0.0, angle(arg(0)?)?),
        ("rotatey", 1) => T::Rotate3d(0.0, 1.0, 0.0, angle(arg(0)?)?),
        ("rotate3d", 4) => T::Rotate3d(
            number(arg(0)?)?,
            number(arg(1)?)?,
            number(arg(2)?)?,
            angle(arg(3)?)?,
        ),
        ("skew", 1) | ("skewx", 1) => T::Skew(angle(arg(0)?)?, 0.0),
        ("skew", 2) => T::Skew(angle(arg(0)?)?, angle(arg(1)?)?),
        ("skewy", 1) => T::Skew(0.0, angle(arg(0)?)?),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stylesheet::parse_inline_declaration_general as general;

    /// A small deterministic generator.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((self.0 >> 33) % n as u64) as usize
        }

        fn pick<'a>(&mut self, list: &[&'a str]) -> &'a str {
            list[self.below(list.len())]
        }
    }

    const NUMBERS: &[&str] = &[
        "0",
        "1",
        "-1",
        "+1",
        "12",
        "1.5",
        ".5",
        "-.5",
        "+.5",
        "0.0",
        "-0",
        "-0.0",
        "1e3",
        "1E3",
        "1e-3",
        "1e+3",
        "1.5e2",
        "1e",
        "1.",
        "1.e2",
        "1e400",
        "-1e400",
        "1e-50",
        "-1e-50",
        "3.4028236e38",
        "123456789012",
        "2147483647",
        "2147483648",
        "-2147483649",
        "00012",
        "1..5",
        "1.2.3",
        "--1",
        "+-1",
        "-+1",
        "+",
        "-",
        ".",
        "1e+",
        "1e-x",
        "0.30000000000000004",
        "359.99999999999994",
        "1-2",
        "1+2",
    ];

    const UNITS: &[&str] = &[
        "", "px", "PX", "Px", "em", "rem", "%", "vw", "svh", "dvb", "cqmin", "q", "Q", "in", "deg",
        "DEG", "rad", "grad", "turn", "foo", "e3", "e", "e-1", "-x", "px-", "_px", "px2", " px",
        "%%", "% ", "--", "-", "x(", "\\70x", "\u{e9}",
    ];

    const PROPERTIES: &[&str] = &[
        "left",
        "top",
        "right",
        "bottom",
        "margin-left",
        "margin-inline-start",
        "inset-block-end",
        "width",
        "height",
        "min-width",
        "max-width",
        "max-height",
        "inline-size",
        "padding-top",
        "padding-inline-end",
        "border-top-width",
        "border-inline-start-width",
        "text-indent",
        "opacity",
        "-webkit-opacity",
        "flex-grow",
        "flex-shrink",
        "z-index",
        "order",
        "color",
        "background-color",
        "border-left-color",
        "text-decoration-color",
        "transform",
        "-webkit-transform",
        "display",
        "position",
        "visibility",
        "float",
        "margin",
        "inset",
        "translate",
        "rotate",
        "font-size",
        "line-height",
        "transition",
        "--custom",
        "LEFT",
        "bogus",
    ];

    const KEYWORDS: &[&str] = &[
        "auto",
        "none",
        "block",
        "inline-block",
        "inherit",
        "INITIAL",
        "unset",
        "revert",
        "revert-layer",
        "red",
        "Red",
        "transparent",
        "currentcolor",
        "-webkit-sticky",
        "--x",
        "-",
        "_a",
        "a-",
        "hidden",
        "absolute",
        "bogus",
        "thin",
        "medium",
        "normal",
        "larger",
        "url",
        "a1",
        "a b",
        " auto",
        "auto ",
        "",
    ];

    const ARGS: &[&str] = &[
        "1px",
        "0",
        "-0",
        "50%",
        "10deg",
        "-.5turn",
        "0.5",
        "1e2px",
        "2em",
        "1foo",
        "1",
        "-3",
        "1rad",
        "100grad",
        "calc(1px)",
        "var(--x)",
        "none",
        "1e-50",
        "1e400deg",
        "x",
        "#fff",
    ];

    const FUNCTIONS: &[&str] = &[
        "translate",
        "translateX",
        "TRANSLATEY",
        "translatez",
        "translate3d",
        "scale",
        "scaleX",
        "scaleY",
        "scaleZ",
        "scale3d",
        "rotate",
        "rotateZ",
        "rotateX",
        "rotateY",
        "rotate3d",
        "skew",
        "skewX",
        "skewY",
        "matrix",
        "matrix3d",
        "perspective",
        "foo",
        "url",
    ];

    const CHANNELS: &[&str] = &[
        "0", "255", "128", "300", "-5", "50%", "100%", "0.5", "1e2", "10deg", "1turn", "none",
        "1px", "-0", ".5", "35.5%", "1e400", "-1e400%", "1e-50",
    ];

    fn numbers() -> Vec<String> {
        let mut out = Vec::new();
        for n in NUMBERS {
            for u in UNITS {
                out.push(format!("{n}{u}"));
            }
        }
        out
    }

    fn transform(r: &mut Rng) -> String {
        let mut s = String::new();
        if r.below(30) == 0 {
            s.push_str(r.pick(&["none", " ", "rotate (1deg)", "(", ")", "/", ","]));
        }
        for i in 0..1 + r.below(3) {
            if i > 0 {
                s.push_str(r.pick(&["", " ", "  ", "\t", ",", "/"]));
            }
            s.push_str(r.pick(FUNCTIONS));
            s.push('(');
            let n = r.below(8);
            let sep = r.pick(&[", ", ",", " ,", " ", " , ", "/"]);
            for k in 0..n {
                if k > 0 {
                    s.push_str(if r.below(20) == 0 {
                        r.pick(&[",,", " ", ""])
                    } else {
                        sep
                    });
                }
                s.push_str(r.pick(ARGS));
            }
            if r.below(40) != 0 {
                s.push(')');
            }
        }
        if r.below(30) == 0 {
            s.push_str(r.pick(&[" ", "x", ")", " none", "!important"]));
        }
        s
    }

    fn color(r: &mut Rng) -> String {
        match r.below(4) {
            0 => format!(
                "#{}",
                r.pick(&[
                    "fff", "FFF", "ffff", "ffffff", "ffffffff", "12345", "ggg", "1234567", "-ab",
                    "", " fff", "0a0B0c", "fff ", "abc)",
                ])
            ),
            1 => {
                let f = r.pick(&["rgb", "rgba", "hsl", "hsla", "RGB", "Hsl", "hwb", "lab"]);
                let n = 2 + r.below(4);
                let sep = r.pick(&[",", ", ", " ,"]);
                let mut s = format!("{f}(");
                for k in 0..n {
                    if k > 0 {
                        s.push_str(sep);
                    }
                    s.push_str(r.pick(CHANNELS));
                }
                s.push(')');
                s
            }
            _ => {
                let f = r.pick(&["rgb", "rgba", "hsl", "hsla", "hwb"]);
                let n = 2 + r.below(3);
                let mut s = format!("{f}(");
                for k in 0..n {
                    if k > 0 {
                        s.push(' ');
                    }
                    s.push_str(r.pick(CHANNELS));
                }
                if r.below(2) == 0 {
                    s.push_str(r.pick(&[" / ", "/", " /", "/ "]));
                    s.push_str(r.pick(&[".5", "50%", "0", "1", "2", "-1", "none", "1deg"]));
                }
                if r.below(30) == 0 {
                    s.push_str(r.pick(&[" 1", " / 2", ","]));
                }
                s.push(')');
                s
            }
        }
    }

    /// Checks the fast path against the general parser on `value` for
    /// every property; returns how many it answered.
    fn check(value: &str) -> usize {
        let mut answered = 0;
        for p in PROPERTIES {
            for important in [false, true] {
                let Some(fast) = parse_always(p, value, important) else {
                    continue;
                };
                answered += 1;
                // (Debug output: NaN compares equal to itself.)
                let full = general(p, value, important);
                assert_eq!(
                    format!("{:?}", Some(&fast)),
                    format!("{:?}", full.as_ref()),
                    "{p}: {value:?} (important: {important})"
                );
            }
        }
        answered
    }

    #[test]
    fn fast_values_parse_as_the_general_parser_does() {
        let mut r = Rng(0x5eed_cafe_f00d_0001);
        let mut values: Vec<String> = numbers();
        values.extend(KEYWORDS.iter().map(|s| (*s).to_owned()));
        for _ in 0..40_000 {
            values.push(transform(&mut r));
        }
        for _ in 0..20_000 {
            values.push(color(&mut r));
        }
        // White space around and inside.
        let extra: Vec<String> = values
            .iter()
            .step_by(7)
            .flat_map(|v| [format!(" {v}"), format!("{v}\t"), v.replace(',', " , ")])
            .collect();
        values.extend(extra);
        let mut answered = 0;
        for v in &values {
            answered += check(v);
        }
        eprintln!("{} values, {answered} fast answers", values.len());
        assert!(answered > 50_000, "{answered} fast answers");
    }

    #[test]
    fn common_values_take_the_fast_path() {
        for (p, v) in [
            ("left", "12.5px"),
            ("top", "-3px"),
            ("width", "50%"),
            ("height", "0"),
            ("margin-left", "1em"),
            ("opacity", "0.75"),
            ("opacity", "50%"),
            ("z-index", "3"),
            ("display", "block"),
            ("display", "none"),
            ("visibility", "hidden"),
            ("position", "absolute"),
            ("transform", "rotate(123.456deg)"),
            ("transform", "translate(1.5px, -2px)rotateZ(30deg)"),
            ("transform", "translate3d(10px, 20px, 0) scale(1.5)"),
            ("transform", "matrix(1, 0, 0, 1, 10, 20)"),
            ("transform", "none"),
            ("-webkit-transform", "translateX(10px)"),
            ("background-color", "hsla(120,100%,35.5%,0.25)"),
            ("background-color", "rgb(10, 20, 30)"),
            ("background-color", "rgba(10, 20, 30, .5)"),
            ("background-color", "rgb(10 20 30 / 50%)"),
            ("color", "#abc"),
            ("color", "#aabbccdd"),
            ("color", "red"),
            ("left", "inherit"),
        ] {
            let fast = parse_always(p, v, false);
            assert!(fast.is_some(), "{p}: {v} takes the fast path");
            assert_eq!(fast, general(p, v, false), "{p}: {v}");
        }
        // Not taken: the general parser decides.
        for (p, v) in [
            ("left", "calc(1px + 2px)"),
            ("left", "var(--x)"),
            ("left", "1px /**/"),
            ("left", "1foo"),
            ("width", "-1px"),
            ("transform", "rotate(1deg"),
            ("transform", "perspective(10px)"),
            ("color", "rgb(1, 2 3)"),
            ("--x", "1px"),
            ("left", "\\31 px"),
        ] {
            assert!(parse_always(p, v, false).is_none(), "{p}: {v}");
        }
    }
}
