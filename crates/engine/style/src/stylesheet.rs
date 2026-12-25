//! The stylesheet model: rules parsed from CSS text.
//!
//! Supported rules: style rules (with CSS Nesting), `@media`, `@supports`,
//! `@layer` (block and statement), `@import` (recorded, with its layer,
//! `supports()` and media list; the embedder fetches it and attaches the
//! result with [`Stylesheet::set_import`]), `@font-face` (recorded for the
//! embedder), `@namespace`, `@keyframes`, `@page` (see [`crate::page`]). Other at-rules (
//! `@container`, `@property`, `@counter-style`, …) are ignored.
//!
//! <https://www.w3.org/TR/css-cascade-5/>, <https://www.w3.org/TR/css-nesting-1/>,
//! <https://www.w3.org/TR/css-conditional-3/>

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rustomium_css_parser::{
    AtRule, BlockItem, BlockKind, ComponentValue, QualifiedRule, Rule, SourceLocation, Token,
    parse_block_contents_from, parse_component_values, parse_rule_list_from, parse_stylesheet,
    parse_urange,
};
use rustomium_dom::Namespace;

use crate::input::{Input, split_commas};
use crate::media::MediaQueryList;
use crate::properties::{DeclarationBlock, is_supported_declaration, is_supported_property};
use crate::selectors::{Selector, SelectorContext, parse_selector_list};

/// A cascade origin.
///
/// <https://www.w3.org/TR/css-cascade-5/#cascading-origins>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Origin {
    /// The user agent stylesheet.
    UserAgent,
    /// User stylesheets.
    User,
    /// Author stylesheets (the page).
    Author,
}

/// A cascade layer name (dotted path). Anonymous layers get a unique name.
pub type LayerName = Arc<[Arc<str>]>;

static ANON_LAYER: AtomicU64 = AtomicU64::new(0);

fn anonymous_layer() -> LayerName {
    let n = ANON_LAYER.fetch_add(1, Ordering::Relaxed);
    Arc::from([Arc::<str>::from(format!("\u{0}anon{n}"))])
}

/// A style rule.
#[derive(Debug, Clone)]
pub struct StyleRule {
    /// The selectors (nesting already resolved).
    pub selectors: Arc<[Selector]>,
    /// The declarations.
    pub block: Arc<DeclarationBlock>,
    /// Nested rules (including nested declarations rules), in order.
    pub children: Vec<CssRule>,
    /// Source position.
    pub location: SourceLocation,
}

/// What an `@import` rule asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportSource {
    /// The URL as written (resolve against [`Stylesheet::base_url`]).
    pub url: Arc<str>,
    /// How it is to be requested.
    pub modifiers: UrlModifiers,
}

/// An `@import` rule.
#[derive(Debug, Clone)]
pub struct ImportRule {
    /// What it imports.
    pub source: ImportSource,
    /// `layer` / `layer(name)`: `Some(name)` (anonymous layers get a unique name).
    pub layer: Option<LayerName>,
    /// Whether the `supports()` condition (if any) holds.
    pub supports: bool,
    /// The media query list.
    pub media: MediaQueryList,
    /// The imported sheet, once the embedder attached it.
    pub stylesheet: Option<Arc<Stylesheet>>,
}

/// The request modifiers of a `url()`.
///
/// <https://drafts.csswg.org/css-values-5/#request-url-modifiers>
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct UrlModifiers {
    /// `cross-origin()`: whether it is `use-credentials` (else `anonymous`).
    pub cross_origin: Option<bool>,
    /// `integrity()`: the metadata.
    pub integrity: Option<Arc<str>>,
    /// `referrer-policy()`, lowercase.
    pub referrer_policy: Option<&'static str>,
}

impl UrlModifiers {
    /// Those of `input`, up to its end; `None` if one is not valid, not
    /// known or there twice.
    fn parse(input: &mut Input<'_>) -> Option<UrlModifiers> {
        const POLICIES: [&str; 8] = [
            "no-referrer",
            "no-referrer-when-downgrade",
            "same-origin",
            "origin",
            "strict-origin",
            "origin-when-cross-origin",
            "strict-origin-when-cross-origin",
            "unsafe-url",
        ];
        let mut out = UrlModifiers::default();
        while let Some(f) = input.function() {
            let mut a = Input::new(&f.arguments);
            let repeated = match f.name.to_ascii_lowercase().as_str() {
                "cross-origin" => {
                    let word = a.ident()?;
                    let credentials = word.eq_ignore_ascii_case("use-credentials");
                    if !credentials && !word.eq_ignore_ascii_case("anonymous") {
                        return None;
                    }
                    out.cross_origin.replace(credentials).is_some()
                }
                "integrity" => out.integrity.replace(a.string()?.into()).is_some(),
                "referrer-policy" => {
                    let word = a.ident()?;
                    let policy = POLICIES.iter().find(|p| p.eq_ignore_ascii_case(word))?;
                    out.referrer_policy.replace(policy).is_some()
                }
                _ => return None,
            };
            if repeated || !a.is_exhausted() {
                return None;
            }
        }
        input.is_exhausted().then_some(out)
    }

    /// Appends them as they are serialized in a `url()`, after its string.
    pub(crate) fn to_css(&self, out: &mut String) {
        if let Some(credentials) = self.cross_origin {
            out.push_str(if credentials {
                " cross-origin(use-credentials)"
            } else {
                " cross-origin(anonymous)"
            });
        }
        if let Some(metadata) = &self.integrity {
            out.push_str(" integrity(");
            rustomium_css_parser::serialize_string(metadata, out);
            out.push(')');
        }
        if let Some(policy) = self.referrer_policy {
            out.push_str(&format!(" referrer-policy({policy})"));
        }
    }
}

/// A source of an `@font-face` rule.
#[derive(Debug, Clone, PartialEq)]
pub enum FontFaceSource {
    /// `url(…) [format(…)] [tech(…)]`
    Url {
        /// The URL as written.
        url: Arc<str>,
        /// The `format()` hint, lowercased.
        format: Option<Arc<str>>,
        /// How it is to be requested.
        modifiers: UrlModifiers,
    },
    /// `local(…)`
    Local(Arc<str>),
}

/// An `@font-face` rule, for the embedder to load.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FontFaceRule {
    /// `font-family`.
    pub family: Option<Arc<str>>,
    /// `src`, in preference order.
    pub sources: Vec<FontFaceSource>,
    /// `unicode-range` (inclusive ranges); empty means all.
    pub unicode_range: Vec<(u32, u32)>,
    /// All descriptors as raw values (name lowercased), for anything else
    /// (`font-weight`, `font-style`, `font-display`, …).
    pub descriptors: Vec<(Arc<str>, Vec<ComponentValue>)>,
}

/// One keyframe of a `@keyframes` rule.
#[derive(Debug, Clone)]
pub struct Keyframe {
    /// Keyframe selectors as offsets in `0.0..=1.0` (`from` = 0, `to` = 1).
    pub offsets: Vec<f32>,
    /// Those in a named range of a view timeline (`entry 25%`).
    pub places: Vec<(crate::scroll_timeline::RangeName, f32)>,
    /// The declarations (`!important` ones are ignored, as specified).
    pub block: Arc<DeclarationBlock>,
}

/// A `@keyframes` rule.
///
/// <https://drafts.csswg.org/css-animations-1/#keyframes>
#[derive(Debug, Clone)]
pub struct KeyframesRule {
    /// The keyframes name.
    pub name: Arc<str>,
    /// The keyframes, in source order.
    pub keyframes: Vec<Keyframe>,
}

impl KeyframesRule {
    /// The declaration blocks of the keyframes at `offset`, in source order
    /// (later blocks win for the same property).
    pub fn blocks_at(&self, offset: f32) -> impl Iterator<Item = &Arc<DeclarationBlock>> {
        self.keyframes
            .iter()
            .filter(move |k| k.offsets.iter().any(|o| (o - offset).abs() < 1e-6))
            .map(|k| &k.block)
    }
}

/// A rule.
#[derive(Debug, Clone)]
pub enum CssRule {
    /// A style rule.
    Style(StyleRule),
    /// `@media`
    Media(MediaQueryList, Vec<CssRule>),
    /// `@container` (evaluated per element at style resolution).
    Container(Arc<crate::container::ContainerCondition>, Vec<CssRule>),
    /// `@supports` (the condition was evaluated at parse time).
    Supports(bool, Vec<CssRule>),
    /// `@layer name { … }` / `@layer { … }`.
    LayerBlock(LayerName, Vec<CssRule>),
    /// `@layer a, b;`
    LayerStatement(Vec<LayerName>),
    /// `@import` (index into [`Stylesheet::imports`]).
    Import(usize),
    /// `@font-face` (index into [`Stylesheet::font_faces`]).
    FontFace(usize),
    /// `@keyframes`.
    Keyframes(Arc<KeyframesRule>),
    /// `@property` (a valid one: invalid rules are dropped).
    Property(Arc<crate::registry::PropertyRegistration>),
    /// `@position-try` (CSS Anchor Positioning 1 §5.1).
    PositionTry(Arc<PositionTryRule>),
    /// `@page` (CSS Paged Media 3; see [`crate::page`]).
    Page(Arc<crate::page::PageRule>),
    /// `@scope` (CSS Cascade 6 §2.5): its rules apply in the scopes it
    /// defines.
    Scope(Arc<ScopeRule>, Vec<CssRule>),
}

/// The prelude of an `@scope` rule.
#[derive(Debug, Clone, PartialEq)]
pub struct ScopeRule {
    /// `(<scope-start>)`: the scoping roots; `None`: the implicit scope
    /// (the owner node's parent element, see [`ScopeRule::owner`]).
    pub start: Option<Arc<[Selector]>>,
    /// `to (<scope-end>)`: the scoping limits (relative to the root).
    pub end: Option<Arc<[Selector]>>,
    /// For the implicit scope: the `<style>` or `<link>` element whose
    /// sheet has the rule (`None`: a sheet without one, whose scope is the
    /// whole document).
    pub owner: Option<rustomium_dom::NodeId>,
}

impl Stylesheet {
    /// Whether the sheet has an `@scope` rule without `<scope-start>`
    /// (whose scope depends on the sheet's owner).
    pub fn has_implicit_scope(&self) -> bool {
        fn any(rules: &[CssRule]) -> bool {
            rules.iter().any(|r| match r {
                CssRule::Scope(s, inner) => s.start.is_none() || any(inner),
                CssRule::Style(r) => any(&r.children),
                CssRule::Media(_, inner)
                | CssRule::Container(_, inner)
                | CssRule::Supports(_, inner)
                | CssRule::LayerBlock(_, inner) => any(inner),
                _ => false,
            })
        }
        any(&self.rules)
    }

    /// Whether the sheet has an anonymous layer (`@layer { … }`, an import
    /// with `layer`): it is another one each time the sheet is parsed.
    pub fn has_anonymous_layer(&self) -> bool {
        fn anonymous(name: &LayerName) -> bool {
            name.iter().any(|part| part.starts_with('\u{0}'))
        }
        fn any(rules: &[CssRule]) -> bool {
            rules.iter().any(|r| match r {
                CssRule::LayerBlock(name, inner) => anonymous(name) || any(inner),
                CssRule::Style(r) => any(&r.children),
                CssRule::Media(_, inner)
                | CssRule::Container(_, inner)
                | CssRule::Supports(_, inner)
                | CssRule::Scope(_, inner) => any(inner),
                _ => false,
            })
        }
        self.imports
            .iter()
            .any(|i| i.layer.as_ref().is_some_and(anonymous))
            || any(&self.rules)
    }

    /// This sheet with anonymous layers of its own, as if it had been
    /// parsed again.
    pub fn with_new_anonymous_layers(&self) -> Stylesheet {
        fn renew(name: &mut LayerName) {
            if name.iter().any(|part| part.starts_with('\u{0}')) {
                *name = anonymous_layer();
            }
        }
        fn all(rules: &mut [CssRule]) {
            for r in rules {
                match r {
                    CssRule::LayerBlock(name, inner) => {
                        renew(name);
                        all(inner);
                    }
                    CssRule::Style(r) => all(&mut r.children),
                    CssRule::Media(_, inner)
                    | CssRule::Container(_, inner)
                    | CssRule::Supports(_, inner)
                    | CssRule::Scope(_, inner) => all(inner),
                    _ => {}
                }
            }
        }
        let mut out = self.clone();
        for import in &mut out.imports {
            if let Some(name) = &mut import.layer {
                renew(name);
            }
        }
        all(&mut out.rules);
        out
    }

    /// This sheet with `owner` as the owner of its implicit scopes.
    pub fn with_scope_owner(&self, owner: rustomium_dom::NodeId) -> Stylesheet {
        fn set(rules: &mut [CssRule], owner: rustomium_dom::NodeId) {
            for r in rules {
                match r {
                    CssRule::Scope(s, inner) => {
                        if s.start.is_none() {
                            Arc::make_mut(s).owner = Some(owner);
                        }
                        set(inner, owner);
                    }
                    CssRule::Style(r) => set(&mut r.children, owner),
                    CssRule::Media(_, inner)
                    | CssRule::Container(_, inner)
                    | CssRule::Supports(_, inner)
                    | CssRule::LayerBlock(_, inner) => set(inner, owner),
                    _ => {}
                }
            }
        }
        let mut out = self.clone();
        set(&mut out.rules, owner);
        out
    }
}

/// Parses an `@scope` prelude: `[(<scope-start>)]? [to (<scope-end>)]?`;
/// `parent` is the selectors the start is relative to.
fn parse_scope_prelude(
    prelude: &[ComponentValue],
    ns: &SelectorContext,
    parent: Option<&Arc<[Selector]>>,
) -> Option<ScopeRule> {
    let mut items = prelude.iter().filter(|v| !v.is_whitespace()).peekable();
    let paren = |v: &ComponentValue| match v {
        ComponentValue::Block(b) if b.kind == rustomium_css_parser::BlockKind::Paren => {
            Some(b.contents.clone())
        }
        _ => None,
    };
    // (No pseudo-elements: roots and limits are elements.)
    let list = |values: &[ComponentValue], parent: Option<Box<[Selector]>>, scoped: bool| {
        let ctx = SelectorContext {
            parent,
            scoped,
            ..ns.clone()
        };
        let l = parse_selector_list(values, &ctx)?;
        if l.iter().any(|s| s.pseudo_element.is_some()) {
            return None;
        }
        Some(Arc::<[Selector]>::from(l))
    };
    let mut start = None;
    if let Some(v) = items.peek()
        && let Some(values) = paren(v)
    {
        items.next();
        start = Some(list(
            &values,
            parent.map(|p| p.iter().cloned().collect()),
            parent.is_some_and(|p| is_scope_parent(p)),
        )?);
    }
    let mut end = None;
    if let Some(v) = items.next() {
        if !v.is_ident("to") {
            return None;
        }
        let values = paren(items.next()?)?;
        end = Some(list(
            &values,
            Some(Box::new([crate::selectors::scope_parent_selector()])),
            true,
        )?);
    }
    if items.next().is_some() {
        return None;
    }
    Some(ScopeRule {
        start,
        end,
        owner: None,
    })
}

/// Whether `p` is an `@scope` rule's [`crate::selectors::scope_parent_selector`].
fn is_scope_parent(p: &[Selector]) -> bool {
    p.len() == 1 && p[0] == crate::selectors::scope_parent_selector()
}

/// A `@position-try` rule: the declarations of a position option.
#[derive(Debug, Clone, PartialEq)]
pub struct PositionTryRule {
    /// The `<dashed-ident>` name.
    pub name: Arc<str>,
    /// The accepted declarations (insets, margins, sizes, self-alignment,
    /// `position-anchor`, `position-area`; no `!important`).
    pub block: Arc<DeclarationBlock>,
}

/// Whether `@position-try` accepts the property `name` (CSS Anchor
/// Positioning 1 §5.1).
pub fn position_try_accepts(name: &str) -> bool {
    use crate::properties::{LonghandId as L, ShorthandId as S};
    let n = name.to_ascii_lowercase();
    if let Some(l) = L::from_name(&n) {
        return matches!(
            l,
            L::Top
                | L::Right
                | L::Bottom
                | L::Left
                | L::InsetBlockStart
                | L::InsetBlockEnd
                | L::InsetInlineStart
                | L::InsetInlineEnd
                | L::MarginTop
                | L::MarginRight
                | L::MarginBottom
                | L::MarginLeft
                | L::MarginBlockStart
                | L::MarginBlockEnd
                | L::MarginInlineStart
                | L::MarginInlineEnd
                | L::Width
                | L::Height
                | L::MinWidth
                | L::MinHeight
                | L::MaxWidth
                | L::MaxHeight
                | L::InlineSize
                | L::BlockSize
                | L::MinInlineSize
                | L::MinBlockSize
                | L::MaxInlineSize
                | L::MaxBlockSize
                | L::AlignSelf
                | L::JustifySelf
                | L::PositionAnchor
                | L::PositionArea
        );
    }
    matches!(
        S::from_name(&n),
        Some(
            S::Inset
                | S::InsetBlock
                | S::InsetInline
                | S::Margin
                | S::MarginBlock
                | S::MarginInline
                | S::PlaceSelf
        )
    )
}

/// Parses `@position-try <dashed-ident> { … }`.
pub fn parse_position_try_rule(
    prelude: &[ComponentValue],
    block: Vec<ComponentValue>,
) -> Option<PositionTryRule> {
    let mut input = Input::new(prelude);
    let name = input.next()?.ident()?;
    if !name.starts_with("--") || name.len() < 3 || !input.is_exhausted() {
        return None;
    }
    let mut decls = DeclarationBlock::default();
    for item in parse_block_contents_from(block) {
        if let BlockItem::Declaration(d) = item
            && !d.important
            && position_try_accepts(&d.name)
        {
            decls.push_parsed(&d.name, &d.value, false);
        }
    }
    Some(PositionTryRule {
        name: Arc::from(name),
        block: Arc::new(decls),
    })
}

/// A parsed stylesheet.
#[derive(Debug, Clone)]
pub struct Stylesheet {
    /// Top-level rules in order.
    pub rules: Vec<CssRule>,
    /// The origin.
    pub origin: Origin,
    /// The base URL for relative URLs in this sheet.
    pub base_url: Option<Arc<str>>,
    /// `@import` rules in order.
    pub imports: Vec<ImportRule>,
    /// `@font-face` rules in order.
    pub font_faces: Vec<FontFaceRule>,
    /// Number of parse errors (invalid rules and declarations).
    pub error_count: usize,
}

struct ParseState {
    ns: SelectorContext,
    imports: Vec<ImportRule>,
    font_faces: Vec<FontFaceRule>,
    errors: usize,
}

impl Stylesheet {
    /// Parses a stylesheet.
    pub fn parse(text: &str, origin: Origin, base_url: Option<&str>) -> Stylesheet {
        let parsed = parse_stylesheet(text);
        let mut state = ParseState {
            ns: SelectorContext::default(),
            imports: Vec::new(),
            font_faces: Vec::new(),
            errors: parsed.errors.len(),
        };
        let mut rules = Vec::new();
        // `@import`/`@namespace` are only valid before other rules.
        let mut allow_import = true;
        let mut allow_namespace = true;
        for rule in parsed.output {
            let Ok(rule) = rule else { continue };
            match &rule {
                Rule::At(at) => {
                    let name = at.name.to_ascii_lowercase();
                    match name.as_str() {
                        "charset" => continue,
                        "import" => {
                            if allow_import {
                                if let Some(i) = parse_import(at) {
                                    state.imports.push(i);
                                    rules.push(CssRule::Import(state.imports.len() - 1));
                                } else {
                                    state.errors += 1;
                                }
                            }
                            continue;
                        }
                        "namespace" => {
                            if allow_namespace {
                                parse_namespace(at, &mut state.ns);
                            }
                            allow_import = false;
                            continue;
                        }
                        "layer" if at.block.is_none() => {}
                        _ => {
                            allow_import = false;
                            allow_namespace = false;
                        }
                    }
                }
                Rule::Qualified(_) => {
                    allow_import = false;
                    allow_namespace = false;
                }
            }
            convert_rule(rule, &mut state, None, &mut rules);
        }
        if let Some(base) = base_url.and_then(|b| rustomium_url::Url::parse(b).ok()) {
            resolve_rule_urls(&mut rules, &base, 0);
        }
        Stylesheet {
            rules,
            origin,
            base_url: base_url.map(Arc::from),
            imports: state.imports,
            font_faces: state.font_faces,
            error_count: state.errors,
        }
    }

    /// Attaches a fetched `@import` target (index into [`Stylesheet::imports`]).
    pub fn set_import(&mut self, index: usize, sheet: Arc<Stylesheet>) {
        if let Some(i) = self.imports.get_mut(index) {
            i.stylesheet = Some(sheet);
        }
    }
}

/// Resolves `url()`s in declarations (backgrounds, masks, …) against the
/// sheet's base URL (CSS Values 4 §4.5).
fn resolve_rule_urls(rules: &mut [CssRule], base: &rustomium_url::Url, depth: u32) {
    if depth > 64 {
        return;
    }
    for rule in rules {
        match rule {
            CssRule::Style(r) => {
                if crate::background::has_urls(&r.block) {
                    crate::background::resolve_urls(Arc::make_mut(&mut r.block), base);
                }
                resolve_rule_urls(&mut r.children, base, depth + 1);
            }
            CssRule::Media(_, children)
            | CssRule::Container(_, children)
            | CssRule::Supports(_, children)
            | CssRule::Scope(_, children)
            | CssRule::LayerBlock(_, children) => resolve_rule_urls(children, base, depth + 1),
            _ => {}
        }
    }
}

fn parse_namespace(at: &AtRule, ctx: &mut SelectorContext) {
    let mut input = Input::new(&at.prelude);
    let prefix = input.ident().map(Box::<str>::from);
    let url: Option<String> = match input.next() {
        Some(ComponentValue::Token(Token::String(s) | Token::Url(s), _)) => Some(s.to_string()),
        Some(ComponentValue::Function(f)) if f.name.eq_ignore_ascii_case("url") => {
            Input::new(&f.arguments).string().map(str::to_owned)
        }
        _ => None,
    };
    let Some(url) = url else { return };
    if !input.is_exhausted() {
        return;
    }
    let ns = Namespace::from_url(&url);
    match prefix {
        Some(p) => {
            ctx.namespaces.insert(p, ns);
        }
        None => ctx.default_namespace = Some(ns),
    }
}

pub(crate) fn url_of(v: &ComponentValue) -> Option<Arc<str>> {
    match v {
        ComponentValue::Token(Token::String(s) | Token::Url(s), _) => Some(Arc::from(&**s)),
        ComponentValue::Function(f) if f.name.eq_ignore_ascii_case("url") => {
            Input::new(&f.arguments).string().map(Arc::from)
        }
        _ => None,
    }
}

/// The URL of a `url()` with its request modifiers; `None` if they are not
/// valid.
pub(crate) fn modified_url_of(v: &ComponentValue) -> Option<(Arc<str>, UrlModifiers)> {
    let url = url_of(v)?;
    let modifiers = match v {
        ComponentValue::Function(f) => {
            let mut input = Input::new(&f.arguments);
            input.string()?;
            UrlModifiers::parse(&mut input)?
        }
        _ => UrlModifiers::default(),
    };
    Some((url, modifiers))
}

fn parse_layer_name(values: &[ComponentValue]) -> Option<LayerName> {
    // `a.b.c`: idents separated by `.` delims (no whitespace).
    let mut parts: Vec<Arc<str>> = Vec::new();
    let mut input = Input::new(values);
    input.skip_ws();
    loop {
        let id = match input.next_raw()? {
            ComponentValue::Token(Token::Ident(s), _) => s,
            _ => return None,
        };
        let lower = id.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "initial" | "inherit" | "unset" | "revert" | "revert-layer"
        ) {
            return None;
        }
        parts.push(Arc::from(&**id));
        match input.peek_raw() {
            Some(v) if v.is_delim('.') => {
                input.next_raw();
            }
            _ => break,
        }
    }
    input.is_exhausted().then(|| parts.into())
}

fn parse_import(at: &AtRule) -> Option<ImportRule> {
    if at.block.is_some() {
        return None;
    }
    let mut input = Input::new(&at.prelude);
    let (url, modifiers) = modified_url_of(input.next()?)?;
    let mut layer = None;
    if let Some(v) = input.peek() {
        if v.is_ident("layer") {
            input.next();
            layer = Some(anonymous_layer());
        } else if let Some(f) = v.function()
            && f.name.eq_ignore_ascii_case("layer")
        {
            input.next();
            layer = Some(parse_layer_name(&f.arguments)?);
        }
    }
    let mut supports = true;
    if let Some(f) = input.peek().and_then(ComponentValue::function)
        && f.name.eq_ignore_ascii_case("supports")
    {
        input.next();
        let mut inner = Input::new(&f.arguments);
        supports = match inner.try_parse(|i| {
            let r = parse_supports_condition(i)?;
            i.is_exhausted().then_some(r)
        }) {
            Some(r) => r,
            // A bare declaration is allowed: `supports(display: grid)`.
            None => supports_declaration(&f.arguments).unwrap_or(false),
        };
    }
    let media = MediaQueryList::parse(input.rest());
    Some(ImportRule {
        source: ImportSource { url, modifiers },
        layer,
        supports,
        media,
        stylesheet: None,
    })
}

/// The sources of the value of a `src` descriptor, without those that are
/// not valid.
pub fn font_sources(values: &[ComponentValue]) -> Vec<FontFaceSource> {
    let mut out = Vec::new();
    for part in split_commas(values) {
        let mut input = Input::new(part);
        let Some(first) = input.next() else { continue };
        if let Some((url, modifiers)) = modified_url_of(first) {
            let mut format = None;
            while let Some(f) = input.function() {
                if f.name.eq_ignore_ascii_case("format") {
                    let mut a = Input::new(&f.arguments);
                    format = a
                        .string()
                        .map(str::to_owned)
                        .or_else(|| a.ident().map(str::to_owned))
                        .map(|s| Arc::from(s.to_ascii_lowercase()));
                }
            }
            out.push(FontFaceSource::Url {
                url,
                format,
                modifiers,
            });
        } else if let Some(f) = first.function()
            && f.name.eq_ignore_ascii_case("local")
        {
            let mut a = Input::new(&f.arguments);
            let name = a.string().map(str::to_owned).or_else(|| {
                let mut words = Vec::new();
                while let Some(w) = a.ident() {
                    words.push(w.to_owned());
                }
                (!words.is_empty()).then(|| words.join(" "))
            });
            if let Some(n) = name {
                out.push(FontFaceSource::Local(n.into()));
            }
        }
    }
    out
}

fn parse_font_face(block: Vec<ComponentValue>) -> FontFaceRule {
    let mut rule = FontFaceRule::default();
    for item in parse_block_contents_from(block) {
        let BlockItem::Declaration(d) = item else {
            continue;
        };
        let name: Arc<str> = d.name.to_ascii_lowercase().into();
        match &*name {
            "font-family" => {
                let mut input = Input::new(&d.value);
                if let Some(s) = input.string() {
                    rule.family = Some(s.into());
                } else {
                    let mut words = Vec::new();
                    while let Some(w) = input.ident() {
                        words.push(w);
                    }
                    if !words.is_empty() {
                        rule.family = Some(words.join(" ").into());
                    }
                }
            }
            "src" => {
                rule.sources.extend(font_sources(&d.value));
            }
            "unicode-range" => {
                // Re-tokenize: `U+0025-00FF` needs the original text.
                let text = rustomium_css_parser::serialize_component_values(&d.value);
                let values = rustomium_css_parser::parse_component_values(&text).output;
                for part in split_commas(&values) {
                    if let Some(r) = parse_urange(part) {
                        rule.unicode_range.push(r);
                    }
                }
            }
            _ => {}
        }
        rule.descriptors.push((name, d.value));
    }
    rule
}

/// Parses a `@keyframes` rule (prelude: `<keyframes-name>`).
fn parse_keyframes(
    prelude: &[ComponentValue],
    block: Vec<ComponentValue>,
) -> Option<KeyframesRule> {
    let mut input = Input::new(prelude);
    let name: Arc<str> = match input.next()? {
        ComponentValue::Token(Token::Ident(id), _) => {
            let lower = id.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "none" | "initial" | "inherit" | "unset" | "revert" | "revert-layer" | "default"
            ) {
                return None;
            }
            Arc::from(&**id)
        }
        ComponentValue::Token(Token::String(s), _) => Arc::from(&**s),
        _ => return None,
    };
    if !input.is_exhausted() {
        return None;
    }
    let mut keyframes = Vec::new();
    for rule in parse_rule_list_from(block).into_iter().flatten() {
        let Rule::Qualified(q) = rule else { continue };
        let (mut offsets, mut places) = (Vec::new(), Vec::new());
        let mut valid = true;
        for part in split_commas(&q.prelude) {
            let mut i = Input::new(part);
            if let Some(p) = i.try_parse(crate::scroll_timeline::parse_keyframe_place) {
                valid &= i.is_exhausted();
                places.push(p);
                continue;
            }
            let o = match i.next() {
                Some(v) if v.is_ident("from") => Some(0.0),
                Some(v) if v.is_ident("to") => Some(1.0),
                Some(ComponentValue::Token(Token::Percentage(n), _)) => {
                    let p = n.f32() / 100.0;
                    (0.0..=1.0).contains(&p).then_some(p)
                }
                _ => None,
            };
            match o {
                Some(o) if i.is_exhausted() => offsets.push(o),
                _ => valid = false,
            }
        }
        if !valid || (offsets.is_empty() && places.is_empty()) {
            continue;
        }
        let mut decls = DeclarationBlock::default();
        for item in parse_block_contents_from(q.block) {
            if let BlockItem::Declaration(d) = item
                && !d.important
            {
                decls.push_parsed(&d.name, &d.value, false);
            }
        }
        keyframes.push(Keyframe {
            offsets,
            places,
            block: Arc::new(decls),
        });
    }
    Some(KeyframesRule { name, keyframes })
}

/// `@supports` condition evaluation.
///
/// <https://www.w3.org/TR/css-conditional-3/#at-supports>
pub fn parse_supports_condition(input: &mut Input<'_>) -> Option<bool> {
    if input.expect_ident("not") {
        return Some(!supports_in_parens(input)?);
    }
    let first = supports_in_parens(input)?;
    let mut result = first;
    let mut op: Option<bool> = None; // Some(true) = and, Some(false) = or
    loop {
        let is_and = if input.expect_ident("and") {
            true
        } else if input.expect_ident("or") {
            false
        } else {
            break;
        };
        if op.is_some_and(|o| o != is_and) {
            return None;
        }
        op = Some(is_and);
        let next = supports_in_parens(input)?;
        result = if is_and {
            result && next
        } else {
            result || next
        };
    }
    Some(result)
}

fn supports_declaration(values: &[ComponentValue]) -> Option<bool> {
    let mut input = Input::new(values);
    let name = input.ident()?;
    if !matches!(input.next()?.token()?, Token::Colon) {
        return None;
    }
    let mut value: &[ComponentValue] = trim_whitespace(input.rest());
    // A declaration may end in `!important` (`!` and `important` may be
    // separated by whitespace).
    if let [rest @ .., last] = value
        && last.is_ident("important")
    {
        let rest = trim_whitespace(rest);
        if let [rest @ .., bang] = rest
            && bang.is_delim('!')
        {
            value = trim_whitespace(rest);
        }
    }
    Some(is_declaration_value(value) && is_supported_declaration(name, value))
}

/// `values` without leading and trailing whitespace.
fn trim_whitespace(mut values: &[ComponentValue]) -> &[ComponentValue] {
    while let [first, rest @ ..] = values
        && first.is_whitespace()
    {
        values = rest;
    }
    while let [rest @ .., last] = values
        && last.is_whitespace()
    {
        values = rest;
    }
    values
}

/// Whether `values` match `<declaration-value>?`: no bad strings or URLs,
/// no unmatched closing brackets, and no top-level `;` or `!`
/// (css-syntax-3 §8.2).
pub(crate) fn is_declaration_value(values: &[ComponentValue]) -> bool {
    fn ok(values: &[ComponentValue], top: bool) -> bool {
        values.iter().all(|v| match v {
            ComponentValue::Token(t, _) => match t {
                Token::BadString
                | Token::BadUrl
                | Token::CloseParen
                | Token::CloseSquare
                | Token::CloseCurly => false,
                Token::Semicolon | Token::Delim('!') => !top,
                _ => true,
            },
            ComponentValue::Function(f) => ok(&f.arguments, false),
            ComponentValue::Block(b) => ok(&b.contents, false),
        })
    }
    ok(values, true)
}

/// `CSS.supports(property, value)`: whether `property` (not trimmed;
/// ASCII case-insensitive except custom properties) is a supported
/// property and `value` parses as a value of it. `!important` is not part
/// of any property's grammar, so a value with it is rejected.
///
/// <https://drafts.csswg.org/css-conditional-3/#dom-css-supports>
pub fn supports_property_value(property: &str, value: &str) -> bool {
    if !is_supported_property(property) {
        return false;
    }
    let values = parse_component_values(value).output;
    let values = trim_whitespace(&values);
    if !is_declaration_value(values) {
        return false;
    }
    is_supported_declaration(property, values)
}

/// [`supports_property_value`] for a declaration a script is adding to a
/// `style` attribute (`el.style.transform = …`). `property` is lowercase
/// (custom properties as written).
pub fn supports_inline_declaration(property: &str, value: &str, important: bool) -> bool {
    parse_inline_declaration(property, value, important).is_some()
}

/// [`supports_inline_declaration`] with what the declaration parses to
/// (`None`: invalid): the declarations parsing `property: value` (with
/// ` !important` if `important`) in a `style` attribute gives, which
/// [`crate::inline_style::InlineStyle`] keeps.
pub fn parse_inline_declaration(
    property: &str,
    value: &str,
    important: bool,
) -> Option<Arc<[crate::properties::Declaration]>> {
    // (Common values without the tokenizer: see `crate::fast_value`.)
    if let Some(d) = crate::fast_value::parse(property, value, important) {
        return Some(d);
    }
    parse_inline_declaration_general(property, value, important)
}

/// [`parse_inline_declaration`] without its fast path.
pub(crate) fn parse_inline_declaration_general(
    property: &str,
    value: &str,
    important: bool,
) -> Option<Arc<[crate::properties::Declaration]>> {
    if !is_supported_property(property) {
        return None;
    }
    let values = parse_component_values(value).output;
    let values = trim_whitespace(&values);
    if !is_declaration_value(values) {
        return None;
    }
    let decls = crate::properties::parse_property_declaration(property, values);
    if decls.is_empty() {
        return None;
    }
    if property.starts_with("--") {
        // (A custom property's value is kept as written in the
        // attribute's text: parsed from there.)
        return Some(crate::inline_style::parse_chunk(
            &crate::inline_style::chunk(property, value, important),
        ));
    }
    Some(
        decls
            .into_iter()
            .map(|decl| crate::properties::Declaration { decl, important })
            .collect(),
    )
}

/// `CSS.supports(conditionText)`: `conditionText` as a
/// `<supports-condition>`, or else, wrapped in parentheses, as a
/// declaration (`CSS.supports("color: red")`).
///
/// <https://drafts.csswg.org/css-conditional-3/#dom-css-supports-conditiontext>
pub fn supports_condition_text(text: &str) -> bool {
    let values = parse_component_values(text).output;
    let mut input = Input::new(&values);
    if let Some(r) = input.try_parse(|i| {
        let r = parse_supports_condition(i)?;
        i.is_exhausted().then_some(r)
    }) {
        return r;
    }
    supports_declaration(&values).unwrap_or(false)
}

/// The `font-format()` keywords whose fonts can be loaded.
fn supported_font_format(name: &str) -> bool {
    ["collection", "opentype", "truetype", "woff", "woff2"]
        .iter()
        .any(|f| name.eq_ignore_ascii_case(f))
}

/// The `font-tech()` keywords the text engine supports: OpenType layout
/// features and variable fonts (no colour font formats, palettes or
/// incremental loading).
fn supported_font_tech(name: &str) -> bool {
    ["features-opentype", "variations"]
        .iter()
        .any(|f| name.eq_ignore_ascii_case(f))
}

/// The at-rules the stylesheet parser implements (`at-rule()`).
fn supported_at_rule(name: &str) -> bool {
    [
        "media",
        "container",
        "scope",
        "supports",
        "layer",
        "font-face",
        "keyframes",
        "-webkit-keyframes",
        "import",
        "namespace",
        "property",
    ]
    .iter()
    .any(|r| name.eq_ignore_ascii_case(r))
}

/// The single identifier argument of a function, if that is all it has.
fn single_ident(args: &[ComponentValue]) -> Option<&str> {
    match trim_whitespace(args) {
        [v] => v.ident(),
        _ => None,
    }
}

fn supports_in_parens(input: &mut Input<'_>) -> Option<bool> {
    match input.next()? {
        ComponentValue::Block(b) if b.kind == BlockKind::Paren => {
            let mut inner = Input::new(&b.contents);
            if let Some(r) = inner.try_parse(|i| {
                let r = parse_supports_condition(i)?;
                i.is_exhausted().then_some(r)
            }) {
                return Some(r);
            }
            // A declaration, or `<general-enclosed>` (false).
            Some(supports_declaration(&b.contents).unwrap_or(false))
        }
        ComponentValue::Function(f) => {
            let name = f.name.to_ascii_lowercase();
            Some(match name.as_str() {
                "selector" => {
                    parse_selector_list(&f.arguments, &SelectorContext::default())
                        .is_some_and(|l| l.len() == 1)
                        && !crate::selectors::uses_unknown_webkit_pseudo_element(&f.arguments)
                }
                "font-format" => single_ident(&f.arguments).is_some_and(supported_font_format),
                "font-tech" => single_ident(&f.arguments).is_some_and(supported_font_tech),
                "at-rule" => match trim_whitespace(&f.arguments) {
                    [ComponentValue::Token(Token::AtKeyword(name), _)] => supported_at_rule(name),
                    _ => false,
                },
                _ => false,
            })
        }
        _ => None,
    }
}

/// Converts a syntax rule to a [`CssRule`]. `parent` is the enclosing
/// style rule's selectors when nested.
fn convert_rule(
    rule: Rule,
    state: &mut ParseState,
    parent: Option<&Arc<[Selector]>>,
    out: &mut Vec<CssRule>,
) {
    match rule {
        Rule::Qualified(q) => convert_style_rule(q, state, parent, out),
        Rule::At(at) => convert_at_rule(at, state, parent, out),
    }
}

fn convert_style_rule(
    q: QualifiedRule,
    state: &mut ParseState,
    parent: Option<&Arc<[Selector]>>,
    out: &mut Vec<CssRule>,
) {
    let ctx = SelectorContext {
        parent: parent.map(|p| p.iter().cloned().collect()),
        scoped: parent.is_some_and(|p| is_scope_parent(p)),
        ..state.ns.clone()
    };
    let Some(selectors) = parse_selector_list(&q.prelude, &ctx) else {
        state.errors += 1;
        return;
    };
    let selectors: Arc<[Selector]> = selectors.into();
    let (block, children) = convert_block(q.block, state, &selectors, q.location);
    out.push(CssRule::Style(StyleRule {
        selectors,
        block: Arc::new(block),
        children,
        location: q.location,
    }));
}

/// Parses a style rule's block: its own declarations, nested rules, and
/// nested declarations rules for declarations that follow nested rules.
fn convert_block(
    block: Vec<ComponentValue>,
    state: &mut ParseState,
    selectors: &Arc<[Selector]>,
    location: SourceLocation,
) -> (DeclarationBlock, Vec<CssRule>) {
    let mut own = DeclarationBlock::default();
    let mut children = Vec::new();
    let mut current: Option<DeclarationBlock> = None;
    let flush = |current: &mut Option<DeclarationBlock>, children: &mut Vec<CssRule>| {
        if let Some(b) = current.take()
            && !b.is_empty()
        {
            children.push(CssRule::Style(StyleRule {
                selectors: selectors.clone(),
                block: Arc::new(b),
                children: Vec::new(),
                location,
            }));
        }
    };
    let mut seen_rule = false;
    for item in parse_block_contents_from(block) {
        match item {
            BlockItem::Declaration(d) => {
                let target = if seen_rule {
                    current.get_or_insert_with(DeclarationBlock::default)
                } else {
                    &mut own
                };
                if !target.push_parsed(&d.name, &d.value, d.important) {
                    state.errors += 1;
                }
            }
            BlockItem::Rule(r) => {
                flush(&mut current, &mut children);
                seen_rule = true;
                convert_rule(r, state, Some(selectors), &mut children);
            }
            BlockItem::Error(_) => state.errors += 1,
        }
    }
    flush(&mut current, &mut children);
    (own, children)
}

/// Parses the contents of a conditional/layer block rule.
fn convert_group_body(
    block: Vec<ComponentValue>,
    state: &mut ParseState,
    parent: Option<&Arc<[Selector]>>,
) -> Vec<CssRule> {
    let mut out = Vec::new();
    match parent {
        None => {
            for r in parse_rule_list_from(block).into_iter().flatten() {
                if let Rule::At(at) = &r
                    && matches!(
                        at.name.to_ascii_lowercase().as_str(),
                        "import" | "namespace" | "charset"
                    )
                {
                    continue;
                }
                convert_rule(r, state, None, &mut out);
            }
        }
        Some(selectors) => {
            // Nested group rule: declarations apply to the parent selector.
            let (own, children) = convert_block(block, state, selectors, SourceLocation::default());
            if !own.is_empty() {
                out.push(CssRule::Style(StyleRule {
                    selectors: selectors.clone(),
                    block: Arc::new(own),
                    children: Vec::new(),
                    location: SourceLocation::default(),
                }));
            }
            out.extend(children);
        }
    }
    out
}

fn convert_at_rule(
    at: AtRule,
    state: &mut ParseState,
    parent: Option<&Arc<[Selector]>>,
    out: &mut Vec<CssRule>,
) {
    let name = at.name.to_ascii_lowercase();
    match name.as_str() {
        "media" => {
            let Some(block) = at.block else { return };
            let mq = MediaQueryList::parse(&at.prelude);
            let rules = convert_group_body(block, state, parent);
            out.push(CssRule::Media(mq, rules));
        }
        "container" => {
            let Some(block) = at.block else { return };
            let Some(cond) = crate::container::parse_container_prelude(&at.prelude) else {
                state.errors += 1;
                return;
            };
            let rules = convert_group_body(block, state, parent);
            out.push(CssRule::Container(Arc::new(cond), rules));
        }
        "scope" => {
            let Some(block) = at.block else { return };
            let Some(scope) = parse_scope_prelude(&at.prelude, &state.ns, parent) else {
                state.errors += 1;
                return;
            };
            let root: Arc<[Selector]> = Arc::new([crate::selectors::scope_parent_selector()]);
            let rules = convert_group_body(block, state, Some(&root));
            out.push(CssRule::Scope(Arc::new(scope), rules));
        }
        "supports" => {
            let Some(block) = at.block else { return };
            let mut input = Input::new(&at.prelude);
            let Some(cond) = input.try_parse(|i| {
                let r = parse_supports_condition(i)?;
                i.is_exhausted().then_some(r)
            }) else {
                state.errors += 1;
                return;
            };
            let rules = convert_group_body(block, state, parent);
            out.push(CssRule::Supports(cond, rules));
        }
        "layer" => match at.block {
            Some(block) => {
                let layer = if at.prelude.iter().all(ComponentValue::is_whitespace) {
                    anonymous_layer()
                } else {
                    match parse_layer_name(&at.prelude) {
                        Some(n) => n,
                        None => {
                            state.errors += 1;
                            return;
                        }
                    }
                };
                let rules = convert_group_body(block, state, parent);
                out.push(CssRule::LayerBlock(layer, rules));
            }
            None => {
                let mut names = Vec::new();
                for part in split_commas(&at.prelude) {
                    match parse_layer_name(part) {
                        Some(n) => names.push(n),
                        None => {
                            state.errors += 1;
                            return;
                        }
                    }
                }
                if !names.is_empty() {
                    out.push(CssRule::LayerStatement(names));
                }
            }
        },
        "font-face" if parent.is_none() => {
            let Some(block) = at.block else { return };
            state.font_faces.push(parse_font_face(block));
            out.push(CssRule::FontFace(state.font_faces.len() - 1));
        }
        "keyframes" | "-webkit-keyframes" | "-moz-keyframes" | "-o-keyframes"
            if parent.is_none() =>
        {
            let Some(block) = at.block else { return };
            match parse_keyframes(&at.prelude, block) {
                Some(k) => out.push(CssRule::Keyframes(Arc::new(k))),
                None => state.errors += 1,
            }
        }
        "position-try" if parent.is_none() => {
            let Some(block) = at.block else {
                state.errors += 1;
                return;
            };
            match parse_position_try_rule(&at.prelude, block) {
                Some(r) => out.push(CssRule::PositionTry(Arc::new(r))),
                None => state.errors += 1,
            }
        }
        "property" if parent.is_none() => {
            let Some(block) = at.block else {
                state.errors += 1;
                return;
            };
            match crate::registry::parse_property_rule(&at.prelude, block) {
                Some(r) => out.push(CssRule::Property(Arc::new(r))),
                None => state.errors += 1,
            }
        }
        "page" if parent.is_none() => {
            let Some(block) = at.block else {
                state.errors += 1;
                return;
            };
            match crate::page::parse_page_selectors(&at.prelude) {
                Some(selectors) => out.push(CssRule::Page(Arc::new(crate::page::parse_page_rule(
                    selectors, block,
                )))),
                None => state.errors += 1,
            }
        }
        // Ignored at-rules (valid, but not implemented).
        _ => {}
    }
}
