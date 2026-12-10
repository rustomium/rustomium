//! CSS counters (CSS Lists 3 §4): `counter-reset`, `counter-increment`
//! and `counter-set`. Their values are lists of counter names with
//! optional integers; counters are instantiated, incremented, set and
//! read in tree order at layout (box construction), where `counter()` and
//! `counters()` in `content` are resolved.
//!
//! <https://drafts.csswg.org/css-lists-3/#auto-numbering>

use std::sync::Arc;

use rustomium_css_parser::{ComponentValue, Token};

use crate::input::Input;
use crate::values::parse_integer;

/// One counter of a `counter-*` property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CounterEntry {
    /// The counter's name (case-sensitive).
    pub name: Arc<str>,
    /// The integer, if given (`counter-reset` defaults to 0, or to the
    /// computed initial value of a reversed counter; `counter-increment`
    /// to 1; `counter-set` to 0).
    pub value: Option<i32>,
    /// `reversed(name)` (`counter-reset` only).
    pub reversed: bool,
}

/// A computed `counter-*` value: `None` is `none`.
pub type Counters = Option<Arc<[CounterEntry]>>;

/// Which `counter-*` property (for parsing and serialization).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CounterProperty {
    /// `counter-reset`.
    Reset,
    /// `counter-increment`.
    Increment,
    /// `counter-set`.
    Set,
}

impl CounterProperty {
    /// The integer an entry without one stands for (not for reversed
    /// counters, whose initial value is computed).
    pub fn default_value(self) -> i32 {
        match self {
            CounterProperty::Increment => 1,
            CounterProperty::Reset | CounterProperty::Set => 0,
        }
    }
}

/// Whether `name` is a valid `<counter-name>` (a `<custom-ident>` that is
/// not `none`).
fn valid_name(name: &str) -> bool {
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "none" | "initial" | "inherit" | "unset" | "default" | "revert" | "revert-layer"
    )
}

/// Parses a `counter-*` value: `none | [ <counter-name> <integer>? ]+`,
/// with `reversed(<counter-name>)` for `counter-reset`.
pub fn parse_counters(input: &mut Input<'_>, property: CounterProperty) -> Option<Counters> {
    if input
        .try_parse(|i| {
            i.ident()
                .filter(|s| s.eq_ignore_ascii_case("none"))
                .map(|_| ())
        })
        .is_some()
    {
        return input.is_exhausted().then_some(None);
    }
    let mut out = Vec::new();
    while !input.is_exhausted() {
        let (name, reversed) = match input.next()? {
            ComponentValue::Token(Token::Ident(s), _) => (s.as_ref(), false),
            ComponentValue::Function(f)
                if property == CounterProperty::Reset
                    && f.name.eq_ignore_ascii_case("reversed") =>
            {
                let mut a = Input::new(&f.arguments);
                let name = a.ident()?;
                if !a.is_exhausted() {
                    return None;
                }
                (name, true)
            }
            _ => return None,
        };
        if !valid_name(name) {
            return None;
        }
        let value = parse_integer(input);
        out.push(CounterEntry {
            name: name.into(),
            value,
            reversed,
        });
    }
    (!out.is_empty()).then(|| Some(Arc::from(out)))
}

/// Serializes a computed `counter-*` value (integers made explicit, but
/// for reversed counters without one).
pub fn to_css(value: &Counters, property: CounterProperty) -> String {
    let Some(list) = value else {
        return "none".into();
    };
    let mut out = String::new();
    for (i, e) in list.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        if e.reversed {
            out.push_str(&format!("reversed({})", e.name));
            if let Some(v) = e.value {
                out.push_str(&format!(" {v}"));
            }
        } else {
            let v = e.value.unwrap_or(property.default_value());
            out.push_str(&format!("{} {v}", e.name));
        }
    }
    out
}

/// Whether `value` names `name`.
pub fn mentions(value: &Counters, name: &str) -> bool {
    value
        .as_ref()
        .is_some_and(|l| l.iter().any(|e| &*e.name == name))
}
