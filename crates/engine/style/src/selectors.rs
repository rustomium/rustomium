//! Selectors Level 4: data model, parsing and specificity.
//!
//! <https://www.w3.org/TR/selectors-4/>
//!
//! A [`Selector`] stores its simple selectors right to left: the rightmost
//! compound first, then a [`Component::Combinator`], then the next compound
//! to the left, and so on. Matching (in [`crate::matching`]) walks this
//! order, which is how right-to-left matching works.

use std::collections::HashMap;

use rustomium_css_parser::{BlockKind, ComponentValue, Function, Token, parse_an_plus_b};
use rustomium_dom::Namespace;

use crate::input::split_commas;

/// Maximum nesting depth of `:is()`/`:not()`/`:has()`… (hostile input guard).
const MAX_DEPTH: u32 = 24;

/// A combinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Combinator {
    /// ` ` (descendant)
    Descendant,
    /// `>`
    Child,
    /// `+`
    NextSibling,
    /// `~`
    LaterSibling,
    /// From a slotted element to the slot it is assigned to (no CSS
    /// syntax: the left side of `::slotted()`).
    Slot,
}

/// A pseudo-element.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PseudoElement {
    /// `::before`
    Before,
    /// `::after`
    After,
    /// `::marker`
    Marker,
    /// `::selection` (highlight colours of selected text)
    Selection,
    /// `::backdrop` (behind top-layer elements)
    Backdrop,
    /// `::highlight(name)` (a custom highlight, CSS Custom Highlight API):
    /// the name's id (see [`highlight_name_id`]).
    Highlight(u16),
    /// A pseudo-element we parse but never generate (`::placeholder`,
    /// `::first-line`, …); rules using it never apply.
    Unsupported,
}

/// The names of `::highlight()` pseudo-elements, by id.
static HIGHLIGHT_NAMES: std::sync::Mutex<Vec<Box<str>>> = std::sync::Mutex::new(Vec::new());

/// The id of the custom highlight name `name` (`::highlight(name)`);
/// `None` once too many names were seen.
pub fn highlight_name_id(name: &str) -> Option<u16> {
    let mut names = HIGHLIGHT_NAMES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(i) = names.iter().position(|n| &**n == name) {
        return u16::try_from(i).ok();
    }
    let id = u16::try_from(names.len()).ok()?;
    names.push(name.into());
    Some(id)
}

/// The id of `name` if a `::highlight(name)` selector was parsed.
pub fn known_highlight_name(name: &str) -> Option<u16> {
    let names = HIGHLIGHT_NAMES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    names
        .iter()
        .position(|n| &**n == name)
        .and_then(|i| u16::try_from(i).ok())
}

/// An attribute selector operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttrOperator {
    /// `[a]`
    Exists,
    /// `[a=v]`
    Equals,
    /// `[a~=v]`
    Includes,
    /// `[a|=v]`
    DashMatch,
    /// `[a^=v]`
    Prefix,
    /// `[a$=v]`
    Suffix,
    /// `[a*=v]`
    Substring,
}

/// Case sensitivity of an attribute selector's value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttrCase {
    /// No flag: case-sensitive, except HTML's case-insensitive attributes on HTML elements.
    Default,
    /// `i`
    Insensitive,
    /// `s`
    Sensitive,
}

/// Which namespace an attribute selector matches.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AttrNamespace {
    /// No prefix or `|attr`: attributes in no namespace.
    None,
    /// `*|attr`: any namespace.
    Any,
    /// `ns|attr`.
    Specific(Namespace),
}

/// An attribute selector.
#[derive(Debug, Clone, PartialEq)]
pub struct AttrSelector {
    /// Local name as written.
    pub name: Box<str>,
    /// ASCII-lowercased local name (used for HTML elements).
    pub lower_name: Box<str>,
    /// The name's bits in an element's attribute word
    /// ([`rustomium_dom::class_token_bits`] of it).
    pub bits: u64,
    /// Namespace constraint.
    pub namespace: AttrNamespace,
    /// Operator.
    pub operator: AttrOperator,
    /// Value (empty for `Exists`).
    pub value: Box<str>,
    /// Case flag.
    pub case: AttrCase,
}

/// `:nth-*()` kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NthKind {
    /// `:nth-child`
    Child,
    /// `:nth-last-child`
    LastChild,
    /// `:nth-of-type`
    OfType,
    /// `:nth-last-of-type`
    LastOfType,
}

/// An `:nth-*()` pseudo-class (the structural `:first-child` etc. map to it).
#[derive(Debug, Clone, PartialEq)]
pub struct NthSelector {
    /// Kind.
    pub kind: NthKind,
    /// A.
    pub a: i32,
    /// B.
    pub b: i32,
    /// `of S`.
    pub of: Option<Box<[Selector]>>,
}

impl NthSelector {
    /// Whether the 1-based `index` matches `An+B`.
    pub fn matches_index(&self, index: i64) -> bool {
        let (a, b) = (i64::from(self.a), i64::from(self.b));
        if a == 0 {
            return index == b;
        }
        let diff = index - b;
        diff % a == 0 && diff / a >= 0
    }
}

/// `:dir()` argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Dir {
    /// `ltr`
    Ltr,
    /// `rtl`
    Rtl,
}

/// A relative selector (argument of `:has()`): its components end with
/// [`Component::RelativeAnchor`] after the leading combinator.
#[derive(Debug, Clone, PartialEq)]
pub struct RelativeSelector {
    /// The leading combinator (descendant if none was written).
    pub combinator: Combinator,
    /// The selector, ending with `<combinator> <anchor>`.
    pub selector: Selector,
}

/// A simple selector or combinator.
#[derive(Debug, Clone, PartialEq)]
pub enum Component {
    /// A combinator between compounds.
    Combinator(Combinator),
    /// A type selector.
    LocalName {
        /// As written.
        name: Box<str>,
        /// ASCII-lowercased (for HTML elements in HTML documents).
        lower: Box<str>,
    },
    /// A namespace constraint on the element (`ns|E`, `|E`, or the default namespace).
    Namespace(Option<Namespace>),
    /// `#id`
    Id(Box<str>),
    /// `.class`, with the bits the class sets in an element's class word
    /// (`rustomium_dom::class_token_bits`): an element whose word lacks
    /// one cannot match.
    Class(Box<str>, u64),
    /// `[attr…]`
    Attribute(Box<AttrSelector>),
    /// `:root`
    Root,
    /// `:empty`
    Empty,
    /// `:nth-*()`, `:first-child`, …
    Nth(Box<NthSelector>),
    /// `:only-child`
    OnlyChild,
    /// `:only-of-type`
    OnlyOfType,
    /// `:any-link`
    AnyLink,
    /// `:link` (an unvisited link)
    Link,
    /// `:visited` (see
    /// [`ElementStateProvider::visited`](crate::matching::ElementStateProvider::visited))
    Visited,
    /// `:hover`
    Hover,
    /// `:active`
    Active,
    /// `:focus`
    Focus,
    /// `:focus-visible`
    FocusVisible,
    /// `:focus-within`
    FocusWithin,
    /// `:target`
    Target,
    /// `:checked`
    Checked,
    /// `:indeterminate`
    Indeterminate,
    /// `:disabled`
    Disabled,
    /// `:enabled`
    Enabled,
    /// `:required`
    Required,
    /// `:optional`
    Optional,
    /// `:read-only`
    ReadOnly,
    /// `:read-write`
    ReadWrite,
    /// `:placeholder-shown`
    PlaceholderShown,
    /// `:valid` (constraint validation; see
    /// [`ElementStateProvider::validity`](crate::matching::ElementStateProvider::validity))
    Valid,
    /// `:invalid`
    Invalid,
    /// `:default`
    Default,
    /// `:defined`
    Defined,
    /// `:state(<custom-ident>)`: the custom element's `CustomStateSet`
    /// holds the identifier.
    State(Box<str>),
    /// `:lang(…)`
    Lang(Box<[Box<str>]>),
    /// `:dir(…)`
    Dir(Dir),
    /// `:heading` / `:heading(n, …)` (empty list = any level)
    Heading(Box<[i32]>),
    /// `:scope` (or `&` outside nesting): the root element.
    Scope,
    /// `:modal` (a modal dialog)
    Modal,
    /// `:popover-open` (a showing popover)
    PopoverOpen,
    /// `:fullscreen` (the fullscreen element)
    Fullscreen,
    /// `:picture-in-picture` (the video shown in a window of its own)
    PictureInPicture,
    /// `:open` (`details`/`dialog` with `open`)
    Open,
    /// A pseudo-class we recognize but that never matches (`:visited`,
    /// `:autofill`, …).
    Never,
    /// A pseudo-class that always matches (`:valid`, `:in-range`, …).
    Always,
    /// `:is()` (also used for `&`).
    Is(Box<[Selector]>),
    /// `:where()`
    Where(Box<[Selector]>),
    /// `:not()`
    Not(Box<[Selector]>),
    /// `:has()`
    Has(Box<[RelativeSelector]>),
    /// The anchor element of a relative selector.
    RelativeAnchor,
    /// `:host` / `:host(<compound>)`: the shadow host, from its shadow
    /// tree's styles.
    Host(Option<Box<[Selector]>>),
    /// `:host-context(<compound>)`.
    HostContext(Box<[Selector]>),
    /// `::slotted(<compound>)` (the rightmost compound of a slotted
    /// selector; the slot part follows a [`Combinator::Slot`]).
    Slotted(Box<[Selector]>),
}

impl Component {
    fn is_combinator(&self) -> bool {
        matches!(self, Component::Combinator(_))
    }
}

/// A complex selector.
#[derive(Debug, Clone, PartialEq)]
pub struct Selector {
    /// Simple selectors and combinators, right to left.
    pub components: Vec<Component>,
    /// Specificity packed as `a << 20 | b << 10 | c` (each saturating at 1023).
    pub specificity: u32,
    /// The pseudo-element this selector targets, if any.
    pub pseudo_element: Option<PseudoElement>,
}

impl Selector {
    /// Approximate CSS text of the selector, for diagnostics (traces);
    /// not a CSSOM serialization.
    pub fn describe(&self) -> String {
        let mut out = String::new();
        describe_components(&self.components, &mut out);
        out
    }
}

/// Writes right-to-left `components` as left-to-right CSS text.
fn describe_components(components: &[Component], out: &mut String) {
    let mut parts: Vec<(&[Component], Option<Combinator>)> = Vec::new();
    let mut rest = components;
    loop {
        match rest.iter().position(Component::is_combinator) {
            Some(i) => {
                let Component::Combinator(c) = &rest[i] else {
                    break;
                };
                parts.push((&rest[..i], Some(*c)));
                rest = &rest[i + 1..];
            }
            None => {
                parts.push((rest, None));
                break;
            }
        }
    }
    // Each compound's combinator is the one on its left.
    for (compound, combinator) in parts.iter().rev() {
        match combinator {
            Some(Combinator::Descendant) => out.push(' '),
            Some(Combinator::Child) => out.push_str(" > "),
            Some(Combinator::NextSibling) => out.push_str(" + "),
            Some(Combinator::LaterSibling) => out.push_str(" ~ "),
            Some(Combinator::Slot) => out.push_str(" <slot> "),
            None => {}
        }
        for c in compound.iter() {
            describe_simple(c, out);
        }
    }
}

fn describe_list(name: &str, list: &[Selector], out: &mut String) {
    out.push_str(name);
    out.push('(');
    for (i, s) in list.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        describe_components(&s.components, out);
    }
    out.push(')');
}

fn describe_simple(c: &Component, out: &mut String) {
    use std::fmt::Write as _;
    match c {
        Component::Combinator(_) | Component::Namespace(_) => {}
        Component::LocalName { name, .. } => out.push_str(name),
        Component::Id(id) => {
            let _ = write!(out, "#{id}");
        }
        Component::Class(class, _) => {
            let _ = write!(out, ".{class}");
        }
        Component::Attribute(a) => {
            let op = match a.operator {
                AttrOperator::Exists => "",
                AttrOperator::Equals => "=",
                AttrOperator::Includes => "~=",
                AttrOperator::DashMatch => "|=",
                AttrOperator::Prefix => "^=",
                AttrOperator::Suffix => "$=",
                AttrOperator::Substring => "*=",
            };
            if op.is_empty() {
                let _ = write!(out, "[{}]", a.lower_name);
            } else {
                let _ = write!(out, "[{}{op}{:?}]", a.lower_name, a.value);
            }
        }
        Component::RelativeAnchor => out.push_str(":scope"),
        Component::Is(l) => describe_list(":is", l, out),
        Component::Where(l) => describe_list(":where", l, out),
        Component::Not(l) => describe_list(":not", l, out),
        Component::Host(Some(l)) => describe_list(":host", l, out),
        Component::HostContext(l) => describe_list(":host-context", l, out),
        Component::Slotted(l) => describe_list("::slotted", l, out),
        Component::Has(rels) => {
            out.push_str(":has(");
            for (i, r) in rels.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                // The anchor and the leading combinator are implied.
                let comps = &r.selector.components;
                let end = comps.len().saturating_sub(2);
                match r.combinator {
                    Combinator::Child => out.push_str("> "),
                    Combinator::NextSibling => out.push_str("+ "),
                    Combinator::LaterSibling => out.push_str("~ "),
                    _ => {}
                }
                describe_components(&comps[..end], out);
            }
            out.push(')');
        }
        Component::Nth(n) => {
            let kind = match n.kind {
                NthKind::Child => "nth-child",
                NthKind::LastChild => "nth-last-child",
                NthKind::OfType => "nth-of-type",
                NthKind::LastOfType => "nth-last-of-type",
            };
            let _ = write!(out, ":{kind}({}n+{})", n.a, n.b);
        }
        other => {
            let name = format!("{other:?}");
            let name = name.split(['(', ' ', '{']).next().unwrap_or("");
            out.push(':');
            for (i, ch) in name.chars().enumerate() {
                if ch.is_ascii_uppercase() {
                    if i > 0 {
                        out.push('-');
                    }
                    out.push(ch.to_ascii_lowercase());
                } else {
                    out.push(ch);
                }
            }
        }
    }
}

/// `(a, b, c)` specificity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, PartialOrd, Ord)]
pub struct Specificity {
    /// ID selectors.
    pub a: u32,
    /// Classes, attributes, pseudo-classes.
    pub b: u32,
    /// Types and pseudo-elements.
    pub c: u32,
}

impl Specificity {
    fn pack(self) -> u32 {
        (self.a.min(1023) << 20) | (self.b.min(1023) << 10) | self.c.min(1023)
    }

    fn unpack(v: u32) -> Self {
        Specificity {
            a: v >> 20,
            b: (v >> 10) & 1023,
            c: v & 1023,
        }
    }

    fn add(self, o: Specificity) -> Self {
        Specificity {
            a: self.a + o.a,
            b: self.b + o.b,
            c: self.c + o.c,
        }
    }
}

impl Selector {
    /// The specificity as `(a, b, c)`.
    pub fn specificity(&self) -> Specificity {
        Specificity::unpack(self.specificity)
    }

    /// The rightmost compound's components.
    pub fn rightmost_compound(&self) -> &[Component] {
        let end = self
            .components
            .iter()
            .position(Component::is_combinator)
            .unwrap_or(self.components.len());
        &self.components[..end]
    }
}

fn max_specificity(list: &[Selector]) -> Specificity {
    list.iter()
        .map(Selector::specificity)
        .max()
        .unwrap_or_default()
}

fn component_specificity(c: &Component) -> Specificity {
    let b1 = Specificity { a: 0, b: 1, c: 0 };
    match c {
        Component::Combinator(_)
        | Component::Namespace(_)
        | Component::Where(_)
        | Component::RelativeAnchor => Specificity::default(),
        Component::Scope => b1,
        Component::LocalName { .. } => Specificity { a: 0, b: 0, c: 1 },
        Component::Id(_) => Specificity { a: 1, b: 0, c: 0 },
        Component::Is(l) | Component::Not(l) => max_specificity(l),
        Component::Has(l) => l
            .iter()
            .map(|r| r.selector.specificity())
            .max()
            .unwrap_or_default(),
        Component::Nth(n) => b1.add(n.of.as_deref().map(max_specificity).unwrap_or_default()),
        Component::Host(l) => b1.add(l.as_deref().map(max_specificity).unwrap_or_default()),
        Component::HostContext(l) => b1.add(max_specificity(l)),
        Component::Slotted(l) => Specificity { a: 0, b: 0, c: 1 }.add(max_specificity(l)),
        _ => b1,
    }
}

impl Selector {
    /// Whether this is a `::slotted()` selector.
    pub fn is_slotted(&self) -> bool {
        self.components
            .iter()
            .any(|c| matches!(c, Component::Combinator(Combinator::Slot)))
    }

    /// Whether the rightmost compound uses `:host` / `:host()` /
    /// `:host-context()` (it can then only match a shadow host).
    pub fn targets_host(&self) -> bool {
        self.rightmost_compound().iter().any(|c| {
            matches!(c, Component::Host(_) | Component::HostContext(_))
                || matches!(c, Component::Is(l) | Component::Where(l) if l.iter().any(Selector::targets_host))
        })
    }
}

/// Context for parsing selectors.
#[derive(Debug, Clone, Default)]
pub struct SelectorContext {
    /// `@namespace` prefixes.
    pub namespaces: HashMap<Box<str>, Namespace>,
    /// The default namespace (`@namespace url(...)` without prefix).
    pub default_namespace: Option<Namespace>,
    /// The parent rule's selectors, inside a nested style rule.
    pub parent: Option<Box<[Selector]>>,
    /// Whether the parent is an `@scope` rule's scoping root
    /// ([`scope_parent_selector`]): a selector with `:scope` is then not
    /// made relative to it.
    pub scoped: bool,
}

/// `:where(:scope)`: what the rules of an `@scope` rule are relative to
/// (and what `&` stands for in them).
pub fn scope_parent_selector() -> Selector {
    finish(
        vec![Component::Where(Box::new([finish(
            vec![Component::Scope],
            None,
        )]))],
        None,
    )
}

struct Parser<'a> {
    ctx: &'a SelectorContext,
    depth: u32,
}

/// Parses a `<selector-list>` (invalid if any selector is invalid).
///
/// In a nested context (`ctx.parent` set), selectors without `&` are
/// relative to the parent (`> a` means `& > a`, `a` means `& a`).
pub fn parse_selector_list(
    values: &[ComponentValue],
    ctx: &SelectorContext,
) -> Option<Vec<Selector>> {
    let p = Parser { ctx, depth: 0 };
    p.selector_list(values, ctx.parent.is_some(), false)
}

/// `-webkit-` pseudo-elements Blink implements: the others are valid in
/// selectors (never generated) but not "supported" for
/// `@supports selector()`.
const KNOWN_WEBKIT_PSEUDO_ELEMENTS: &[&str] = &[
    "-webkit-scrollbar",
    "-webkit-scrollbar-button",
    "-webkit-scrollbar-corner",
    "-webkit-scrollbar-thumb",
    "-webkit-scrollbar-track",
    "-webkit-scrollbar-track-piece",
    "-webkit-resizer",
    "-webkit-input-placeholder",
    "-webkit-file-upload-button",
    "-webkit-search-cancel-button",
    "-webkit-search-decoration",
    "-webkit-search-results-button",
    "-webkit-search-results-decoration",
    "-webkit-inner-spin-button",
    "-webkit-outer-spin-button",
    "-webkit-details-marker",
    "-webkit-calendar-picker-indicator",
    "-webkit-datetime-edit",
    "-webkit-progress-bar",
    "-webkit-progress-value",
    "-webkit-progress-inner-element",
    "-webkit-meter-bar",
    "-webkit-meter-optimum-value",
    "-webkit-meter-suboptimum-value",
    "-webkit-meter-even-less-good-value",
    "-webkit-slider-thumb",
    "-webkit-slider-runnable-track",
    "-webkit-color-swatch",
    "-webkit-color-swatch-wrapper",
    "-webkit-textfield-decoration-container",
];

/// Whether `values` (a selector) uses a `-webkit-` pseudo-element that is
/// not one Blink implements (`@supports selector(::-webkit-x)` is false).
pub fn uses_unknown_webkit_pseudo_element(values: &[ComponentValue]) -> bool {
    values.windows(3).any(|w| {
        matches!(w[0].token(), Some(Token::Colon))
            && matches!(w[1].token(), Some(Token::Colon))
            && w[2].ident().is_some_and(|n| {
                let n = n.to_ascii_lowercase();
                n.starts_with("-webkit-") && !KNOWN_WEBKIT_PSEUDO_ELEMENTS.contains(&n.as_str())
            })
    }) || values.iter().any(|v| match v {
        ComponentValue::Function(f) => uses_unknown_webkit_pseudo_element(&f.arguments),
        _ => false,
    })
}

/// Parses a single complex selector (convenience for tests and tools).
pub fn parse_selector_str(text: &str) -> Option<Vec<Selector>> {
    let values = rustomium_css_parser::parse_component_values(text).output;
    parse_selector_list(&values, &SelectorContext::default())
}

impl Parser<'_> {
    fn nested(&self) -> Parser<'_> {
        Parser {
            ctx: self.ctx,
            depth: self.depth + 1,
        }
    }

    fn selector_list(
        &self,
        values: &[ComponentValue],
        nest_relative: bool,
        forgiving: bool,
    ) -> Option<Vec<Selector>> {
        if self.depth > MAX_DEPTH {
            return None;
        }
        let mut out = Vec::new();
        for part in split_commas(values) {
            match self.complex(part, nest_relative) {
                Some(s) => out.push(s),
                None if forgiving => {}
                None => return None,
            }
        }
        if out.is_empty() && !forgiving {
            return None;
        }
        Some(out)
    }

    /// Parses a complex selector. With `nest_relative`, a leading combinator
    /// is allowed and the parent selector (`&`) is implied when absent.
    fn complex(&self, values: &[ComponentValue], nest_relative: bool) -> Option<Selector> {
        let mut toks = Toks::new(values);
        toks.skip_ws();
        let mut leading = None;
        if nest_relative && let Some(c) = toks.combinator_token() {
            leading = Some(c);
            toks.skip_ws();
        }
        // Compounds left to right, with the combinator preceding each.
        let mut compounds: Vec<(Option<Combinator>, Vec<Component>, Option<PseudoElement>)> =
            Vec::new();
        let mut pending: Option<Combinator> = None;
        let mut uses_nesting = false;
        loop {
            let (compound, pseudo, nesting) = self.compound(&mut toks)?;
            uses_nesting |= nesting;
            compounds.push((pending.take(), compound, pseudo));
            let had_ws = toks.skip_ws();
            if toks.at_end() {
                break;
            }
            if let Some(c) = toks.combinator_token() {
                pending = Some(c);
                toks.skip_ws();
            } else if had_ws {
                pending = Some(Combinator::Descendant);
            } else {
                return None;
            }
            // A pseudo-element must be in the last compound.
            if compounds.last().is_some_and(|c| c.2.is_some()) {
                return None;
            }
        }
        if pending.is_some() {
            return None;
        }
        let pseudo_element = compounds.last().and_then(|c| c.2);
        let mut components = Vec::new();
        for (comb, compound, _) in compounds.into_iter().rev() {
            components.extend(compound);
            if let Some(c) = comb {
                components.push(Component::Combinator(c));
            }
        }
        // (In an `@scope` rule, `:scope` marks the selector as relative
        // to the root as `&` does.)
        let uses_nesting = uses_nesting
            || (self.ctx.scoped && components.iter().any(|c| matches!(c, Component::Scope)));
        if nest_relative && (!uses_nesting || leading.is_some()) {
            // Implicit `&` (or `& <leading>`) on the left.
            components.push(Component::Combinator(
                leading.unwrap_or(Combinator::Descendant),
            ));
            components.push(self.nesting_component());
        } else if leading.is_some() {
            return None;
        }
        Some(finish(components, pseudo_element))
    }

    /// The component `&` stands for.
    fn nesting_component(&self) -> Component {
        match &self.ctx.parent {
            Some(parent) => Component::Is(
                parent
                    .iter()
                    .filter(|s| s.pseudo_element.is_none())
                    .cloned()
                    .collect(),
            ),
            None => Component::Scope,
        }
    }

    /// Parses one compound selector; returns its components (in source
    /// order), its pseudo-element and whether it used `&`.
    #[allow(clippy::type_complexity)]
    fn compound(
        &self,
        toks: &mut Toks<'_>,
    ) -> Option<(Vec<Component>, Option<PseudoElement>, bool)> {
        let mut out = Vec::new();
        let mut pseudo = None;
        let mut nesting = false;
        // Type selector, with optional namespace prefix.
        let mut implicit = 0;
        let mut has_type = false;
        if let Some(type_sel) = self.type_selector(toks)? {
            out.extend(type_sel);
            has_type = true;
        } else if let Some(ns) = &self.ctx.default_namespace {
            out.push(Component::Namespace(Some(ns.clone())));
            implicit = 1;
        }
        while let Some(v) = toks.peek() {
            match v {
                ComponentValue::Token(Token::Hash { value, is_id: true }, _)
                    if pseudo.is_none() =>
                {
                    toks.bump();
                    out.push(Component::Id(value.clone()));
                }
                ComponentValue::Token(Token::Delim('.'), _) if pseudo.is_none() => {
                    toks.bump();
                    match toks.bump()? {
                        ComponentValue::Token(Token::Ident(name), _) => {
                            out.push(Component::Class(
                                name.clone(),
                                rustomium_dom::class_token_bits(name.as_bytes()),
                            ));
                        }
                        _ => return None,
                    }
                }
                ComponentValue::Token(Token::Delim('&'), _) if pseudo.is_none() => {
                    toks.bump();
                    nesting = true;
                    out.push(self.nesting_component());
                }
                ComponentValue::Block(b) if b.kind == BlockKind::Square && pseudo.is_none() => {
                    toks.bump();
                    out.push(Component::Attribute(Box::new(self.attribute(&b.contents)?)));
                }
                ComponentValue::Token(Token::Colon, _) => {
                    toks.bump();
                    if matches!(toks.peek()?.token(), Some(Token::Colon)) {
                        toks.bump();
                        if pseudo.is_some() {
                            return None;
                        }
                        if let Some(ComponentValue::Function(f)) = toks.peek()
                            && f.name.eq_ignore_ascii_case("slotted")
                        {
                            toks.bump();
                            let list = self.nested().selector_list(&f.arguments, false, false)?;
                            // The argument is a single compound selector.
                            if list.iter().any(|s| {
                                s.pseudo_element.is_some()
                                    || s.components.iter().any(Component::is_combinator)
                            }) {
                                return None;
                            }
                            if toks.peek().is_some_and(|v| !v.is_whitespace()) {
                                return None;
                            }
                            let mut comps = vec![
                                Component::Slotted(list.into()),
                                Component::Combinator(Combinator::Slot),
                            ];
                            if out.len() == implicit && !has_type {
                                comps.push(Component::Always);
                            }
                            comps.extend(out);
                            return Some((comps, None, nesting));
                        }
                        pseudo = Some(self.pseudo_element(toks.bump()?)?);
                    } else if let Some(legacy) = toks.peek().and_then(|v| {
                        let n = v.ident()?.to_ascii_lowercase();
                        matches!(
                            n.as_str(),
                            "before" | "after" | "first-line" | "first-letter"
                        )
                        .then_some(n)
                    }) {
                        // CSS 2 single-colon pseudo-elements.
                        toks.bump();
                        if pseudo.is_some() {
                            return None;
                        }
                        pseudo = Some(match legacy.as_str() {
                            "before" => PseudoElement::Before,
                            "after" => PseudoElement::After,
                            _ => PseudoElement::Unsupported,
                        });
                    } else {
                        let pc = self.pseudo_class(toks.bump()?)?;
                        // Only user-action pseudo-classes may follow a pseudo-element.
                        if pseudo.is_some()
                            && !matches!(
                                pc,
                                Component::Hover
                                    | Component::Active
                                    | Component::Focus
                                    | Component::FocusVisible
                                    | Component::FocusWithin
                                    | Component::Never
                                    | Component::PictureInPicture
                                    | Component::State(_)
                                    | Component::Is(_)
                                    | Component::Where(_)
                                    | Component::Not(_)
                            )
                        {
                            return None;
                        }
                        out.push(pc);
                    }
                }
                _ => break,
            }
        }
        if out.len() == implicit && !has_type && pseudo.is_none() {
            return None;
        }
        Some((out, pseudo, nesting))
    }

    /// `ns|E`, `*|E`, `|E`, `E`, `*` … Returns `Some(None)` if there is no
    /// type selector, `None` on a syntax error.
    fn type_selector(&self, toks: &mut Toks<'_>) -> Option<Option<Vec<Component>>> {
        let save = toks.pos;
        let first = toks.peek();
        let name_of = |v: Option<&ComponentValue>| -> Option<Option<Box<str>>> {
            match v? {
                ComponentValue::Token(Token::Ident(n), _) => Some(Some(n.clone())),
                ComponentValue::Token(Token::Delim('*'), _) => Some(None),
                _ => None,
            }
        };
        let is_bar = |v: Option<&ComponentValue>| v.is_some_and(|v| v.is_delim('|'));
        // `|E` (no namespace).
        if is_bar(first) {
            toks.bump();
            let Some(name) = name_of(toks.peek()) else {
                toks.pos = save;
                return None;
            };
            toks.bump();
            return Some(Some(type_components(Some(None), name)));
        }
        let Some(prefix_or_name) = name_of(first) else {
            return Some(None);
        };
        toks.bump();
        // `ns|E` — but not `ns|=` (attribute operator inside [ ]) which can't occur here.
        if is_bar(toks.peek()) {
            let after = toks.peek_at(toks.pos + 1);
            if let Some(name) = name_of(after) {
                toks.bump();
                toks.bump();
                let ns = match prefix_or_name {
                    None => None, // `*|E`: any namespace.
                    Some(prefix) => Some(self.ctx.namespaces.get(&prefix).cloned()?),
                };
                let ns_constraint = ns.map(Some);
                return Some(Some(type_components(ns_constraint, name)));
            }
        }
        let ns = self.ctx.default_namespace.clone().map(Some);
        Some(Some(type_components(ns, prefix_or_name)))
    }

    fn attribute(&self, contents: &[ComponentValue]) -> Option<AttrSelector> {
        let mut t = Toks::new(contents);
        t.skip_ws();
        // [ns|attr], [*|attr], [|attr], [attr]
        let mut namespace = AttrNamespace::None;
        let first = t.bump()?.clone();
        let name: Box<str> = match &first {
            ComponentValue::Token(Token::Delim('|'), _) => match t.bump()? {
                ComponentValue::Token(Token::Ident(n), _) => n.clone(),
                _ => return None,
            },
            ComponentValue::Token(Token::Delim('*'), _) => {
                if !t.bump()?.is_delim('|') {
                    return None;
                }
                namespace = AttrNamespace::Any;
                match t.bump()? {
                    ComponentValue::Token(Token::Ident(n), _) => n.clone(),
                    _ => return None,
                }
            }
            ComponentValue::Token(Token::Ident(n), _) => {
                let is_ns = t.peek().is_some_and(|v| v.is_delim('|'))
                    && matches!(
                        t.peek_at(t.pos + 1).and_then(ComponentValue::token),
                        Some(Token::Ident(_))
                    );
                if is_ns {
                    t.bump();
                    namespace = AttrNamespace::Specific(self.ctx.namespaces.get(n).cloned()?);
                    match t.bump()? {
                        ComponentValue::Token(Token::Ident(local), _) => local.clone(),
                        _ => return None,
                    }
                } else {
                    n.clone()
                }
            }
            _ => return None,
        };
        t.skip_ws();
        let lower_name: Box<str> = name.to_ascii_lowercase().into();
        let bits = rustomium_dom::class_token_bits(name.as_bytes());
        if t.at_end() {
            return Some(AttrSelector {
                name,
                lower_name,
                bits,
                namespace,
                operator: AttrOperator::Exists,
                value: "".into(),
                case: AttrCase::Default,
            });
        }
        let operator = match t.bump()? {
            ComponentValue::Token(Token::Delim('='), _) => AttrOperator::Equals,
            ComponentValue::Token(Token::Delim(c), loc) => {
                let op = match c {
                    '~' => AttrOperator::Includes,
                    '|' => AttrOperator::DashMatch,
                    '^' => AttrOperator::Prefix,
                    '$' => AttrOperator::Suffix,
                    '*' => AttrOperator::Substring,
                    _ => return None,
                };
                // The `=` must follow immediately.
                match t.bump()? {
                    ComponentValue::Token(Token::Delim('='), l2) if l2.offset == loc.offset + 1 => {
                        op
                    }
                    _ => return None,
                }
            }
            _ => return None,
        };
        t.skip_ws();
        let value: Box<str> = match t.bump()? {
            ComponentValue::Token(Token::Ident(v) | Token::String(v), _) => v.clone(),
            _ => return None,
        };
        t.skip_ws();
        let case = match t.bump() {
            None => AttrCase::Default,
            Some(v) if v.is_ident("i") => AttrCase::Insensitive,
            Some(v) if v.is_ident("s") => AttrCase::Sensitive,
            Some(_) => return None,
        };
        t.skip_ws();
        if !t.at_end() {
            return None;
        }
        Some(AttrSelector {
            name,
            lower_name,
            bits,
            namespace,
            operator,
            value,
            case,
        })
    }

    fn pseudo_element(&self, v: &ComponentValue) -> Option<PseudoElement> {
        let name = match v {
            ComponentValue::Token(Token::Ident(n), _) => n.to_ascii_lowercase(),
            ComponentValue::Function(f) => {
                // `::part()`, `::slotted()`, `::highlight()`, `::picker()`…
                let n = f.name.to_ascii_lowercase();
                if n == "highlight" {
                    let mut t = Toks::new(&f.arguments);
                    t.skip_ws();
                    // `::highlight(*)` (every highlight): parsed, not
                    // painted.
                    let tok = t.bump()?;
                    if matches!(tok, ComponentValue::Token(Token::Delim('*'), _)) {
                        t.skip_ws();
                        return t.at_end().then_some(PseudoElement::Unsupported);
                    }
                    let name = tok.ident()?;
                    t.skip_ws();
                    if !t.at_end() {
                        return None;
                    }
                    return Some(
                        highlight_name_id(name)
                            .map_or(PseudoElement::Unsupported, PseudoElement::Highlight),
                    );
                }
                return matches!(
                    n.as_str(),
                    "part"
                        | "slotted"
                        | "picker"
                        | "view-transition-group"
                        | "view-transition-image-pair"
                        | "view-transition-old"
                        | "view-transition-new"
                        | "cue"
                        | "cue-region"
                )
                .then_some(PseudoElement::Unsupported);
            }
            _ => return None,
        };
        Some(match name.as_str() {
            "before" => PseudoElement::Before,
            "after" => PseudoElement::After,
            "marker" => PseudoElement::Marker,
            "selection" => PseudoElement::Selection,
            "backdrop" => PseudoElement::Backdrop,
            "placeholder"
            | "first-line"
            | "first-letter"
            | "file-selector-button"
            | "details-content"
            | "target-text"
            | "spelling-error"
            | "grammar-error"
            | "cue"
            | "picker-icon"
            | "checkmark"
            | "scroll-marker"
            | "scroll-marker-group"
            | "view-transition"
            | "search-text" => PseudoElement::Unsupported,
            // `-webkit-` pseudo-elements are valid (and never generated), as
            // in WebKit and Blink, whose behaviour pages written for them
            // expect: `::-webkit-scrollbar` keeps its rule and list. Other
            // prefixes make the selector invalid.
            n if n.starts_with("-webkit-") => PseudoElement::Unsupported,
            _ => return None,
        })
    }

    fn pseudo_class(&self, v: &ComponentValue) -> Option<Component> {
        match v {
            ComponentValue::Token(Token::Ident(n), _) => {
                let n = n.to_ascii_lowercase();
                // Legacy single-colon pseudo-elements are handled by the caller
                // (`:before` → `::before`) via a special Component? No: CSS 2
                // syntax `:before` is still valid and means the pseudo-element.
                Some(match n.as_str() {
                    "root" => Component::Root,
                    "empty" => Component::Empty,
                    "first-child" => nth(NthKind::Child, 0, 1),
                    "last-child" => nth(NthKind::LastChild, 0, 1),
                    "only-child" => Component::OnlyChild,
                    "first-of-type" => nth(NthKind::OfType, 0, 1),
                    "last-of-type" => nth(NthKind::LastOfType, 0, 1),
                    "only-of-type" => Component::OnlyOfType,
                    "any-link" | "-webkit-any-link" => Component::AnyLink,
                    "link" => Component::Link,
                    "visited" => Component::Visited,
                    "local-link"
                    | "target-within"
                    | "autofill"
                    | "-webkit-autofill"
                    | "playing"
                    | "paused"
                    | "seeking"
                    | "buffering"
                    | "stalled"
                    | "muted"
                    | "volume-locked"
                    | "user-invalid"
                    | "out-of-range"
                    | "closed"
                    | "blank"
                    | "current"
                    | "past"
                    | "future"
                    | "user-valid"
                    | "interest-source"
                    | "interest-target"
                    | "has-slotted"
                    | "active-view-transition"
                    | "xr-overlay" => Component::Never,
                    "modal" => Component::Modal,
                    "popover-open" => Component::PopoverOpen,
                    "fullscreen" => Component::Fullscreen,
                    "picture-in-picture" => Component::PictureInPicture,
                    "open" => Component::Open,
                    "valid" => Component::Valid,
                    "invalid" => Component::Invalid,
                    "in-range" => Component::Always,
                    "hover" => Component::Hover,
                    "active" => Component::Active,
                    "focus" => Component::Focus,
                    "focus-visible" => Component::FocusVisible,
                    "focus-within" => Component::FocusWithin,
                    "target" => Component::Target,
                    "checked" => Component::Checked,
                    "indeterminate" => Component::Indeterminate,
                    "disabled" => Component::Disabled,
                    "enabled" => Component::Enabled,
                    "required" => Component::Required,
                    "optional" => Component::Optional,
                    "read-only" => Component::ReadOnly,
                    "read-write" => Component::ReadWrite,
                    "placeholder-shown" => Component::PlaceholderShown,
                    "default" => Component::Default,
                    "defined" => Component::Defined,
                    "host" => Component::Host(None),
                    "heading" => Component::Heading(Box::new([])),
                    "scope" => Component::Scope,
                    _ => return None,
                })
            }
            ComponentValue::Function(f) => self.functional_pseudo_class(f),
            _ => None,
        }
    }

    fn functional_pseudo_class(&self, f: &Function) -> Option<Component> {
        let n = f.name.to_ascii_lowercase();
        let args = &f.arguments;
        Some(match n.as_str() {
            "is" | "matches" | "-webkit-any" | "where" => {
                let list = self.nested().selector_list(args, false, true)?;
                let list: Box<[Selector]> = list
                    .into_iter()
                    .filter(|s| s.pseudo_element.is_none())
                    .collect();
                if n == "where" {
                    Component::Where(list)
                } else {
                    Component::Is(list)
                }
            }
            "not" => {
                let list = self.nested().selector_list(args, false, false)?;
                if list.iter().any(|s| s.pseudo_element.is_some()) {
                    return None;
                }
                Component::Not(list.into())
            }
            "has" => {
                // A `<relative-selector-list>`: not forgiving (an invalid
                // relative selector invalidates `:has()`).
                let mut rels = Vec::new();
                for part in split_commas(args) {
                    rels.push(self.nested().relative(part)?);
                }
                if rels.is_empty() {
                    return None;
                }
                Component::Has(rels.into())
            }
            "nth-child" | "nth-last-child" | "nth-of-type" | "nth-last-of-type" => {
                let kind = match n.as_str() {
                    "nth-child" => NthKind::Child,
                    "nth-last-child" => NthKind::LastChild,
                    "nth-of-type" => NthKind::OfType,
                    _ => NthKind::LastOfType,
                };
                // Split off `of S` for the -child variants.
                let of_pos = args.iter().position(|v| v.is_ident("of"));
                let (anb, of) = match of_pos {
                    Some(p) if matches!(kind, NthKind::Child | NthKind::LastChild) => {
                        let list = self.nested().selector_list(&args[p + 1..], false, false)?;
                        (&args[..p], Some(list.into_boxed_slice()))
                    }
                    Some(_) => return None,
                    None => (&args[..], None),
                };
                let (a, b) = parse_an_plus_b(anb)?;
                Component::Nth(Box::new(NthSelector { kind, a, b, of }))
            }
            "lang" => {
                let mut langs = Vec::new();
                for part in split_commas(args) {
                    let mut t = Toks::new(part);
                    t.skip_ws();
                    let v: Box<str> = match t.bump()?.token()? {
                        Token::Ident(s) | Token::String(s) => s.clone(),
                        _ => return None,
                    };
                    t.skip_ws();
                    if !t.at_end() {
                        return None;
                    }
                    langs.push(v);
                }
                Component::Lang(langs.into())
            }
            "dir" => {
                let mut t = Toks::new(args);
                t.skip_ws();
                // Any identifier is valid; others than `ltr`/`rtl` match nothing.
                let d = match t.bump()?.ident()?.to_ascii_lowercase().as_str() {
                    "ltr" => Some(Dir::Ltr),
                    "rtl" => Some(Dir::Rtl),
                    _ => None,
                };
                t.skip_ws();
                if !t.at_end() {
                    return None;
                }
                d.map_or(Component::Never, Component::Dir)
            }
            "heading" => {
                let mut levels = Vec::new();
                for part in split_commas(args) {
                    let mut t = Toks::new(part);
                    t.skip_ws();
                    match t.bump()?.token()? {
                        Token::Number(n) if n.is_integer => levels.push(n.int()?),
                        _ => return None,
                    }
                    t.skip_ws();
                    if !t.at_end() {
                        return None;
                    }
                }
                Component::Heading(levels.into())
            }
            "host" | "host-context" => {
                let list = self.nested().selector_list(args, false, false)?;
                if list.iter().any(|s| {
                    s.pseudo_element.is_some() || s.components.iter().any(Component::is_combinator)
                }) {
                    return None;
                }
                if n == "host" {
                    Component::Host(Some(list.into()))
                } else {
                    Component::HostContext(list.into())
                }
            }
            "state" => {
                // `:state(<custom-ident>)`
                let mut t = Toks::new(args);
                t.skip_ws();
                let name = t.bump()?.ident()?;
                t.skip_ws();
                if !t.at_end() {
                    return None;
                }
                Component::State(name.into())
            }
            "active-view-transition-type" => Component::Never,
            _ => return None,
        })
    }

    /// Parses a `<relative-selector>`.
    fn relative(&self, values: &[ComponentValue]) -> Option<RelativeSelector> {
        if self.depth > MAX_DEPTH {
            return None;
        }
        let mut t = Toks::new(values);
        t.skip_ws();
        let combinator = t.combinator_token().unwrap_or(Combinator::Descendant);
        t.skip_ws();
        let rest = &values[t.pos..];
        // Parse the remainder as an ordinary complex selector (no nesting).
        let ctx = SelectorContext {
            parent: None,
            scoped: false,
            ..self.ctx.clone()
        };
        let inner = Parser {
            ctx: &ctx,
            depth: self.depth,
        }
        .complex(rest, false)?;
        if inner.pseudo_element.is_some() || contains_has(&inner.components) {
            // `:has()` cannot contain pseudo-elements or nested `:has()`.
            return None;
        }
        let mut components = inner.components;
        components.push(Component::Combinator(combinator));
        components.push(Component::RelativeAnchor);
        Some(RelativeSelector {
            combinator,
            selector: finish(components, None),
        })
    }
}

fn contains_has(components: &[Component]) -> bool {
    components.iter().any(|c| match c {
        Component::Has(_) => true,
        Component::Is(l) | Component::Where(l) | Component::Not(l) => {
            l.iter().any(|s| contains_has(&s.components))
        }
        _ => false,
    })
}

fn nth(kind: NthKind, a: i32, b: i32) -> Component {
    Component::Nth(Box::new(NthSelector {
        kind,
        a,
        b,
        of: None,
    }))
}

fn type_components(ns: Option<Option<Namespace>>, name: Option<Box<str>>) -> Vec<Component> {
    let mut out = Vec::new();
    if let Some(ns) = ns {
        out.push(Component::Namespace(ns));
    }
    if let Some(name) = name {
        let lower = name.to_ascii_lowercase().into();
        out.push(Component::LocalName { name, lower });
    }
    out
}

fn finish(components: Vec<Component>, pseudo_element: Option<PseudoElement>) -> Selector {
    let mut spec = components
        .iter()
        .map(component_specificity)
        .fold(Specificity::default(), Specificity::add);
    if pseudo_element.is_some() {
        spec.c += 1;
    }
    Selector {
        components,
        specificity: spec.pack(),
        pseudo_element,
    }
}

/// A token cursor for selector parsing (whitespace is significant).
struct Toks<'a> {
    values: &'a [ComponentValue],
    pos: usize,
}

impl<'a> Toks<'a> {
    fn new(values: &'a [ComponentValue]) -> Self {
        Toks { values, pos: 0 }
    }

    fn peek(&self) -> Option<&'a ComponentValue> {
        self.values.get(self.pos)
    }

    fn peek_at(&self, i: usize) -> Option<&'a ComponentValue> {
        self.values.get(i)
    }

    fn bump(&mut self) -> Option<&'a ComponentValue> {
        let v = self.values.get(self.pos)?;
        self.pos += 1;
        Some(v)
    }

    /// Skips whitespace; returns whether any was skipped.
    fn skip_ws(&mut self) -> bool {
        let start = self.pos;
        while self.peek().is_some_and(ComponentValue::is_whitespace) {
            self.pos += 1;
        }
        self.pos > start
    }

    fn at_end(&self) -> bool {
        self.pos >= self.values.len()
    }

    fn combinator_token(&mut self) -> Option<Combinator> {
        let c = match self.peek()? {
            v if v.is_delim('>') => Combinator::Child,
            v if v.is_delim('+') => Combinator::NextSibling,
            v if v.is_delim('~') => Combinator::LaterSibling,
            _ => return None,
        };
        self.pos += 1;
        Some(c)
    }
}
