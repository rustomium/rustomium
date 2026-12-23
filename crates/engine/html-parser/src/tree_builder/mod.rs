//! The HTML tree construction stage.
//!
//! An implementation of
//! <https://html.spec.whatwg.org/multipage/parsing.html#tree-construction>
//! that drives a [`TreeSink`] (the DOM is supplied by the embedder; see
//! `rustomium-dom`). It covers every insertion mode, the stack of open
//! elements, the list of active formatting elements (with the Noah's Ark
//! clause), the adoption agency algorithm, foster parenting, template
//! contents, foreign content (SVG/MathML) and the fragment case.
//!
//! # Data structures
//!
//! The builder keeps a small record per element it created (namespace,
//! interned local name, category flags), so it never has to ask the sink for
//! names. The stack of open elements stores, for every entry, the index of
//! the nearest scope boundary of each scope kind at or below it, and a
//! per-name index of the most recent entry with that name. "Has an element
//! in scope" is then O(1) instead of a walk down the stack, so deeply nested
//! documents are not quadratic. Random-access stack edits (adoption agency,
//! `</form>`, `</frameset>`) rebuild the indices in O(depth).
//!
//! All algorithms are iterative, so arbitrarily deep input cannot overflow
//! the native stack.

mod names;
mod quirks;
mod rules;
mod sink;

pub use quirks::quirks_mode_for_doctype;
pub use sink::{DeclarativeShadowRoot, ElementName, Namespace, NsAttribute, QuirksMode, TreeSink};

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use names::{
    ADDRESS, ANNOTATION_XML, APPLET, AREA, ARTICLE, ASIDE, BASE, BASEFONT, BGSOUND, BLOCKQUOTE,
    BODY, BR, BUTTON, CAPTION, CENTER, COL, COLGROUP, DD, DESC, DETAILS, DIR, DIV, DL, DT, EMBED,
    FIELDSET, FIGCAPTION, FIGURE, FOOTER, FOREIGN_OBJECT, FORM, FRAME, FRAMESET, H1, H2, H3, H4,
    H5, H6, HEAD, HEADER, HGROUP, HR, HTML, IFRAME, IMG, INPUT, KEYGEN, LI, LINK, LISTING, MAIN,
    MARQUEE, MENU, META, MI, MN, MO, MS, MTEXT, NAV, NOEMBED, NOFRAMES, NOSCRIPT, OBJECT, OL,
    OPTGROUP, OPTION, P, PARAM, PLAINTEXT, PRE, RB, RP, RT, RTC, SCRIPT, SEARCH, SECTION, SELECT,
    SOURCE, STYLE, SUMMARY, TABLE, TBODY, TD, TEMPLATE, TEXTAREA, TFOOT, TH, THEAD, TITLE, TR,
    TRACK, UL, WBR, XMP,
};
use names::{Atom, Atoms};

use crate::tokenizer::{ParseErrorSink, SinkResult, State, Tag, Token, TokenSink, Tokenizer};

/// The insertion modes.
///
/// <https://html.spec.whatwg.org/multipage/parsing.html#the-insertion-mode>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InsertionMode {
    /// "initial"
    Initial,
    /// "before html"
    BeforeHtml,
    /// "before head"
    BeforeHead,
    /// "in head"
    InHead,
    /// "in head noscript"
    InHeadNoscript,
    /// "after head"
    AfterHead,
    /// "in body"
    InBody,
    /// "text"
    Text,
    /// "in table"
    InTable,
    /// "in table text"
    InTableText,
    /// "in caption"
    InCaption,
    /// "in column group"
    InColumnGroup,
    /// "in table body"
    InTableBody,
    /// "in row"
    InRow,
    /// "in cell"
    InCell,
    /// "in template"
    InTemplate,
    /// "after body"
    AfterBody,
    /// "in frameset"
    InFrameset,
    /// "after frameset"
    AfterFrameset,
    /// "after after body"
    AfterAfterBody,
    /// "after after frameset"
    AfterAfterFrameset,
}

/// Parser configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeBuilderOptions {
    /// The scripting flag: when true, `<noscript>` is parsed as raw text.
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#scripting-flag>
    pub scripting: bool,
    /// The document is an iframe srcdoc document (never quirks).
    pub iframe_srcdoc: bool,
    /// Pause the tokenizer ([`SinkResult::Pause`]) after each `</script>`,
    /// so an embedder can run the script ([`TreeBuilder::take_pending_script`]).
    pub pause_on_scripts: bool,
}

impl Default for TreeBuilderOptions {
    fn default() -> Self {
        Self {
            scripting: true,
            iframe_srcdoc: false,
            pause_on_scripts: false,
        }
    }
}

/// The context element of the HTML fragment parsing algorithm.
///
/// <https://html.spec.whatwg.org/multipage/parsing.html#html-fragment-parsing-algorithm>
#[derive(Debug, Clone)]
pub struct FragmentContext<H> {
    /// The context element's namespace.
    pub namespace: Namespace,
    /// The context element's local name.
    pub local_name: String,
    /// The context element's attributes (only `encoding` on MathML
    /// `annotation-xml` matters to the parser).
    pub attributes: Vec<NsAttribute>,
    /// The mode of the context element's node document.
    pub quirks_mode: QuirksMode,
    /// The nearest `form` element ancestor (inclusive) of the context
    /// element, if any; it initializes the form element pointer.
    pub form: Option<H>,
}

/// Sentinel for "no index" in the stack indices.
const NONE: u32 = u32::MAX;

/// Scope kinds; the values index [`Entry::bounds`].
///
/// <https://html.spec.whatwg.org/multipage/parsing.html#has-an-element-in-the-specific-scope>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Default = 0,
    ListItem = 1,
    Button = 2,
    Table = 3,
    /// Not a spec scope: the nearest element in the special category.
    Special = 4,
}

const SCOPE_KINDS: usize = 5;

// Element category flags.
const F_SCOPE: u8 = 1 << 0;
const F_LIST_ITEM_SCOPE: u8 = 1 << 1;
const F_BUTTON_SCOPE: u8 = 1 << 2;
const F_TABLE_SCOPE: u8 = 1 << 3;
const F_SPECIAL: u8 = 1 << 4;
const F_HTML_IP: u8 = 1 << 5;
const F_MATHML_TEXT_IP: u8 = 1 << 6;

/// <https://html.spec.whatwg.org/multipage/parsing.html#special>
const SPECIAL_HTML: &[Atom] = &[
    ADDRESS, APPLET, AREA, ARTICLE, ASIDE, BASE, BASEFONT, BGSOUND, BLOCKQUOTE, BODY, BR, BUTTON,
    CAPTION, CENTER, COL, COLGROUP, DD, DETAILS, DIR, DIV, DL, DT, EMBED, FIELDSET, FIGCAPTION,
    FIGURE, FOOTER, FORM, FRAME, FRAMESET, H1, H2, H3, H4, H5, H6, HEAD, HEADER, HGROUP, HR, HTML,
    IFRAME, IMG, INPUT, KEYGEN, LI, LINK, LISTING, MAIN, MARQUEE, MENU, META, NAV, NOEMBED,
    NOFRAMES, NOSCRIPT, OBJECT, OL, P, PARAM, PLAINTEXT, PRE, SCRIPT, SEARCH, SECTION, SELECT,
    SOURCE, STYLE, SUMMARY, TABLE, TBODY, TD, TEMPLATE, TEXTAREA, TFOOT, TH, THEAD, TITLE, TR,
    TRACK, UL, WBR, XMP,
];

/// [`SPECIAL_HTML`] by static atom index (dynamic atoms are never special).
static SPECIAL_HTML_TABLE: [bool; names::STATIC_ATOM_COUNT] = {
    let mut t = [false; names::STATIC_ATOM_COUNT];
    let mut i = 0;
    while i < SPECIAL_HTML.len() {
        t[SPECIAL_HTML[i].0 as usize] = true;
        i += 1;
    }
    t
};

fn element_flags(ns: Namespace, name: Atom, html_ip_by_encoding: bool) -> u8 {
    let mut f = 0;
    match ns {
        Namespace::Html => {
            if matches!(
                name,
                APPLET | CAPTION | HTML | TABLE | TD | TH | MARQUEE | OBJECT | SELECT | TEMPLATE
            ) {
                f |= F_SCOPE | F_LIST_ITEM_SCOPE | F_BUTTON_SCOPE;
            }
            if matches!(name, OL | UL) {
                f |= F_LIST_ITEM_SCOPE;
            }
            if name == BUTTON {
                f |= F_BUTTON_SCOPE;
            }
            if matches!(name, HTML | TABLE | TEMPLATE) {
                f |= F_TABLE_SCOPE;
            }
            if SPECIAL_HTML_TABLE
                .get(name.0 as usize)
                .is_some_and(|&special| special)
            {
                f |= F_SPECIAL;
            }
        }
        Namespace::MathMl => {
            if matches!(name, MI | MO | MN | MS | MTEXT) {
                f |= F_SCOPE | F_LIST_ITEM_SCOPE | F_BUTTON_SCOPE | F_SPECIAL | F_MATHML_TEXT_IP;
            }
            if name == ANNOTATION_XML {
                f |= F_SCOPE | F_LIST_ITEM_SCOPE | F_BUTTON_SCOPE | F_SPECIAL;
                if html_ip_by_encoding {
                    f |= F_HTML_IP;
                }
            }
        }
        Namespace::Svg => {
            if matches!(name, FOREIGN_OBJECT | DESC | TITLE) {
                f |= F_SCOPE | F_LIST_ITEM_SCOPE | F_BUTTON_SCOPE | F_SPECIAL | F_HTML_IP;
            }
        }
        _ => {}
    }
    f
}

/// Whether a MathML `annotation-xml` start tag's attributes make it an HTML
/// integration point.
fn annotation_xml_is_html_ip(attributes: &[NsAttribute]) -> bool {
    attributes.iter().any(|a| {
        a.namespace.is_none()
            && a.local_name == "encoding"
            && (a.value.eq_ignore_ascii_case("text/html")
                || a.value.eq_ignore_ascii_case("application/xhtml+xml"))
    })
}

/// A generational reference to an element record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RecId {
    index: u32,
    generation: u32,
}

/// What the tree builder knows about an element it created.
#[derive(Debug)]
struct Rec<H> {
    handle: Option<H>,
    generation: u32,
    ns: Namespace,
    name: Atom,
    flags: u8,
    on_stack: bool,
    in_afe: bool,
    /// Index in the stack of open elements while `on_stack`.
    stack_index: u32,
}

/// An entry of the stack of open elements.
#[derive(Debug, Clone, Copy)]
struct Entry {
    rec: RecId,
    /// Index of the previous entry with the same (HTML) name, or [`NONE`].
    prev_same: u32,
    /// For each [`Scope`] kind, the index of the nearest boundary element at
    /// or below this entry, or [`NONE`].
    bounds: [u32; SCOPE_KINDS],
}

/// An entry of the list of active formatting elements.
///
/// <https://html.spec.whatwg.org/multipage/parsing.html#list-of-active-formatting-elements>
#[derive(Debug, Clone)]
enum Afe {
    Marker,
    Element { rec: RecId, tag: Tag, sig: u64 },
}

/// Per-segment (between markers) counts of the active formatting elements,
/// so the Noah's Ark check and "is there an `a` after the last marker" are
/// O(1) when the answer is no, instead of a scan of the whole list.
#[derive(Debug, Default)]
struct AfeSegment {
    /// Entries per (name, attributes) signature.
    sigs: HashMap<u64, u32>,
    /// Entries per tag name.
    names: HashMap<String, u32>,
}

/// An order-insensitive hash of a tag's name and attributes.
fn tag_signature(tag: &Tag) -> u64 {
    fn hash<T: Hash + ?Sized>(v: &T) -> u64 {
        let mut h = DefaultHasher::new();
        v.hash(&mut h);
        h.finish()
    }
    let mut sig = hash(tag.name.as_str()) ^ (tag.attributes.len() as u64).rotate_left(32);
    for a in &tag.attributes {
        sig = sig.wrapping_add(hash(&(a.name.as_str(), a.value.as_str())));
    }
    sig
}

/// An insertion location: (target parent, reference child).
#[derive(Debug, Clone)]
struct Loc<H> {
    parent: H,
    reference: Option<H>,
}

/// Result of processing a token in one insertion mode.
#[derive(Debug)]
enum Step {
    Done,
    /// Reprocess the token in the (possibly just changed) insertion mode.
    Reprocess(Token),
}

/// The tree builder. Feed it tokens via [`TokenSink`] (normally through
/// [`crate::HtmlParser`]).
#[derive(Debug)]
pub struct TreeBuilder<S: TreeSink> {
    sink: S,
    opts: TreeBuilderOptions,
    doc: S::Handle,

    mode: InsertionMode,
    original_mode: InsertionMode,
    template_modes: Vec<InsertionMode>,

    recs: Vec<Rec<S::Handle>>,
    free_recs: Vec<u32>,
    stack: Vec<Entry>,
    /// Per atom: index of the topmost-most-recent HTML entry with that name.
    last_by_name: Vec<u32>,
    afe: Vec<Afe>,
    /// Positions of the markers in `afe`, in order.
    afe_markers: Vec<usize>,
    /// One entry per marker-delimited segment of `afe` (markers + 1).
    afe_segments: Vec<AfeSegment>,
    atoms: Atoms,

    head: Option<RecId>,
    form: Option<RecId>,
    /// The form element pointer of a fragment parser, before any record exists.
    form_handle: Option<S::Handle>,

    frameset_ok: bool,
    foster_parenting: bool,
    ignore_lf: bool,
    quirks: QuirksMode,
    pending_table_text: String,
    pending_table_text_dirty: bool,

    /// (namespace, name, flags) of the fragment context element.
    context: Option<(Namespace, Atom, u8)>,

    pending_tokenizer_state: Option<State>,
    pending_script: Option<S::Handle>,
    stopped: bool,
}

impl<S: TreeSink> TreeBuilder<S> {
    /// Creates a tree builder for a document.
    pub fn new(sink: S, opts: TreeBuilderOptions) -> Self {
        let doc = sink.document();
        Self {
            sink,
            opts,
            doc,
            mode: InsertionMode::Initial,
            original_mode: InsertionMode::Initial,
            template_modes: Vec::new(),
            recs: Vec::new(),
            free_recs: Vec::new(),
            stack: Vec::new(),
            last_by_name: Vec::new(),
            afe: Vec::new(),
            afe_markers: Vec::new(),
            afe_segments: vec![AfeSegment::default()],
            atoms: Atoms::default(),
            head: None,
            form: None,
            form_handle: None,
            frameset_ok: true,
            foster_parenting: false,
            ignore_lf: false,
            quirks: QuirksMode::NoQuirks,
            pending_table_text: String::new(),
            pending_table_text_dirty: false,
            context: None,
            pending_tokenizer_state: None,
            pending_script: None,
            stopped: false,
        }
    }

    /// Creates a tree builder for the HTML fragment parsing algorithm. The
    /// sink's document plays the role of the temporary document: the root
    /// `html` element is appended to it, and the parsed fragment ends up as
    /// that element's children.
    ///
    /// Returns the builder and the tokenizer state the tokenizer must start in.
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#html-fragment-parsing-algorithm>
    pub fn new_fragment(
        sink: S,
        context: FragmentContext<S::Handle>,
        opts: TreeBuilderOptions,
    ) -> (Self, State) {
        let mut tb = Self::new(sink, opts);
        tb.quirks = context.quirks_mode;
        tb.sink.set_quirks_mode(context.quirks_mode);
        let state = if context.namespace == Namespace::Html {
            match context.local_name.as_str() {
                "title" | "textarea" => State::Rcdata,
                "style" | "xmp" | "iframe" | "noembed" | "noframes" => State::Rawtext,
                "script" => State::ScriptData,
                "noscript" if opts.scripting => State::Rawtext,
                "plaintext" => State::Plaintext,
                _ => State::Data,
            }
        } else {
            State::Data
        };
        let name = tb.atoms.intern(&context.local_name);
        let html_ip = context.namespace == Namespace::MathMl
            && name == ANNOTATION_XML
            && annotation_xml_is_html_ip(&context.attributes);
        tb.context = Some((
            context.namespace,
            name,
            element_flags(context.namespace, name, html_ip),
        ));

        let root = tb.create_element(Namespace::Html, "html".to_owned(), Vec::new());
        let doc = tb.doc.clone();
        let handle = tb.handle(root);
        tb.sink.insert(&doc, None, &handle);
        tb.push(root);
        if context.namespace == Namespace::Html && name == TEMPLATE {
            tb.template_modes.push(InsertionMode::InTemplate);
        }
        tb.reset_insertion_mode();
        tb.form_handle = context.form;
        (tb, state)
    }

    /// The sink.
    pub fn sink(&self) -> &S {
        &self.sink
    }

    /// The sink, mutably.
    pub fn sink_mut(&mut self) -> &mut S {
        &mut self.sink
    }

    /// Consumes the builder, returning the sink.
    pub fn into_sink(self) -> S {
        self.sink
    }

    /// The current insertion mode.
    pub fn insertion_mode(&self) -> InsertionMode {
        self.mode
    }

    /// The document mode determined so far.
    pub fn quirks_mode(&self) -> QuirksMode {
        self.quirks
    }

    /// True once parsing has stopped (the end-of-file token was processed).
    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// The most recent `script` element whose end tag was seen, if it was
    /// not taken yet. With [`TreeBuilderOptions::pause_on_scripts`] the
    /// tokenizer pauses right after such an end tag.
    pub fn take_pending_script(&mut self) -> Option<S::Handle> {
        self.pending_script.take()
    }

    /// The handle of the root `html` element of a fragment parser (or of
    /// the document element once created).
    pub fn root_element(&self) -> Option<S::Handle> {
        self.stack.first().map(|e| self.handle(e.rec))
    }

    // ------------------------------------------------------------------
    // Token entry point
    // ------------------------------------------------------------------

    /// Processes one token through the tree construction dispatcher.
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#tree-construction-dispatcher>
    pub fn process(&mut self, mut token: Token) {
        if self.stopped {
            return;
        }
        if std::mem::take(&mut self.ignore_lf)
            && let Token::Characters(s) = &mut token
            && s.starts_with('\n')
        {
            s.remove(0);
            if s.is_empty() {
                return;
            }
        }
        let mut step = if self.use_html_rules(&token) {
            self.step(self.mode, token)
        } else {
            self.foreign_content(token)
        };
        while let Step::Reprocess(token) = step {
            step = self.step(self.mode, token);
        }
    }

    /// True if the dispatcher selects the current insertion mode's rules
    /// rather than the rules for foreign content.
    fn use_html_rules(&self, token: &Token) -> bool {
        let Some((ns, name, flags)) = self.adjusted_current_node() else {
            return true;
        };
        if ns == Namespace::Html {
            return true;
        }
        match token {
            Token::StartTag(tag) => {
                (flags & F_MATHML_TEXT_IP != 0 && tag.name != "mglyph" && tag.name != "malignmark")
                    || (ns == Namespace::MathMl && name == ANNOTATION_XML && tag.name == "svg")
                    || flags & F_HTML_IP != 0
            }
            Token::Characters(_) => flags & (F_MATHML_TEXT_IP | F_HTML_IP) != 0,
            Token::Eof => true,
            _ => false,
        }
    }

    /// (namespace, name, flags) of the adjusted current node.
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#adjusted-current-node>
    fn adjusted_current_node(&self) -> Option<(Namespace, Atom, u8)> {
        if self.stack.len() == 1
            && let Some(context) = self.context
        {
            return Some(context);
        }
        let entry = self.stack.last()?;
        let rec = self.rec(entry.rec);
        Some((rec.ns, rec.name, rec.flags))
    }

    /// True if there is an adjusted current node and it is not in the HTML
    /// namespace (the tokenizer then honours `<![CDATA[`).
    pub fn adjusted_current_node_is_foreign(&self) -> bool {
        self.adjusted_current_node()
            .is_some_and(|(ns, _, _)| ns != Namespace::Html)
    }

    fn switch_tokenizer(&mut self, state: State) {
        self.pending_tokenizer_state = Some(state);
    }

    fn parse_error(&mut self, message: &'static str) {
        self.sink.parse_error(message);
    }

    // ------------------------------------------------------------------
    // Element records
    // ------------------------------------------------------------------

    fn rec(&self, id: RecId) -> &Rec<S::Handle> {
        &self.recs[id.index as usize]
    }

    fn rec_mut(&mut self, id: RecId) -> &mut Rec<S::Handle> {
        &mut self.recs[id.index as usize]
    }

    fn is_live(&self, id: RecId) -> bool {
        self.recs
            .get(id.index as usize)
            .is_some_and(|r| r.generation == id.generation && r.handle.is_some())
    }

    fn handle(&self, id: RecId) -> S::Handle {
        self.rec(id).handle.clone().expect("live element record")
    }

    fn is_html(&self, id: RecId, name: Atom) -> bool {
        let r = self.rec(id);
        r.ns == Namespace::Html && r.name == name
    }

    fn is_html_one_of(&self, id: RecId, names: &[Atom]) -> bool {
        let r = self.rec(id);
        r.ns == Namespace::Html && names.contains(&r.name)
    }

    fn alloc_rec(&mut self, handle: S::Handle, ns: Namespace, name: Atom, flags: u8) -> RecId {
        if let Some(index) = self.free_recs.pop() {
            let rec = &mut self.recs[index as usize];
            rec.handle = Some(handle);
            rec.ns = ns;
            rec.name = name;
            rec.flags = flags;
            rec.on_stack = false;
            rec.in_afe = false;
            rec.stack_index = NONE;
            return RecId {
                index,
                generation: rec.generation,
            };
        }
        let index = u32::try_from(self.recs.len()).expect("fewer than 2^32 live elements");
        self.recs.push(Rec {
            handle: Some(handle),
            generation: 0,
            ns,
            name,
            flags,
            on_stack: false,
            in_afe: false,
            stack_index: NONE,
        });
        RecId {
            index,
            generation: 0,
        }
    }

    /// Frees a record once nothing in the parser refers to it any more.
    fn maybe_release(&mut self, id: RecId) {
        if !self.is_live(id) || self.head == Some(id) || self.form == Some(id) {
            return;
        }
        let rec = self.rec_mut(id);
        if rec.on_stack || rec.in_afe {
            return;
        }
        rec.handle = None;
        rec.generation = rec.generation.wrapping_add(1);
        self.free_recs.push(id.index);
    }

    fn set_form(&mut self, form: Option<RecId>) {
        let old = std::mem::replace(&mut self.form, form);
        self.form_handle = None;
        if let Some(old) = old
            && Some(old) != form
        {
            self.maybe_release(old);
        }
    }

    // ------------------------------------------------------------------
    // Stack of open elements
    // ------------------------------------------------------------------

    fn current(&self) -> Option<RecId> {
        self.stack.last().map(|e| e.rec)
    }

    fn current_is(&self, name: Atom) -> bool {
        self.current().is_some_and(|c| self.is_html(c, name))
    }

    fn current_is_one_of(&self, names: &[Atom]) -> bool {
        self.current()
            .is_some_and(|c| self.is_html_one_of(c, names))
    }

    fn push(&mut self, id: RecId) {
        let index = u32::try_from(self.stack.len()).unwrap_or(NONE - 1);
        let (ns, name, flags) = {
            let r = self.rec_mut(id);
            r.on_stack = true;
            r.stack_index = index;
            (r.ns, r.name, r.flags)
        };
        let mut bounds = self.stack.last().map_or([NONE; SCOPE_KINDS], |e| e.bounds);
        let kinds = [
            F_SCOPE,
            F_LIST_ITEM_SCOPE,
            F_BUTTON_SCOPE,
            F_TABLE_SCOPE,
            F_SPECIAL,
        ];
        for (bound, flag) in bounds.iter_mut().zip(kinds) {
            if flags & flag != 0 {
                *bound = index;
            }
        }
        let mut prev_same = NONE;
        if ns == Namespace::Html {
            let slot = name.0 as usize;
            if slot >= self.last_by_name.len() {
                self.last_by_name
                    .resize(self.atoms.len().max(slot + 1), NONE);
            }
            prev_same = std::mem::replace(&mut self.last_by_name[slot], index);
        }
        self.stack.push(Entry {
            rec: id,
            prev_same,
            bounds,
        });
    }

    /// Pops the current node.
    fn pop(&mut self) -> Option<RecId> {
        let entry = self.stack.pop()?;
        let (ns, name, handle) = {
            let r = self.rec_mut(entry.rec);
            r.on_stack = false;
            (r.ns, r.name, r.handle.clone())
        };
        if ns == Namespace::Html
            && let Some(slot) = self.last_by_name.get_mut(name.0 as usize)
        {
            *slot = entry.prev_same;
        }
        if let Some(handle) = handle {
            self.sink.element_popped(&handle);
        }
        self.maybe_release(entry.rec);
        Some(entry.rec)
    }

    /// Pops elements until an HTML element named one of `names` was popped.
    fn pop_until_one_of(&mut self, names: &[Atom]) {
        while let Some(current) = self.current() {
            let hit = self.is_html_one_of(current, names);
            self.pop();
            if hit {
                break;
            }
        }
    }

    fn pop_until(&mut self, name: Atom) {
        self.pop_until_one_of(&[name]);
    }

    fn pop_until_rec(&mut self, id: RecId) {
        while let Some(current) = self.current() {
            self.pop();
            if current == id {
                break;
            }
        }
    }

    /// Random-access edit of the stack from index `from` upwards: the
    /// entries above `from` are logically popped (restoring the per-name
    /// index), edited by `edit`, and pushed again. Costs O(depth - from).
    fn edit_stack_from(&mut self, from: usize, edit: impl FnOnce(&mut Vec<Entry>)) {
        let from = from.min(self.stack.len());
        let mut tail = self.stack.split_off(from);
        for e in tail.iter().rev() {
            let (ns, name) = {
                let r = self.rec(e.rec);
                (r.ns, r.name)
            };
            if ns == Namespace::Html
                && let Some(slot) = self.last_by_name.get_mut(name.0 as usize)
            {
                *slot = e.prev_same;
            }
        }
        edit(&mut tail);
        for e in tail {
            self.push(e.rec);
        }
    }

    fn stack_position(&self, id: RecId) -> Option<usize> {
        if !self.on_stack(id) {
            return None;
        }
        let i = self.rec(id).stack_index as usize;
        if self.stack.get(i).is_some_and(|e| e.rec == id) {
            Some(i)
        } else {
            self.stack.iter().rposition(|e| e.rec == id)
        }
    }

    /// Removes `id` from the stack of open elements wherever it is.
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#remove-an-element-from-the-stack-of-open-elements>
    fn remove_from_stack(&mut self, id: RecId) {
        let Some(pos) = self.stack_position(id) else {
            return;
        };
        if pos + 1 == self.stack.len() {
            self.pop();
            return;
        }
        self.edit_stack_from(pos, |tail| {
            tail.remove(0);
        });
        let handle = {
            let r = self.rec_mut(id);
            r.on_stack = false;
            r.handle.clone()
        };
        if let Some(handle) = handle {
            self.sink.element_popped(&handle);
        }
        self.maybe_release(id);
    }

    fn last_index_of(&self, name: Atom) -> Option<usize> {
        match self.last_by_name.get(name.0 as usize) {
            Some(&i) if i != NONE => Some(i as usize),
            _ => None,
        }
    }

    fn has_template_on_stack(&self) -> bool {
        self.last_index_of(TEMPLATE).is_some()
    }

    fn boundary(&self, scope: Scope) -> u32 {
        self.stack.last().map_or(NONE, |e| e.bounds[scope as usize])
    }

    /// "Has an element in scope" for an HTML element named `name`.
    fn in_scope(&self, name: Atom, scope: Scope) -> bool {
        match self.last_index_of(name) {
            Some(i) => {
                let b = self.boundary(scope);
                b == NONE || i as u32 >= b
            }
            None => false,
        }
    }

    fn in_scope_any(&self, names: &[Atom], scope: Scope) -> bool {
        names.iter().any(|&n| self.in_scope(n, scope))
    }

    /// "Has a particular element in scope" for a specific node.
    fn rec_in_scope(&self, id: RecId, scope: Scope) -> bool {
        match self.stack_position(id) {
            Some(i) => {
                let b = self.boundary(scope);
                b == NONE || i as u32 >= b
            }
            None => false,
        }
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#generate-implied-end-tags>
    fn generate_implied_end_tags(&mut self, except: Option<Atom>) {
        const IMPLIED: &[Atom] = &[DD, DT, LI, OPTGROUP, OPTION, P, RB, RP, RT, RTC];
        while let Some(current) = self.current() {
            let r = self.rec(current);
            if r.ns != Namespace::Html || !IMPLIED.contains(&r.name) || Some(r.name) == except {
                break;
            }
            self.pop();
        }
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#generate-all-implied-end-tags-thoroughly>
    fn generate_all_implied_end_tags_thoroughly(&mut self) {
        const IMPLIED: &[Atom] = &[
            CAPTION, COLGROUP, DD, DT, LI, OPTGROUP, OPTION, P, RB, RP, RT, RTC, TBODY, TD, TFOOT,
            TH, THEAD, TR,
        ];
        while self.current_is_one_of(IMPLIED) {
            self.pop();
        }
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#reset-the-insertion-mode-appropriately>
    fn reset_insertion_mode(&mut self) {
        for i in (0..self.stack.len()).rev() {
            let last = i == 0;
            let (ns, name) = if last && let Some((ns, name, _)) = self.context {
                (ns, name)
            } else {
                let r = self.rec(self.stack[i].rec);
                (r.ns, r.name)
            };
            if ns != Namespace::Html {
                if last {
                    self.mode = InsertionMode::InBody;
                    return;
                }
                continue;
            }
            let mode = match name {
                TD | TH if !last => Some(InsertionMode::InCell),
                TR => Some(InsertionMode::InRow),
                TBODY | THEAD | TFOOT => Some(InsertionMode::InTableBody),
                CAPTION => Some(InsertionMode::InCaption),
                COLGROUP => Some(InsertionMode::InColumnGroup),
                TABLE => Some(InsertionMode::InTable),
                TEMPLATE => Some(*self.template_modes.last().unwrap_or(&InsertionMode::InBody)),
                HEAD if !last => Some(InsertionMode::InHead),
                BODY => Some(InsertionMode::InBody),
                FRAMESET => Some(InsertionMode::InFrameset),
                HTML => Some(if self.head.is_none() {
                    InsertionMode::BeforeHead
                } else {
                    InsertionMode::AfterHead
                }),
                _ => None,
            };
            if let Some(mode) = mode {
                self.mode = mode;
                return;
            }
            if last {
                self.mode = InsertionMode::InBody;
                return;
            }
        }
        self.mode = InsertionMode::InBody;
    }

    // ------------------------------------------------------------------
    // Creating and inserting nodes
    // ------------------------------------------------------------------

    /// <https://html.spec.whatwg.org/multipage/parsing.html#appropriate-place-for-inserting-a-node>
    fn appropriate_place(&mut self, override_target: Option<RecId>) -> Loc<S::Handle> {
        let Some(mut target) = override_target.or_else(|| self.current()) else {
            return Loc {
                parent: self.doc.clone(),
                reference: None,
            };
        };
        if self.foster_parenting && self.is_html_one_of(target, &[TABLE, TBODY, TFOOT, THEAD, TR]) {
            let last_template = self.last_index_of(TEMPLATE);
            let last_table = self.last_index_of(TABLE);
            match (last_template, last_table) {
                (None, None) => {
                    let html = self.stack[0].rec;
                    return Loc {
                        parent: self.handle(html),
                        reference: None,
                    };
                }
                (Some(t), tb) if tb.is_none_or(|tb| t > tb) => {
                    target = self.stack[t].rec;
                }
                (_, Some(tb)) => {
                    let table = self.handle(self.stack[tb].rec);
                    if let Some(parent) = self.sink.parent(&table) {
                        return Loc {
                            parent,
                            reference: Some(table),
                        };
                    }
                    target = self.stack[tb.saturating_sub(1)].rec;
                }
                // Unreachable: covered by the arms above.
                (Some(_), None) => {}
            }
        }
        let handle = self.handle(target);
        if self.is_html(target, TEMPLATE) {
            Loc {
                parent: self.sink.template_contents(&handle),
                reference: None,
            }
        } else {
            Loc {
                parent: handle,
                reference: None,
            }
        }
    }

    /// Creates an element (not inserted) and its record.
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#create-an-element-for-the-token>
    fn create_element(
        &mut self,
        ns: Namespace,
        local_name: String,
        attributes: Vec<NsAttribute>,
    ) -> RecId {
        let name = self.atoms.intern(&local_name);
        let html_ip = ns == Namespace::MathMl
            && name == ANNOTATION_XML
            && annotation_xml_is_html_ip(&attributes);
        let flags = element_flags(ns, name, html_ip);
        let handle = self.sink.create_element(
            ElementName {
                namespace: ns,
                local_name,
            },
            attributes,
        );
        self.alloc_rec(handle, ns, name, flags)
    }

    fn create_html_element(&mut self, tag: &Tag) -> RecId {
        let attributes = tag
            .attributes
            .iter()
            .map(|a| NsAttribute::plain(a.name.clone(), a.value.clone()))
            .collect();
        let id = self.create_element(Namespace::Html, tag.name.clone(), attributes);
        self.note_duplicates(tag, id);
        id
    }

    fn note_duplicates(&mut self, tag: &Tag, id: RecId) {
        if tag.duplicate_attributes {
            let handle = self.handle(id);
            self.sink.had_duplicate_attributes(&handle);
        }
    }

    fn insert_at(&mut self, loc: &Loc<S::Handle>, id: RecId) {
        let handle = self.handle(id);
        self.sink
            .insert(&loc.parent, loc.reference.as_ref(), &handle);
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#insert-an-html-element>
    fn insert_html_element(&mut self, tag: &Tag) -> RecId {
        let loc = self.appropriate_place(None);
        let id = self.create_html_element(tag);
        self.insert_at(&loc, id);
        self.push(id);
        id
    }

    /// Inserts the element for a `template` start tag: a declarative
    /// shadow root (`shadowrootmode`) is attached to the adjusted current
    /// node when the sink allows it, and the template is then only pushed
    /// on the stack (its contents are the shadow root).
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-inhead>
    fn insert_template_element(&mut self, tag: &Tag) -> RecId {
        let mode = tag.attribute("shadowrootmode").map(str::to_ascii_lowercase);
        let closed = match mode.as_deref() {
            Some("open") => false,
            Some("closed") => true,
            _ => return self.insert_html_element(tag),
        };
        let Some(host) = self.current().filter(|_| self.stack.len() > 1) else {
            return self.insert_html_element(tag);
        };
        let host = self.handle(host);
        let loc = self.appropriate_place(None);
        let id = self.create_html_element(tag);
        let template = self.handle(id);
        let options = DeclarativeShadowRoot {
            closed,
            clonable: tag.attribute("shadowrootclonable").is_some(),
            serializable: tag.attribute("shadowrootserializable").is_some(),
            delegates_focus: tag.attribute("shadowrootdelegatesfocus").is_some(),
        };
        if !self
            .sink
            .attach_declarative_shadow_root(&host, &template, options)
        {
            self.insert_at(&loc, id);
        }
        self.push(id);
        id
    }

    /// Inserts an HTML element for a start tag with no attributes.
    fn insert_phantom(&mut self, name: &str) -> RecId {
        let tag = Tag {
            name: name.to_owned(),
            ..Tag::default()
        };
        self.insert_html_element(&tag)
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#insert-a-foreign-element>
    ///
    /// Applies the attribute (and SVG tag name) adjustments for `ns`.
    fn insert_foreign_element(&mut self, tag: &Tag, ns: Namespace) -> RecId {
        let local_name = if ns == Namespace::Svg {
            names::adjust_svg_tag_name(&tag.name).map_or_else(|| tag.name.clone(), str::to_owned)
        } else {
            tag.name.clone()
        };
        let attributes = tag
            .attributes
            .iter()
            .map(|a| adjust_foreign_attribute(ns, &a.name, &a.value))
            .collect();
        let loc = self.appropriate_place(None);
        let id = self.create_element(ns, local_name, attributes);
        self.note_duplicates(tag, id);
        self.insert_at(&loc, id);
        self.push(id);
        id
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#insert-a-character>
    fn insert_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let loc = self.appropriate_place(None);
        if loc.parent == self.doc {
            return;
        }
        self.sink
            .insert_text(&loc.parent, loc.reference.as_ref(), text);
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#insert-a-comment>
    fn insert_comment(&mut self, data: String, loc: Option<Loc<S::Handle>>) {
        let loc = loc.unwrap_or_else(|| self.appropriate_place(None));
        let node = self.sink.create_comment(data);
        self.sink.insert(&loc.parent, loc.reference.as_ref(), &node);
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#insert-a-processing-instruction>
    fn insert_processing_instruction(
        &mut self,
        target: String,
        data: String,
        loc: Option<Loc<S::Handle>>,
    ) {
        let loc = loc.unwrap_or_else(|| self.appropriate_place(None));
        let node = self.sink.create_processing_instruction(target, data);
        self.sink.insert(&loc.parent, loc.reference.as_ref(), &node);
    }

    fn document_loc(&self) -> Loc<S::Handle> {
        Loc {
            parent: self.doc.clone(),
            reference: None,
        }
    }

    fn html_element_loc(&self) -> Loc<S::Handle> {
        match self.stack.first() {
            Some(e) => Loc {
                parent: self.handle(e.rec),
                reference: None,
            },
            None => self.document_loc(),
        }
    }

    // ------------------------------------------------------------------
    // List of active formatting elements
    // ------------------------------------------------------------------

    fn afe_rec(&self, i: usize) -> Option<RecId> {
        match self.afe.get(i) {
            Some(Afe::Element { rec, .. }) => Some(*rec),
            _ => None,
        }
    }

    fn afe_position(&self, id: RecId) -> Option<usize> {
        self.afe
            .iter()
            .rposition(|e| matches!(e, Afe::Element { rec, .. } if *rec == id))
    }

    /// Index of the segment containing position `i` of the list.
    fn afe_segment_of(&self, i: usize) -> usize {
        self.afe_markers.partition_point(|&m| m < i)
    }

    fn afe_count(&mut self, segment: usize, sig: u64, name: &str, add: bool) {
        let Some(seg) = self.afe_segments.get_mut(segment) else {
            return;
        };
        let update = |n: &mut u32| {
            if add {
                *n += 1;
            } else {
                *n = n.saturating_sub(1);
            }
        };
        update(seg.sigs.entry(sig).or_insert(0));
        if let Some(n) = seg.names.get_mut(name) {
            update(n);
        } else if add {
            seg.names.insert(name.to_owned(), 1);
        }
    }

    fn afe_remove_at(&mut self, i: usize) {
        let segment = self.afe_segment_of(i);
        match self.afe.remove(i) {
            Afe::Element { rec, tag, sig } => {
                self.afe_count(segment, sig, &tag.name, false);
                for m in &mut self.afe_markers {
                    if *m > i {
                        *m -= 1;
                    }
                }
                self.rec_mut(rec).in_afe = false;
                self.maybe_release(rec);
            }
            Afe::Marker => {
                // Not reached by the algorithms (markers are only removed by
                // clearing up to the last marker); keep the bookkeeping sane.
                self.afe_markers.retain(|&m| m != i);
                for m in &mut self.afe_markers {
                    if *m > i {
                        *m -= 1;
                    }
                }
                if self.afe_segments.len() > 1 {
                    let merged = self.afe_segments.remove(segment + 1);
                    let seg = &mut self.afe_segments[segment];
                    for (k, v) in merged.sigs {
                        *seg.sigs.entry(k).or_insert(0) += v;
                    }
                    for (k, v) in merged.names {
                        *seg.names.entry(k).or_insert(0) += v;
                    }
                }
            }
        }
    }

    /// Inserts an element entry at position `i`.
    fn afe_insert(&mut self, i: usize, rec: RecId, tag: Tag) {
        let sig = tag_signature(&tag);
        let segment = self.afe_segment_of(i);
        self.afe_count(segment, sig, &tag.name, true);
        for m in &mut self.afe_markers {
            if *m >= i {
                *m += 1;
            }
        }
        self.rec_mut(rec).in_afe = true;
        self.afe.insert(i, Afe::Element { rec, tag, sig });
    }

    fn afe_remove(&mut self, id: RecId) {
        if let Some(i) = self.afe_position(id) {
            self.afe_remove_at(i);
        }
    }

    fn afe_contains(&self, id: RecId) -> bool {
        self.is_live(id) && self.rec(id).in_afe
    }

    fn on_stack(&self, id: RecId) -> bool {
        self.is_live(id) && self.rec(id).on_stack
    }

    fn push_marker(&mut self) {
        self.afe_markers.push(self.afe.len());
        self.afe.push(Afe::Marker);
        self.afe_segments.push(AfeSegment::default());
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#push-onto-the-list-of-active-formatting-elements>
    fn push_formatting(&mut self, id: RecId, tag: &Tag) {
        // Noah's Ark: at most three identical entries after the last marker.
        // The invariant keeps at most three, so the scan stops at the third
        // match; it only runs when the signature count says it may match.
        let sig = tag_signature(tag);
        let may_match = self
            .afe_segments
            .last()
            .and_then(|s| s.sigs.get(&sig))
            .is_some_and(|&n| n >= 3);
        if may_match {
            let mut count = 0;
            let mut found = None;
            for i in (0..self.afe.len()).rev() {
                match &self.afe[i] {
                    Afe::Marker => break,
                    Afe::Element {
                        tag: other, sig: s, ..
                    } => {
                        if *s == sig && other.name == tag.name && same_attributes(other, tag) {
                            count += 1;
                            if count == 3 {
                                found = Some(i);
                                break;
                            }
                        }
                    }
                }
            }
            if let Some(i) = found {
                self.afe_remove_at(i);
            }
        }
        let end = self.afe.len();
        self.afe_insert(end, id, tag.clone());
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#reconstruct-the-active-formatting-elements>
    fn reconstruct_formatting(&mut self) {
        let Some(last) = self.afe.len().checked_sub(1) else {
            return;
        };
        match self.afe_rec(last) {
            None => return,
            Some(r) if self.on_stack(r) => return,
            Some(_) => {}
        }
        let mut i = last;
        while i > 0 {
            match self.afe_rec(i - 1) {
                None => break,
                Some(r) if self.on_stack(r) => break,
                Some(_) => i -= 1,
            }
        }
        for j in i..=last {
            let Afe::Element { rec: old, tag, sig } = self.afe[j].clone() else {
                continue;
            };
            let new = self.insert_html_element(&tag);
            self.rec_mut(new).in_afe = true;
            self.afe[j] = Afe::Element { rec: new, tag, sig };
            self.rec_mut(old).in_afe = false;
            self.maybe_release(old);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#clear-the-list-of-active-formatting-elements-up-to-the-last-marker>
    fn clear_formatting_to_last_marker(&mut self) {
        while let Some(entry) = self.afe.pop() {
            match entry {
                Afe::Marker => break,
                Afe::Element { rec, .. } => {
                    self.rec_mut(rec).in_afe = false;
                    self.maybe_release(rec);
                }
            }
        }
        self.afe_markers.pop();
        if self.afe_segments.len() > 1 {
            self.afe_segments.pop();
        } else {
            self.afe_segments[0] = AfeSegment::default();
        }
    }

    /// The last element named `name` in the list after the last marker.
    fn formatting_after_last_marker(&self, name: &str) -> Option<RecId> {
        let present = self
            .afe_segments
            .last()
            .and_then(|s| s.names.get(name))
            .is_some_and(|&n| n > 0);
        if !present {
            return None;
        }
        for entry in self.afe.iter().rev() {
            match entry {
                Afe::Marker => return None,
                Afe::Element { rec, tag, .. } if tag.name == name => return Some(*rec),
                Afe::Element { .. } => {}
            }
        }
        None
    }

    /// The adoption agency algorithm. Returns false if the caller must act
    /// as described in "any other end tag".
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#adoption-agency-algorithm>
    fn adoption_agency(&mut self, subject: &str) -> bool {
        if let Some(current) = self.current() {
            let r = self.rec(current);
            if r.ns == Namespace::Html && self.atoms.name(r.name) == subject && !r.in_afe {
                self.pop();
                return true;
            }
        }
        for _ in 0..8 {
            let Some(formatting) = self.formatting_after_last_marker(subject) else {
                return false;
            };
            let Some(fe_pos) = self.stack_position(formatting) else {
                self.parse_error("formatting element not open");
                self.afe_remove(formatting);
                return true;
            };
            if !self.rec_in_scope(formatting, Scope::Default) {
                self.parse_error("formatting element not in scope");
                return true;
            }
            if fe_pos + 1 != self.stack.len() {
                self.parse_error("formatting element not current node");
            }
            let furthest_block = self.stack[fe_pos + 1..]
                .iter()
                .find(|e| self.rec(e.rec).flags & F_SPECIAL != 0)
                .map(|e| e.rec);
            let Some(furthest_block) = furthest_block else {
                self.pop_until_rec(formatting);
                self.afe_remove(formatting);
                return true;
            };
            let common_ancestor = self.stack[fe_pos.saturating_sub(1)].rec;
            let mut bookmark = self.afe_position(formatting).unwrap_or(self.afe.len());
            let mut node_pos = self.stack_position(furthest_block).unwrap_or(fe_pos + 1);
            let mut last_node = furthest_block;
            let mut inner = 0;
            let mut bookmark_moved = false;
            // Elements removed from the stack by the inner loop, highest
            // position first; compacted in one pass after the loop.
            let mut removed: Vec<(usize, RecId)> = Vec::new();
            loop {
                inner += 1;
                node_pos -= 1;
                let node = self.stack[node_pos].rec;
                if node == formatting {
                    break;
                }
                if inner > 3
                    && let Some(i) = self.afe_position(node)
                {
                    self.afe_remove_at(i);
                    if i < bookmark {
                        bookmark -= 1;
                    }
                }
                let Some(afe_index) = self.afe_position(node) else {
                    let handle = {
                        let r = self.rec_mut(node);
                        r.on_stack = false;
                        r.handle.clone()
                    };
                    if let Some(handle) = handle {
                        self.sink.element_popped(&handle);
                    }
                    removed.push((node_pos, node));
                    continue;
                };
                // Replace `node` by a new element for its token.
                let Afe::Element { tag, sig, .. } = self.afe[afe_index].clone() else {
                    continue;
                };
                let new = self.create_html_element(&tag);
                self.afe[afe_index] = Afe::Element { rec: new, tag, sig };
                self.rec_mut(new).in_afe = true;
                self.rec_mut(new).on_stack = true;
                self.rec_mut(new).stack_index = node_pos as u32;
                self.stack[node_pos].rec = new;
                {
                    let old = self.rec_mut(node);
                    old.in_afe = false;
                    old.on_stack = false;
                }
                let old_handle = self.handle(node);
                self.sink.element_popped(&old_handle);
                self.maybe_release(node);
                if !bookmark_moved {
                    bookmark = afe_index + 1;
                    bookmark_moved = true;
                }
                let new_handle = self.handle(new);
                let last_handle = self.handle(last_node);
                self.sink.insert(&new_handle, None, &last_handle);
                last_node = new;
            }
            if let Some(&(lowest, _)) = removed.last() {
                let mut drop_mask = vec![false; self.stack.len() - lowest];
                for &(pos, _) in &removed {
                    drop_mask[pos - lowest] = true;
                }
                self.edit_stack_from(lowest, |tail| {
                    let mut i = 0;
                    tail.retain(|_| {
                        let keep = !drop_mask[i];
                        i += 1;
                        keep
                    });
                });
                for (_, rec) in removed {
                    self.maybe_release(rec);
                }
            }
            let loc = self.appropriate_place(Some(common_ancestor));
            let last_handle = self.handle(last_node);
            self.sink
                .insert(&loc.parent, loc.reference.as_ref(), &last_handle);

            let Some(fe_afe) = self.afe_position(formatting) else {
                return true;
            };
            let Afe::Element { tag, .. } = self.afe[fe_afe].clone() else {
                return true;
            };
            let new = self.create_html_element(&tag);
            let fb_handle = self.handle(furthest_block);
            let new_handle = self.handle(new);
            self.sink.reparent_children(&fb_handle, &new_handle);
            self.sink.insert(&fb_handle, None, &new_handle);

            self.afe_remove_at(fe_afe);
            if fe_afe < bookmark {
                bookmark -= 1;
            }
            let bookmark = bookmark.min(self.afe.len());
            self.afe_insert(bookmark, new, tag);

            // Remove the formatting element and insert the new element
            // immediately below the furthest block, in one stack edit.
            let fe_pos = self.stack_position(formatting).unwrap_or(fe_pos);
            self.edit_stack_from(fe_pos, |tail| {
                if tail.first().is_some_and(|e| e.rec == formatting) {
                    tail.remove(0);
                }
                let at = tail
                    .iter()
                    .position(|e| e.rec == furthest_block)
                    .map_or(tail.len(), |i| i + 1);
                tail.insert(
                    at,
                    Entry {
                        rec: new,
                        prev_same: NONE,
                        bounds: [NONE; SCOPE_KINDS],
                    },
                );
            });
            let handle = {
                let r = self.rec_mut(formatting);
                r.on_stack = false;
                r.handle.clone()
            };
            if let Some(handle) = handle {
                self.sink.element_popped(&handle);
            }
            self.maybe_release(formatting);
        }
        true
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#close-a-p-element>
    fn close_p_element(&mut self) {
        self.generate_implied_end_tags(Some(P));
        if !self.current_is(P) {
            self.parse_error("unexpected element when closing p");
        }
        self.pop_until(P);
    }

    fn close_p_if_in_button_scope(&mut self) {
        if self.in_scope(P, Scope::Button) {
            self.close_p_element();
        }
    }

    /// Stops parsing: pops everything off the stack of open elements.
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#stop-parsing>
    fn stop_parsing(&mut self) {
        while self.pop().is_some() {}
        self.stopped = true;
    }
}

/// Adjusts an attribute of a foreign (SVG/MathML) start tag: "adjust
/// MathML attributes", "adjust SVG attributes" and "adjust foreign
/// attributes".
fn adjust_foreign_attribute(ns: Namespace, name: &str, value: &str) -> NsAttribute {
    let foreign = match name {
        "xlink:actuate" | "xlink:arcrole" | "xlink:href" | "xlink:role" | "xlink:show"
        | "xlink:title" | "xlink:type" => Some((Some("xlink"), Namespace::XLink, &name[6..])),
        "xml:lang" | "xml:space" => Some((Some("xml"), Namespace::Xml, &name[4..])),
        "xmlns" => Some((None, Namespace::Xmlns, "xmlns")),
        "xmlns:xlink" => Some((Some("xmlns"), Namespace::Xmlns, "xlink")),
        _ => None,
    };
    if let Some((prefix, namespace, local)) = foreign {
        return NsAttribute {
            prefix,
            namespace: Some(namespace),
            local_name: local.to_owned(),
            value: value.to_owned(),
        };
    }
    let local = match ns {
        Namespace::MathMl if name == "definitionurl" => "definitionURL",
        Namespace::Svg => names::adjust_svg_attribute_name(name).unwrap_or(name),
        _ => name,
    };
    NsAttribute::plain(local, value)
}

/// Attribute set equality for the Noah's Ark clause (order-insensitive).
fn same_attributes(a: &Tag, b: &Tag) -> bool {
    a.attributes.len() == b.attributes.len()
        && a.attributes.iter().all(|x| {
            b.attributes
                .iter()
                .any(|y| y.name == x.name && y.value == x.value)
        })
}

impl<S: TreeSink> TokenSink for TreeBuilder<S> {
    fn process_token<E: ParseErrorSink>(
        &mut self,
        token: Token,
        tokenizer: &mut Tokenizer<E>,
    ) -> SinkResult {
        self.process(token);
        if let Some(state) = self.pending_tokenizer_state.take() {
            tokenizer.set_state(state);
        }
        tokenizer.set_foreign_content(self.adjusted_current_node_is_foreign());
        if self.opts.pause_on_scripts && self.pending_script.is_some() {
            SinkResult::Pause
        } else {
            SinkResult::Continue
        }
    }
}
