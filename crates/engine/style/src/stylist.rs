//! The [`Stylist`]: collects stylesheets and resolves styles for a document.
//!
//! Resolution builds per-pseudo-element rule maps hashed by the rightmost
//! compound's ID, class or tag (falling back to a universal list), walks
//! the element tree once in document order with an ancestor Bloom filter
//! and runs the cascade for each element. Identical results are shared:
//! elements with the same parent style, the same matched declaration
//! blocks and the same custom properties reuse one `Arc<ComputedValues>`.
//!
//! **Incremental restyle (ENG-022).** [`Stylist::resolve`] restyles the whole
//! document. The intended hook is [`Stylist::restyle`]: given the previous
//! result and the set of dirty elements, it will recompute only those
//! subtrees (and siblings affected by sibling combinators/`:has()`); for
//! now it performs a full resolve.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use rustomium_dom::{DocumentMode, Dom, ElementData, Namespace, NodeData, NodeId};

use crate::cascade::{ApplicableBlock, CascadeKey, ComputeInputs, CustomProperties, compute};
use crate::computed::{ComputedValues, Content, Device, Display, ElementStyles, StyleLookup};
use crate::matching::{
    AncestorFilter, ElementStateProvider, MatchingContext, NoElementState, ancestor_hashes,
};
use crate::media::{MediaContext, MediaQueryList};
use crate::properties::DeclarationBlock;
use crate::selectors::{Component, PseudoElement, Selector};
use crate::stylesheet::{CssRule, FontFaceRule, ImportRule, LayerName, Origin, Stylesheet};

/// The HTML Standard's rendering defaults (`resources/css/ua.css`).
pub const UA_STYLESHEET: &str = include_str!("../../../../resources/css/ua.css");
/// Quirks-mode additions (`resources/css/quirks.css`).
pub const QUIRKS_STYLESHEET: &str = include_str!("../../../../resources/css/quirks.css");

/// Resolved styles of a document.
#[derive(Debug, Default)]
pub struct ComputedStyles {
    styles: Vec<Option<(u32, ElementStyles)>>,
    root: Option<NodeId>,
    /// Number of distinct `ComputedValues` allocated for primary styles.
    pub distinct_styles: usize,
    /// Number of styled elements.
    pub styled_elements: usize,
}

impl ComputedStyles {
    fn insert(&mut self, id: NodeId, styles: ElementStyles) {
        let i = id.index() as usize;
        if self.styles.len() <= i {
            self.styles.resize_with(i + 1, || None);
        }
        self.styles[i] = Some((id.generation(), styles));
        self.styled_elements += 1;
    }

    /// The root element's styles.
    pub fn root_styles(&self) -> Option<&ElementStyles> {
        self.root.and_then(|r| self.element_styles(r))
    }
}

impl StyleLookup for ComputedStyles {
    fn element_styles(&self, element: NodeId) -> Option<&ElementStyles> {
        match self.styles.get(element.index() as usize)? {
            Some((generation, s)) if *generation == element.generation() => Some(s),
            _ => None,
        }
    }
}

/// An author stylesheet from a `<link>` element, set by the embedder.
#[derive(Debug, Clone)]
struct ExternalSheet {
    owner: NodeId,
    sheet: Arc<Stylesheet>,
}

/// Collects stylesheets and resolves styles.
#[derive(Debug)]
pub struct Stylist {
    ua: Arc<Stylesheet>,
    quirks: Arc<Stylesheet>,
    user: Vec<Arc<Stylesheet>>,
    external: Vec<ExternalSheet>,
    /// Parsed `<style>` contents by text hash.
    style_cache: HashMap<u64, Arc<Stylesheet>>,
    /// Parsed `style` attributes by text.
    attr_cache: HashMap<String, Arc<DeclarationBlock>>,
    /// Presentational hint blocks by key.
    hint_cache: HashMap<String, Arc<DeclarationBlock>>,
}

impl Default for Stylist {
    fn default() -> Self {
        Self::new()
    }
}

/// One rule in a [`RuleMap`].
#[derive(Debug)]
struct RuleEntry {
    selectors: Arc<[Selector]>,
    index: usize,
    hashes: Vec<u32>,
    block: Arc<DeclarationBlock>,
    origin: Origin,
    /// Index into the layer registry of its origin.
    layer: usize,
    order: u32,
}

impl RuleEntry {
    fn selector(&self) -> &Selector {
        &self.selectors[self.index]
    }
}

/// Rules bucketed by the rightmost compound's most specific key.
#[derive(Debug, Default)]
struct RuleMap {
    entries: Vec<RuleEntry>,
    by_id: HashMap<Box<str>, Vec<usize>>,
    by_class: HashMap<Box<str>, Vec<usize>>,
    by_tag: HashMap<Box<str>, Vec<usize>>,
    universal: Vec<usize>,
}

impl RuleMap {
    fn insert(&mut self, entry: RuleEntry, quirks: bool) {
        let fold = |s: &str| -> Box<str> {
            if quirks {
                s.to_ascii_lowercase().into()
            } else {
                s.into()
            }
        };
        let compound = entry.selector().rightmost_compound();
        let idx = self.entries.len();
        let mut key: Option<(u8, Box<str>)> = None;
        for c in compound {
            match c {
                Component::Id(id) => {
                    key = Some((0, fold(id)));
                    break;
                }
                Component::Class(c) if key.as_ref().is_none_or(|k| k.0 > 1) => {
                    key = Some((1, fold(c)));
                }
                Component::LocalName { lower, .. } if key.is_none() => {
                    key = Some((2, lower.clone()));
                }
                _ => {}
            }
        }
        match key {
            Some((0, k)) => self.by_id.entry(k).or_default().push(idx),
            Some((1, k)) => self.by_class.entry(k).or_default().push(idx),
            Some((_, k)) => self.by_tag.entry(k).or_default().push(idx),
            None => self.universal.push(idx),
        }
        self.entries.push(entry);
    }

    /// Candidate rule indices for an element.
    fn candidates(&self, e: &ElementData, quirks: bool, out: &mut Vec<usize>) {
        let fold = |s: &str| -> String {
            if quirks {
                s.to_ascii_lowercase()
            } else {
                s.to_owned()
            }
        };
        if let Some(id) = e.attribute_ns(None, "id")
            && let Some(v) = self.by_id.get(fold(id).as_str())
        {
            out.extend_from_slice(v);
        }
        if let Some(class) = e.attribute_ns(None, "class") {
            let mut seen: Vec<&str> = Vec::new();
            for c in class
                .split([' ', '\t', '\n', '\x0C', '\r'])
                .filter(|c| !c.is_empty())
            {
                if seen.contains(&c) {
                    continue;
                }
                seen.push(c);
                if let Some(v) = self.by_class.get(fold(c).as_str()) {
                    out.extend_from_slice(v);
                }
            }
        }
        let tag = if e.namespace == Some(Namespace::Html) {
            std::borrow::Cow::Borrowed(&*e.local_name)
        } else {
            std::borrow::Cow::Owned(e.local_name.to_ascii_lowercase())
        };
        if let Some(v) = self.by_tag.get(&*tag) {
            out.extend_from_slice(v);
        }
        out.extend_from_slice(&self.universal);
    }
}

/// The layer tree of one origin.
#[derive(Debug, Default)]
struct LayerRegistry {
    /// (name, children in order of first declaration); index 0 is the root (unlayered).
    nodes: Vec<(Arc<str>, Vec<usize>)>,
    ranks: Vec<u32>,
}

impl LayerRegistry {
    fn new() -> Self {
        LayerRegistry {
            nodes: vec![(Arc::from(""), Vec::new())],
            ranks: Vec::new(),
        }
    }

    fn child(&mut self, parent: usize, name: &Arc<str>) -> usize {
        if let Some(&c) = self.nodes[parent]
            .1
            .iter()
            .find(|&&c| self.nodes[c].0 == *name)
        {
            return c;
        }
        self.nodes.push((name.clone(), Vec::new()));
        let id = self.nodes.len() - 1;
        self.nodes[parent].1.push(id);
        id
    }

    fn resolve(&mut self, parent: usize, name: &LayerName) -> usize {
        name.iter().fold(parent, |p, part| self.child(p, part))
    }

    /// Ranks: children before their parent's own rules; later siblings higher.
    fn compute_ranks(&mut self) {
        self.ranks = vec![0; self.nodes.len()];
        let mut next = 0u32;
        let mut stack: Vec<(usize, bool)> = vec![(0, false)];
        while let Some((n, done)) = stack.pop() {
            if done {
                self.ranks[n] = next;
                next += 1;
                continue;
            }
            stack.push((n, true));
            for &c in self.nodes[n].1.iter().rev() {
                stack.push((c, false));
            }
        }
    }
}

/// Rule maps for one resolution (of the document, or of one shadow tree).
#[derive(Debug, Default)]
struct CascadeData {
    primary: RuleMap,
    /// Rules whose subject is the shadow host (`:host`, `:host()`).
    host: RuleMap,
    /// `::slotted()` rules.
    slotted: RuleMap,
    before: RuleMap,
    after: RuleMap,
    marker: RuleMap,
    selection: RuleMap,
    backdrop: RuleMap,
    layers: [LayerRegistry; 3],
    font_faces: Vec<FontFaceRule>,
}

fn origin_index(o: Origin) -> usize {
    match o {
        Origin::UserAgent => 0,
        Origin::User => 1,
        Origin::Author => 2,
    }
}

struct Collector<'a> {
    data: CascadeData,
    media: &'a MediaContext,
    quirks: bool,
    order: u32,
}

impl Collector<'_> {
    fn add_sheet(&mut self, sheet: &Stylesheet, origin: Origin, layer: usize, depth: u32) {
        self.add_rules(&sheet.rules, sheet, origin, layer, depth);
    }

    fn add_rules(
        &mut self,
        rules: &[CssRule],
        sheet: &Stylesheet,
        origin: Origin,
        layer: usize,
        depth: u32,
    ) {
        for rule in rules {
            match rule {
                CssRule::Style(sr) => {
                    self.order += 1;
                    if !sr.block.declarations.is_empty() {
                        for (index, sel) in sr.selectors.iter().enumerate() {
                            let map = match sel.pseudo_element {
                                None if sel.is_slotted() => &mut self.data.slotted,
                                None if sel.targets_host() => &mut self.data.host,
                                None => &mut self.data.primary,
                                Some(PseudoElement::Before) => &mut self.data.before,
                                Some(PseudoElement::After) => &mut self.data.after,
                                Some(PseudoElement::Marker) => &mut self.data.marker,
                                Some(PseudoElement::Selection) => &mut self.data.selection,
                                Some(PseudoElement::Backdrop) => &mut self.data.backdrop,
                                Some(PseudoElement::Unsupported) => continue,
                            };
                            map.insert(
                                RuleEntry {
                                    selectors: sr.selectors.clone(),
                                    index,
                                    hashes: ancestor_hashes(sel),
                                    block: sr.block.clone(),
                                    origin,
                                    layer,
                                    order: self.order,
                                },
                                self.quirks,
                            );
                        }
                    }
                    self.add_rules(&sr.children, sheet, origin, layer, depth);
                }
                CssRule::Media(mq, rules) => {
                    if mq.evaluate(self.media) {
                        self.add_rules(rules, sheet, origin, layer, depth);
                    }
                }
                CssRule::Supports(ok, rules) => {
                    if *ok {
                        self.add_rules(rules, sheet, origin, layer, depth);
                    }
                }
                CssRule::LayerBlock(name, rules) => {
                    let l = self.data.layers[origin_index(origin)].resolve(layer, name);
                    self.add_rules(rules, sheet, origin, l, depth);
                }
                CssRule::LayerStatement(names) => {
                    for n in names {
                        self.data.layers[origin_index(origin)].resolve(layer, n);
                    }
                }
                CssRule::Import(i) => {
                    let Some(import) = sheet.imports.get(*i) else {
                        continue;
                    };
                    self.add_import(import, origin, layer, depth);
                }
                CssRule::FontFace(i) => {
                    if let Some(f) = sheet.font_faces.get(*i) {
                        self.data.font_faces.push(f.clone());
                    }
                }
            }
        }
    }

    fn add_import(&mut self, import: &ImportRule, origin: Origin, layer: usize, depth: u32) {
        if depth > 16 || !import.supports || !import.media.evaluate(self.media) {
            return;
        }
        let layer = match &import.layer {
            Some(name) => self.data.layers[origin_index(origin)].resolve(layer, name),
            None => layer,
        };
        if let Some(sheet) = &import.stylesheet {
            self.add_sheet(sheet, origin, layer, depth + 1);
        }
    }
}

/// Inputs for one style resolution.
#[derive(Debug, Clone, Copy)]
pub struct ResolveOptions<'a> {
    /// Dynamic element state (`:hover`, `:focus`, …).
    pub state: &'a dyn ElementStateProvider,
    /// Whether scripting is enabled (`@media (scripting)`); defaults to
    /// the document's scripting flag.
    pub scripting: Option<bool>,
}

impl Default for ResolveOptions<'_> {
    fn default() -> Self {
        ResolveOptions {
            state: &NoElementState,
            scripting: None,
        }
    }
}

/// A stylesheet in the document, for the embedder (to fetch `@import`s and
/// fonts).
#[derive(Debug, Clone)]
pub struct DocumentStylesheet {
    /// The `<style>` or `<link>` element.
    pub owner: NodeId,
    /// The parsed sheet.
    pub sheet: Arc<Stylesheet>,
}

fn hash_str(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

impl Stylist {
    /// A stylist with the built-in UA stylesheet.
    pub fn new() -> Self {
        Stylist {
            ua: Arc::new(Stylesheet::parse(UA_STYLESHEET, Origin::UserAgent, None)),
            quirks: Arc::new(Stylesheet::parse(
                QUIRKS_STYLESHEET,
                Origin::UserAgent,
                None,
            )),
            user: Vec::new(),
            external: Vec::new(),
            style_cache: HashMap::new(),
            attr_cache: HashMap::new(),
            hint_cache: HashMap::new(),
        }
    }

    /// The UA stylesheet.
    pub fn ua_stylesheet(&self) -> &Arc<Stylesheet> {
        &self.ua
    }

    /// Adds a user stylesheet.
    pub fn add_user_stylesheet(&mut self, text: &str, base_url: Option<&str>) -> Arc<Stylesheet> {
        let sheet = Arc::new(Stylesheet::parse(text, Origin::User, base_url));
        self.user.push(sheet.clone());
        sheet
    }

    /// Sets (or replaces) the stylesheet loaded for a `<link rel=stylesheet>`
    /// element. It takes effect at the position of `owner` in document
    /// order. Returns the parsed sheet (so its `@import`s can be fetched and
    /// attached with [`Stylist::set_external_stylesheet_parsed`]).
    pub fn set_external_stylesheet(
        &mut self,
        owner: NodeId,
        text: &str,
        base_url: Option<&str>,
    ) -> Arc<Stylesheet> {
        let sheet = Arc::new(Stylesheet::parse(text, Origin::Author, base_url));
        self.set_external_stylesheet_parsed(owner, sheet.clone());
        sheet
    }

    /// Like [`Stylist::set_external_stylesheet`], with an already parsed sheet
    /// (e.g. after attaching its imports with [`Stylesheet::set_import`]).
    pub fn set_external_stylesheet_parsed(&mut self, owner: NodeId, sheet: Arc<Stylesheet>) {
        match self.external.iter_mut().find(|e| e.owner == owner) {
            Some(e) => e.sheet = sheet,
            None => self.external.push(ExternalSheet { owner, sheet }),
        }
    }

    /// Removes the stylesheet of a `<link>` element.
    pub fn remove_external_stylesheet(&mut self, owner: NodeId) {
        self.external.retain(|e| e.owner != owner);
    }

    /// Replaces the parsed sheet of a `<style>` element (e.g. after its
    /// `@import`s were attached). Keyed by the element's text content.
    pub fn set_style_element_sheet(&mut self, text: &str, sheet: Arc<Stylesheet>) {
        self.style_cache.insert(hash_str(text), sheet);
    }

    fn style_sheet_for_text(&mut self, text: &str) -> Arc<Stylesheet> {
        let h = hash_str(text);
        self.style_cache
            .entry(h)
            .or_insert_with(|| Arc::new(Stylesheet::parse(text, Origin::Author, None)))
            .clone()
    }

    /// The document's author stylesheets in order: `<style>` elements and
    /// `<link>` elements whose sheet was set. `<link rel=stylesheet>`
    /// elements without a sheet yet are skipped.
    pub fn document_stylesheets(&mut self, dom: &Dom, document: NodeId) -> Vec<DocumentStylesheet> {
        let mut out = Vec::new();
        for n in dom.descendants(document) {
            let Some(e) = dom.element(n) else { continue };
            if e.namespace == Some(Namespace::Html) || e.namespace == Some(Namespace::Svg) {
                match &*e.local_name {
                    "style" => {
                        if let Some(t) = e.attribute_ns(None, "type")
                            && !t.is_empty()
                            && !t.eq_ignore_ascii_case("text/css")
                        {
                            continue;
                        }
                        let text: String = dom
                            .children(n)
                            .filter_map(|c| {
                                dom.character_data(c)
                                    .filter(|_| matches!(dom.data(c), NodeData::Text(_)))
                            })
                            .collect();
                        let sheet = self.style_sheet_for_text(&text);
                        out.push(DocumentStylesheet { owner: n, sheet });
                    }
                    "link" => {
                        if let Some(ext) = self.external.iter().find(|x| x.owner == n) {
                            out.push(DocumentStylesheet {
                                owner: n,
                                sheet: ext.sheet.clone(),
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        out
    }

    /// `@font-face` rules that apply to the document for `device`.
    pub fn font_faces(
        &mut self,
        dom: &Dom,
        document: NodeId,
        device: &Device,
    ) -> Vec<FontFaceRule> {
        let media = MediaContext {
            device: *device,
            scripting: dom.scripting_enabled(document),
        };
        self.collect(dom, document, &media, false).font_faces
    }

    fn collect(
        &mut self,
        dom: &Dom,
        document: NodeId,
        media: &MediaContext,
        quirks: bool,
    ) -> CascadeData {
        let mut c = Collector {
            data: CascadeData {
                layers: [
                    LayerRegistry::new(),
                    LayerRegistry::new(),
                    LayerRegistry::new(),
                ],
                ..Default::default()
            },
            media,
            quirks,
            order: 0,
        };
        let ua = self.ua.clone();
        c.add_sheet(&ua, Origin::UserAgent, 0, 0);
        if quirks {
            let q = self.quirks.clone();
            c.add_sheet(&q, Origin::UserAgent, 0, 0);
        }
        for u in self.user.clone() {
            c.add_sheet(&u, Origin::User, 0, 0);
        }
        for ds in self.document_stylesheets(dom, document) {
            // The owner's `media` attribute.
            if let Some(m) = dom
                .element(ds.owner)
                .and_then(|e| e.attribute_ns(None, "media"))
                && !MediaQueryList::parse_str(m).evaluate(media)
            {
                continue;
            }
            if let Some(e) = dom.element(ds.owner)
                && (e.attribute_ns(None, "disabled").is_some() && e.is_html("link"))
            {
                continue;
            }
            c.add_sheet(&ds.sheet, Origin::Author, 0, 0);
        }
        for text in dom.adopted_style_sheets(document) {
            let sheet = self.style_sheet_for_text(text);
            c.add_sheet(&sheet, Origin::Author, 0, 0);
        }
        for l in &mut c.data.layers {
            l.compute_ranks();
        }
        c.data
    }

    /// The author rules of shadow tree `root`: its `<style>` elements (and
    /// `<link>` sheets set by the embedder), in tree order.
    fn collect_shadow(
        &mut self,
        dom: &Dom,
        root: NodeId,
        media: &MediaContext,
        quirks: bool,
    ) -> CascadeData {
        let mut c = Collector {
            data: CascadeData {
                layers: [
                    LayerRegistry::new(),
                    LayerRegistry::new(),
                    LayerRegistry::new(),
                ],
                ..Default::default()
            },
            media,
            quirks,
            order: 0,
        };
        for ds in self.document_stylesheets(dom, root) {
            if let Some(m) = dom
                .element(ds.owner)
                .and_then(|e| e.attribute_ns(None, "media"))
                && !MediaQueryList::parse_str(m).evaluate(media)
            {
                continue;
            }
            c.add_sheet(&ds.sheet, Origin::Author, 0, 0);
        }
        for text in dom.adopted_style_sheets(root) {
            let sheet = self.style_sheet_for_text(text);
            c.add_sheet(&sheet, Origin::Author, 0, 0);
        }
        for l in &mut c.data.layers {
            l.compute_ranks();
        }
        c.data
    }

    /// Resolves styles for the whole document with no dynamic state.
    pub fn resolve(&mut self, dom: &Dom, document: NodeId, device: &Device) -> ComputedStyles {
        self.resolve_with(dom, document, device, ResolveOptions::default())
    }

    /// Incremental restyle hook (ENG-022): restyles `dirty` elements (and
    /// whatever depends on them) given the previous result. Currently a
    /// full resolve.
    pub fn restyle(
        &mut self,
        dom: &Dom,
        document: NodeId,
        device: &Device,
        _previous: ComputedStyles,
        _dirty: &[NodeId],
        options: ResolveOptions<'_>,
    ) -> ComputedStyles {
        self.resolve_with(dom, document, device, options)
    }

    /// Resolves styles for the whole document.
    pub fn resolve_with(
        &mut self,
        dom: &Dom,
        document: NodeId,
        device: &Device,
        options: ResolveOptions<'_>,
    ) -> ComputedStyles {
        let quirks = dom.contains(document)
            && matches!(dom.data(document), NodeData::Document(_))
            && dom.document_mode(document) == DocumentMode::Quirks;
        let scripting = options.scripting.unwrap_or_else(|| {
            dom.contains(document)
                && matches!(dom.data(document), NodeData::Document(_))
                && dom.scripting_enabled(document)
        });
        let media = MediaContext {
            device: *device,
            scripting,
        };
        let data = self.collect(dom, document, &media, quirks);
        let mut out = ComputedStyles::default();
        let Some(root) = (if matches!(dom.data(document), NodeData::Document(_)) {
            dom.document_element(document)
        } else {
            dom.element(document).map(|_| document)
        }) else {
            return out;
        };
        out.root = Some(root);
        // Shadow trees in the document get their own rule maps.
        let mut shadow: HashMap<NodeId, CascadeData> = HashMap::new();
        if dom.has_shadow_roots() {
            for n in dom.shadow_including_descendants(document) {
                if dom.is_shadow_root(n) {
                    let d = self.collect_shadow(dom, n, &media, quirks);
                    shadow.insert(n, d);
                }
            }
        }
        let mctx = MatchingContext::new(dom, quirks, options.state);
        let mut resolver = Resolver {
            stylist: self,
            shadow: &shadow,
            data: &data,
            mctx: &mctx,
            device,
            filter: AncestorFilter::new(),
            share: HashMap::new(),
            candidates: Vec::new(),
        };
        resolver.run(root, &mut out);
        out.distinct_styles = resolver.share.len();
        out
    }
}

/// Sharing key: parent style, root flag, custom properties and matched blocks.
type ShareKey = (usize, bool, usize, Vec<(usize, bool, CascadeKey)>);

struct Resolver<'a, 'd> {
    stylist: &'a mut Stylist,
    data: &'a CascadeData,
    /// Rule maps of the shadow trees, by shadow root.
    shadow: &'a HashMap<NodeId, CascadeData>,
    mctx: &'a MatchingContext<'d>,
    device: &'a Device,
    filter: AncestorFilter,
    share: HashMap<ShareKey, (Arc<ComputedValues>, Arc<CustomProperties>)>,
    candidates: Vec<usize>,
}

/// Per-element traversal frame.
struct Frame {
    element: NodeId,
    style: Arc<ComputedValues>,
    custom: Arc<CustomProperties>,
}

/// The remaining flat-tree children of a traversal frame: DOM siblings, or
/// an explicit list for shadow hosts and slots with assigned nodes.
enum Kids {
    Siblings(Option<NodeId>),
    List(Vec<NodeId>, usize),
}

impl Kids {
    fn of(dom: &Dom, element: NodeId) -> Kids {
        if dom.has_shadow_roots() && dom.has_flat_tree_override(element) {
            Kids::List(dom.flat_tree_children(element), 0)
        } else {
            Kids::Siblings(dom.first_child(element))
        }
    }

    fn next(&mut self, dom: &Dom) -> Option<NodeId> {
        match self {
            Kids::Siblings(next) => {
                let c = (*next)?;
                *next = dom.next_sibling(c);
                Some(c)
            }
            Kids::List(list, i) => {
                let c = list.get(*i).copied()?;
                *i += 1;
                Some(c)
            }
        }
    }
}

impl<'a> Resolver<'a, '_> {
    fn run(&mut self, root: NodeId, out: &mut ComputedStyles) {
        let dom = self.mctx.dom;
        let initial = Arc::new(ComputedValues::initial());
        let empty_custom: Arc<CustomProperties> = Arc::new(HashMap::new());
        let root_styles = self.style_element(root, &initial, &empty_custom, true, None, 16.0, 19.2);
        let root_font = root_styles.0.primary.font.size;
        let root_lh = root_styles.0.primary.line_height_px(root_font * 1.2);
        let ctx_root = (root_font, root_lh);
        // Iterative DFS over the flat tree: (frame, children to visit).
        let mut stack: Vec<(Frame, Kids)> = Vec::new();
        let push = |stack: &mut Vec<(Frame, Kids)>,
                    filter: &mut AncestorFilter,
                    element: NodeId,
                    styles: &ElementStyles,
                    custom: Arc<CustomProperties>| {
            // Subtrees under `display: none` that contain SVG are still
            // styled: SVG elements can be rendered through `<use>`, or used
            // as paint servers, clip paths and masks (hidden icon sprites).
            if styles.primary.display == Display::None
                && !dom
                    .descendants(element)
                    .any(|d| dom.element(d).map(|e| &e.namespace) == Some(&Some(Namespace::Svg)))
            {
                return false;
            }
            if let Some(e) = dom.element(element) {
                filter.push(e);
            }
            stack.push((
                Frame {
                    element,
                    style: styles.primary.clone(),
                    custom,
                },
                Kids::of(dom, element),
            ));
            true
        };
        let (rs, rc) = root_styles;
        push(&mut stack, &mut self.filter, root, &rs, rc);
        out.insert(root, rs);
        while let Some((frame, kids)) = stack.last_mut() {
            let Some(child) = kids.next(dom) else {
                let (frame, _) = stack.pop().expect("non-empty");
                if let Some(e) = dom.element(frame.element) {
                    self.filter.pop(e);
                }
                continue;
            };
            if dom.element(child).is_none() {
                continue;
            }
            let parent_style = frame.style.clone();
            let parent_custom = frame.custom.clone();
            let parent_display = Some(parent_style.display);
            let (styles, custom) = self.style_element(
                child,
                &parent_style,
                &parent_custom,
                false,
                parent_display,
                ctx_root.0,
                ctx_root.1,
            );
            push(&mut stack, &mut self.filter, child, &styles, custom);
            out.insert(child, styles);
        }
    }

    /// Collects matching blocks from `map` (rules of a tree `depth` levels
    /// inside the element's own tree; author rules skipped with
    /// `ua_user_only`).
    fn collect_scoped<'m>(
        &mut self,
        map: &'m RuleMap,
        element: NodeId,
        e: &ElementData,
        out: &mut Vec<ApplicableBlock<'m>>,
        ua_user_only: bool,
        depth: u8,
    ) {
        self.candidates.clear();
        map.candidates(e, self.mctx.quirks, &mut self.candidates);
        for &i in &self.candidates {
            let entry = &map.entries[i];
            if ua_user_only && entry.origin == Origin::Author {
                continue;
            }
            if !entry.hashes.iter().all(|&h| self.filter.may_contain(h)) {
                continue;
            }
            if !self.mctx.matches(entry.selector(), element) {
                continue;
            }
            let layers = &self.data.layers[origin_index(entry.origin)];
            let rank = layers.ranks.get(entry.layer).copied().unwrap_or(0);
            let (normal, important) = match entry.origin {
                Origin::UserAgent => (0, 5),
                Origin::User => (1, 4),
                Origin::Author => (2, 3),
            };
            let spec = entry.selector().specificity;
            out.push(ApplicableBlock {
                key: CascadeKey {
                    level: normal,
                    context: 255 - depth,
                    attached: false,
                    layer: rank,
                    specificity: spec,
                    order: entry.order,
                },
                block: &entry.block,
                important: false,
            });
            if entry.block.has_important() {
                out.push(ApplicableBlock {
                    key: CascadeKey {
                        level: important,
                        context: depth,
                        attached: false,
                        layer: u32::MAX - rank,
                        specificity: spec,
                        order: entry.order,
                    },
                    block: &entry.block,
                    important: true,
                });
            }
        }
    }

    /// Matching blocks of the primary style of `element`, respecting
    /// shadow tree scoping: the rules of its own tree (UA and user rules
    /// everywhere, author rules of the document or of its shadow tree),
    /// `:host` rules of its own shadow root and `::slotted()` rules of the
    /// slots it is assigned to.
    fn collect_tree_blocks<'m>(
        &mut self,
        element: NodeId,
        e: &ElementData,
        out: &mut Vec<ApplicableBlock<'m>>,
    ) where
        'a: 'm,
    {
        let data: &'a CascadeData = self.data;
        let shadow: &'a HashMap<NodeId, CascadeData> = self.shadow;
        let dom = self.mctx.dom;
        if shadow.is_empty() {
            self.collect_scoped(&data.primary, element, e, out, false, 0);
            return;
        }
        let own = dom.containing_shadow_root(element);
        match own {
            None => self.collect_scoped(&data.primary, element, e, out, false, 0),
            Some(root) => {
                self.collect_scoped(&data.primary, element, e, out, true, 0);
                if let Some(sd) = shadow.get(&root) {
                    let saved = self.mctx.set_scope(Some(root));
                    self.collect_scoped(&sd.primary, element, e, out, false, 0);
                    self.mctx.set_scope(saved);
                }
            }
        }
        if let Some(root) = dom.shadow_root(element)
            && let Some(sd) = shadow.get(&root)
            && !sd.host.entries.is_empty()
        {
            let saved = self.mctx.set_scope(Some(root));
            self.collect_scoped(&sd.host, element, e, out, false, 1);
            self.mctx.set_scope(saved);
        }
        let mut cur = element;
        let mut depth = 1u8;
        while let Some(slot) = dom.assigned_slot(cur) {
            if let Some(root) = dom.containing_shadow_root(slot)
                && let Some(sd) = shadow.get(&root)
                && !sd.slotted.entries.is_empty()
            {
                let saved = self.mctx.set_scope(Some(root));
                self.collect_scoped(&sd.slotted, element, e, out, false, depth);
                self.mctx.set_scope(saved);
            }
            cur = slot;
            depth = depth.saturating_add(1);
            if depth > 32 {
                break;
            }
        }
    }

    /// Like [`Resolver::collect_tree_blocks`] for a pseudo-element
    /// (`doc_map` is the document's map for it).
    fn collect_pseudo_blocks<'m>(
        &mut self,
        doc_map: &'a RuleMap,
        kind: PseudoElement,
        element: NodeId,
        e: &ElementData,
        out: &mut Vec<ApplicableBlock<'m>>,
    ) where
        'a: 'm,
    {
        let shadow: &'a HashMap<NodeId, CascadeData> = self.shadow;
        if shadow.is_empty() {
            self.collect_scoped(doc_map, element, e, out, false, 0);
            return;
        }
        let pick = |d: &'a CascadeData| -> &'a RuleMap {
            match kind {
                PseudoElement::Before => &d.before,
                PseudoElement::After => &d.after,
                PseudoElement::Selection => &d.selection,
                PseudoElement::Backdrop => &d.backdrop,
                _ => &d.marker,
            }
        };
        let dom = self.mctx.dom;
        match dom.containing_shadow_root(element) {
            None => self.collect_scoped(doc_map, element, e, out, false, 0),
            Some(root) => {
                self.collect_scoped(doc_map, element, e, out, true, 0);
                if let Some(sd) = shadow.get(&root) {
                    let saved = self.mctx.set_scope(Some(root));
                    self.collect_scoped(pick(sd), element, e, out, false, 0);
                    self.mctx.set_scope(saved);
                }
            }
        }
        if let Some(root) = dom.shadow_root(element)
            && let Some(sd) = shadow.get(&root)
        {
            let saved = self.mctx.set_scope(Some(root));
            self.collect_scoped(pick(sd), element, e, out, false, 1);
            self.mctx.set_scope(saved);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn style_element(
        &mut self,
        element: NodeId,
        parent: &Arc<ComputedValues>,
        parent_custom: &Arc<CustomProperties>,
        is_root: bool,
        parent_display: Option<Display>,
        root_font: f32,
        root_lh: f32,
    ) -> (ElementStyles, Arc<CustomProperties>) {
        let dom = self.mctx.dom;
        let Some(e) = dom.element(element) else {
            let primary = Arc::new(ComputedValues::inherited_from(parent));
            return (
                ElementStyles {
                    primary,
                    before: None,
                    after: None,
                    marker: None,
                    selection: None,
                    backdrop: None,
                },
                parent_custom.clone(),
            );
        };
        let data = self.data;
        let mut blocks: Vec<ApplicableBlock<'_>> = Vec::new();
        self.collect_tree_blocks(element, e, &mut blocks);
        // Presentational hints (author level, below all author rules).
        let hints = self.presentational_hints(element, e);
        if let Some(h) = &hints {
            blocks.push(ApplicableBlock {
                key: CascadeKey {
                    level: 2,
                    context: 255,
                    attached: false,
                    layer: 0,
                    specificity: 0,
                    order: 0,
                },
                block: h,
                important: false,
            });
        }
        // The style attribute.
        let attr_block = e
            .attribute_ns(None, "style")
            .filter(|_| {
                matches!(
                    e.namespace,
                    Some(Namespace::Html | Namespace::Svg | Namespace::MathMl)
                )
            })
            .map(|text| {
                self.stylist
                    .attr_cache
                    .entry(text.to_owned())
                    .or_insert_with(|| Arc::new(DeclarationBlock::parse_style_attribute(text)))
                    .clone()
            });
        if let Some(b) = &attr_block {
            blocks.push(ApplicableBlock {
                key: CascadeKey {
                    level: 2,
                    context: 255,
                    attached: true,
                    layer: u32::MAX,
                    specificity: 0,
                    order: u32::MAX,
                },
                block: b,
                important: false,
            });
            if b.has_important() {
                blocks.push(ApplicableBlock {
                    key: CascadeKey {
                        level: 3,
                        context: 0,
                        attached: true,
                        layer: u32::MAX,
                        specificity: 0,
                        order: u32::MAX,
                    },
                    block: b,
                    important: true,
                });
            }
        }
        blocks.sort_by_key(|b| b.key);
        let key: ShareKey = (
            Arc::as_ptr(parent) as usize,
            is_root,
            Arc::as_ptr(parent_custom) as *const () as usize,
            blocks
                .iter()
                .map(|b| {
                    (
                        b.block as *const DeclarationBlock as usize,
                        b.important,
                        b.key,
                    )
                })
                .collect(),
        );
        let inputs = ComputeInputs {
            parent,
            parent_custom,
            root_font_size: if is_root { 16.0 } else { root_font },
            root_line_height: if is_root { 19.2 } else { root_lh },
            device: self.device,
            is_root,
            parent_display,
            dom,
            element,
            pseudo: None,
        };
        let (primary, custom) = if let Some(hit) = self.share.get(&key) {
            hit.clone()
        } else {
            let (cv, custom) = compute(&blocks, &inputs);
            let v = (Arc::new(cv), custom);
            self.share.insert(key, v.clone());
            v
        };
        drop(blocks);

        // Pseudo-elements.
        let pseudo = |me: &mut Self, map: &'a RuleMap, kind: PseudoElement| {
            if (map.entries.is_empty() && me.shadow.is_empty()) || primary.display == Display::None
            {
                return None;
            }
            let mut pb: Vec<ApplicableBlock<'_>> = Vec::new();
            me.collect_pseudo_blocks(map, kind, element, e, &mut pb);
            if pb.is_empty() && kind != PseudoElement::Marker {
                return None;
            }
            pb.sort_by_key(|b| b.key);
            let inputs = ComputeInputs {
                parent: &primary,
                parent_custom: &custom,
                pseudo: Some(kind),
                is_root: false,
                parent_display: Some(primary.display),
                ..inputs
            };
            let (cv, _) = compute(&pb, &inputs);
            Some(Arc::new(cv))
        };
        let gen_box = |s: Option<Arc<ComputedValues>>| {
            s.filter(|s| {
                !matches!(s.content, Content::Normal | Content::None) && s.display != Display::None
            })
        };
        let before = gen_box(pseudo(self, &data.before, PseudoElement::Before));
        let after = gen_box(pseudo(self, &data.after, PseudoElement::After));
        let is_list_item = matches!(
            primary.display,
            Display::Normal {
                list_item: true,
                ..
            }
        );
        let marker = if is_list_item {
            pseudo(self, &data.marker, PseudoElement::Marker)
                .or_else(|| Some(Arc::new(ComputedValues::inherited_from(&primary))))
        } else {
            None
        };
        let selection = pseudo(self, &data.selection, PseudoElement::Selection);
        let backdrop = if dom.in_top_layer(element) {
            pseudo(self, &data.backdrop, PseudoElement::Backdrop)
                .filter(|s| s.display != Display::None)
        } else {
            None
        };
        (
            ElementStyles {
                primary,
                before,
                after,
                marker,
                selection,
                backdrop,
            },
            custom,
        )
    }

    /// Presentational hints for common legacy attributes.
    ///
    /// <https://html.spec.whatwg.org/multipage/rendering.html#presentational-hints>
    fn presentational_hints(
        &mut self,
        element: NodeId,
        e: &ElementData,
    ) -> Option<Arc<DeclarationBlock>> {
        if e.namespace == Some(Namespace::Svg) {
            let dom = self.mctx.dom;
            let parent = dom.parent_element(element);
            let outermost = &*e.local_name == "svg"
                && parent.is_none_or(|p| {
                    dom.element(p).map(|pe| &pe.namespace) != Some(&Some(Namespace::Svg))
                });
            let css = crate::svg::presentation_hints(e, outermost, parent.is_none());
            if css.is_empty() {
                return None;
            }
            return Some(
                self.stylist
                    .hint_cache
                    .entry(css.clone())
                    .or_insert_with(|| Arc::new(DeclarationBlock::parse_style_attribute(&css)))
                    .clone(),
            );
        }
        if e.namespace != Some(Namespace::Html)
            || (e.attributes.is_empty()
                && !matches!(&*e.local_name, "body" | "center" | "td" | "th"))
        {
            return None;
        }
        let name = &*e.local_name;
        let mut css = String::new();
        let attr = |n: &str| e.attribute_ns(None, n);
        if name == "center" {
            css.push_str("text-align:-webkit-center;");
        }
        if name == "body" {
            // The body's 8px default margin is a presentational hint, overridden
            // by `marginheight`/`topmargin`/… attributes.
            // <https://html.spec.whatwg.org/multipage/rendering.html#the-page>
            let px = |names: &[&str]| -> String {
                names
                    .iter()
                    .find_map(|n| attr(n).and_then(|v| v.trim().parse::<u32>().ok()))
                    .map_or("8px".to_owned(), |v| format!("{v}px"))
            };
            css.push_str(&format!(
                "margin-top:{};margin-bottom:{};margin-left:{};margin-right:{};",
                px(&["marginheight", "topmargin"]),
                px(&["marginheight", "bottommargin"]),
                px(&["marginwidth", "leftmargin"]),
                px(&["marginwidth", "rightmargin"]),
            ));
        }
        let dimension = |v: &str| -> Option<String> {
            // "rules for parsing dimension values": digits [. digits] [%].
            let v = v.trim_start_matches([' ', '\t', '\n', '\x0C', '\r']);
            let digits: String = v
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            let n: f64 = digits.trim_end_matches('.').parse().ok()?;
            let rest = &v[digits.len()..];
            Some(if rest.starts_with('%') {
                format!("{n}%")
            } else {
                format!("{n}px")
            })
        };
        let legacy_color = |v: &str| -> Option<String> {
            // Simplified "rules for parsing a legacy colour value".
            let v = v.trim();
            if v.is_empty() || v.eq_ignore_ascii_case("transparent") {
                return None;
            }
            if v.starts_with('#') || v.chars().all(|c| c.is_ascii_alphabetic()) {
                return Some(v.to_owned());
            }
            if v.len() == 6 && v.chars().all(|c| c.is_ascii_hexdigit()) {
                return Some(format!("#{v}"));
            }
            None
        };
        if matches!(
            name,
            "img"
                | "video"
                | "canvas"
                | "iframe"
                | "embed"
                | "object"
                | "table"
                | "td"
                | "th"
                | "col"
                | "hr"
                | "input"
                | "marquee"
                | "applet"
        ) {
            // `table`, `td`, `th` and `col` widths ignore zero.
            let ignore_zero = matches!(name, "table" | "td" | "th" | "col");
            if let Some(w) = attr("width").and_then(dimension)
                && !(ignore_zero && matches!(w.as_str(), "0px" | "0%"))
            {
                css.push_str(&format!("width:{w};"));
            }
            if !matches!(name, "hr" | "col")
                && let Some(h) = attr("height").and_then(dimension)
            {
                css.push_str(&format!("height:{h};"));
            }
        }
        if matches!(name, "tr" | "td" | "th")
            && let Some(h) = attr("height").and_then(dimension)
        {
            css.push_str(&format!("height:{h};"));
        }
        if matches!(
            name,
            "body" | "table" | "tr" | "td" | "th" | "thead" | "tbody" | "tfoot" | "marquee"
        ) && let Some(c) = attr("bgcolor").and_then(legacy_color)
        {
            css.push_str(&format!("background-color:{c};"));
        }
        if name == "body"
            && let Some(c) = attr("text").and_then(legacy_color)
        {
            css.push_str(&format!("color:{c};"));
        }
        if name == "font" {
            if let Some(c) = attr("color").and_then(legacy_color) {
                css.push_str(&format!("color:{c};"));
            }
            if let Some(face) = attr("face") {
                css.push_str(&format!(
                    "font-family:{};",
                    face.replace([';', '{', '}'], "")
                ));
            }
            if let Some(size) = attr("size") {
                let s = size.trim();
                let (rel, digits) = match s.as_bytes().first() {
                    Some(b'+') => (1, &s[1..]),
                    Some(b'-') => (-1, &s[1..]),
                    _ => (0, s),
                };
                if let Ok(n) = digits.parse::<i32>() {
                    let v = if rel == 0 { n } else { 3 + rel * n }.clamp(1, 7);
                    let kw = [
                        "x-small",
                        "small",
                        "medium",
                        "large",
                        "x-large",
                        "xx-large",
                        "xxx-large",
                    ][(v - 1) as usize];
                    css.push_str(&format!("font-size:{kw};"));
                }
            }
        }
        if matches!(
            name,
            "div"
                | "p"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
                | "td"
                | "th"
                | "tr"
                | "caption"
                | "thead"
                | "tbody"
                | "tfoot"
        ) && let Some(a) = attr("align")
        {
            let a = a.to_ascii_lowercase();
            let v = match a.as_str() {
                "left" => Some("-webkit-left"),
                "right" => Some("-webkit-right"),
                "center" | "middle" => Some("-webkit-center"),
                "justify" => Some("justify"),
                _ => None,
            };
            if let Some(v) = v {
                css.push_str(&format!("text-align:{v};"));
            }
        }
        if matches!(name, "td" | "th" | "tr" | "thead" | "tbody" | "tfoot")
            && let Some(v) = attr("valign")
        {
            let v = v.to_ascii_lowercase();
            if matches!(v.as_str(), "top" | "middle" | "bottom" | "baseline") {
                css.push_str(&format!("vertical-align:{v};"));
            }
        }
        if matches!(name, "td" | "th") && attr("nowrap").is_some() {
            css.push_str("white-space:nowrap;");
        }
        if name == "table" {
            if let Some(b) = attr("border") {
                let w = b.trim().parse::<u32>().unwrap_or(1);
                css.push_str(&format!("border-width:{w}px;"));
            }
            // `cellspacing` maps to `border-spacing` (rules for parsing
            // non-negative integers; a percentage is not a valid length here).
            if let Some(cs) = attr("cellspacing").and_then(dimension)
                && !cs.ends_with('%')
            {
                css.push_str(&format!("border-spacing:{cs};"));
            }
        }
        // `cellpadding` on the nearest table ancestor maps to the cell's padding.
        // <https://html.spec.whatwg.org/multipage/rendering.html#tables-2>
        if matches!(name, "td" | "th") {
            let dom = self.mctx.dom;
            let table = dom
                .ancestors(element)
                .find(|&a| dom.is_html_element(a, "table"));
            if let Some(t) = table
                && let Some(p) = dom.get_attribute(t, "cellpadding").and_then(dimension)
                && !p.ends_with('%')
            {
                css.push_str(&format!("padding:{p};"));
            }
        }
        if css.is_empty() {
            return None;
        }
        Some(
            self.stylist
                .hint_cache
                .entry(css.clone())
                .or_insert_with(|| Arc::new(DeclarationBlock::parse_style_attribute(&css)))
                .clone(),
        )
    }
}
