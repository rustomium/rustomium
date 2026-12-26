//! `@font-face` loading (requirement ENG-066).
//!
//! After a layout, [`WebFonts::wanted`] compares the document's
//! `@font-face` rules (from the stylist, with each rule's URL resolved
//! against the stylesheet it came from) with the text that was laid out:
//! a face is loaded only when its family is used by some text and, with a
//! `unicode-range`, when that text has a code point in the range. Sources
//! are tried in order: `local()` (an installed font), then `url()` sources
//! whose `format()` hint is supported, fetched as `font` destinations in
//! CORS mode (cross-origin fonts need `Access-Control-Allow-Origin`; the
//! network service enforces it) and decoded (WOFF, WOFF2, OpenType) off the
//! renderer thread. A loaded face is registered in the document's
//! [`FontContext`] and the document is restyled and relaid out.
//!
//! `font-display`: the text of `auto` and `block` faces asked for before the
//! first paint is not drawn for up to [`FONT_BLOCK_TIMEOUT`] (the block
//! period; then the fallback is shown and the face swaps in when it
//! arrives). They hold the first paint for [`BLOCKING_FONTS_TIMEOUT`] at
//! most, `swap`, `fallback` and `optional` faces for
//! [`FIRST_FONTS_TIMEOUT`].
//!
//! Before the first layout, the text comes from the styled document
//! ([`WebFonts::styled_text`]): fonts that arrive soon (from a cache) save
//! laying the document out with fallback fonts first, and loading those.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use rustomium_dom::{Dom, Namespace, NodeData, NodeId};
use rustomium_layout::{Fragment, FragmentList, FragmentTree};
use rustomium_style::ComputedStyles;
use rustomium_style::computed::{
    ComputedValues, Content, ContentItem, Display, FontFamily, StyleLookup, TextTransform,
};
use rustomium_style::stylesheet::{FontFaceRule, FontFaceSource, UrlModifiers};
use rustomium_text::{FontContext, FontFormat, WebFontFace};
use rustomium_url::Url;

/// How long the text of `font-display: auto | block` faces is not drawn.
pub(crate) const FONT_BLOCK_TIMEOUT: Duration = Duration::from_millis(3000);
/// How long those faces may hold the first paint once they are asked for: a
/// font from a cache or a near server spares the page a frame without text.
pub(crate) const BLOCKING_FONTS_TIMEOUT: Duration = Duration::from_millis(100);
/// How long the other faces may hold the first paint, when they are found
/// before the first layout (within the "extremely small block period" CSS
/// Fonts 4 §4.9 gives `swap` and `fallback`).
pub(crate) const FIRST_FONTS_TIMEOUT: Duration = Duration::from_millis(50);
/// Most `@font-face` rules considered per document.
const MAX_FACES: usize = 256;
/// Distinct characters remembered per family (for `unicode-range`).
const MAX_CHARS_PER_FAMILY: usize = 8192;

/// `font-display`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FontDisplay {
    Auto,
    Block,
    Swap,
    Fallback,
    Optional,
}

impl FontDisplay {
    fn blocks(self) -> bool {
        matches!(self, FontDisplay::Auto | FontDisplay::Block)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    Idle,
    /// Fetching source `index` with resource key `key`.
    Loading {
        key: u64,
    },
    Loaded,
    Failed,
}

#[derive(Debug)]
struct Face {
    rule: FontFaceRule,
    base: Option<Url>,
    descriptors: WebFontFace,
    display: FontDisplay,
    /// A script's face (its number), which the script loads.
    script: Option<u32>,
    /// It was a script's: another one may take its place.
    free: bool,
    next_source: usize,
    status: Status,
}

/// A font fetch to start.
#[derive(Debug)]
pub(crate) struct FontRequest {
    /// The face (pass back to [`WebFonts::loaded`]).
    pub(crate) face: usize,
    /// Absolute URL.
    pub(crate) url: Url,
    /// How to request it.
    pub(crate) modifiers: UrlModifiers,
}

/// What [`WebFonts::wanted`] found.
#[derive(Debug, Default)]
pub(crate) struct Wanted {
    /// The fetches to start.
    pub(crate) requests: Vec<FontRequest>,
    /// Installed fonts were registered.
    pub(crate) registered: bool,
    /// The scripts' faces to load.
    pub(crate) scripts: Vec<u32>,
    /// `document.fonts` waits for the state of the faces.
    pub(crate) report: bool,
}

/// The web font state of one document.
#[derive(Debug, Default)]
pub(crate) struct WebFonts {
    faces: Vec<Face>,
    /// Known rules (deduplicated).
    index: HashMap<String, usize>,
    /// Font resource key → face.
    keys: HashMap<u64, usize>,
    /// The document's rules in order: their keys for `document.fonts` and
    /// their faces (`None`: not loaded, there are too many).
    rules: Vec<(String, Option<usize>)>,
    /// The keys of the rules a script wants loaded.
    forced: HashSet<String>,
    /// The mark of the fragment lists whose text these faces have seen
    /// (see [`WebFonts::unseen_text`]).
    mark: u32,
}

/// Families (lowercase) used by laid-out text, with their characters.
pub(crate) type UsedText = HashMap<String, HashSet<char>>;

fn descriptor(rule: &FontFaceRule, name: &str) -> Option<String> {
    rule.descriptors
        .iter()
        .rev()
        .find(|(n, _)| &**n == name)
        .map(|(_, v)| {
            rustomium_css_parser::serialize_component_values(v)
                .trim()
                .to_ascii_lowercase()
        })
}

/// Whether a rule names a family and a source.
pub(crate) fn usable(rule: &FontFaceRule) -> bool {
    rule.family.as_deref().is_some_and(|f| !f.trim().is_empty()) && !rule.sources.is_empty()
}

/// Parses the matching descriptors of a rule.
pub(crate) fn face_descriptors(rule: &FontFaceRule) -> (WebFontFace, FontDisplay) {
    let face = rustomium_bindings::fonts::web_font_face(rule);
    let display = match descriptor(rule, "font-display").as_deref() {
        Some("block") => FontDisplay::Block,
        Some("swap") => FontDisplay::Swap,
        Some("fallback") => FontDisplay::Fallback,
        Some("optional") => FontDisplay::Optional,
        _ => FontDisplay::Auto,
    };
    (face, display)
}

fn rule_key(rule: &FontFaceRule, base: Option<&Url>) -> String {
    format!(
        "{:?}|{:?}|{:?}",
        rule.family,
        rule.sources,
        base.map(Url::href)
    ) + &format!("{:?}", rule.descriptors.len())
        + &format!("{:?}", rule.unicode_range)
}

/// Adds the characters of `text`, shown with the values `style`, to its
/// families among `idle`.
fn add_text(out: &mut UsedText, idle: &HashSet<String>, style: &ComputedValues, text: &str) {
    for fam in style.font.family.iter() {
        if let FontFamily::Named(name) = fam {
            let name = name.to_lowercase();
            if !idle.contains(&name) {
                continue;
            }
            let set = out.entry(name).or_default();
            for c in text.chars() {
                if set.len() >= MAX_CHARS_PER_FAMILY {
                    break;
                }
                set.insert(c);
            }
        }
    }
}

impl WebFonts {
    /// Records the document's rules (with the base URL of the sheet each
    /// came from): all of them.
    pub(crate) fn add_rules(&mut self, rules: Vec<(FontFaceRule, Option<Url>)>) {
        self.rules.clear();
        for (rule, base) in rules {
            if !usable(&rule) {
                continue;
            }
            let name = rustomium_bindings::fonts::rule_key(&rule);
            let key = rule_key(&rule, base.as_ref());
            if let Some(&i) = self.index.get(&key) {
                self.rules.push((name, Some(i)));
                continue;
            }
            if self.faces.len() >= MAX_FACES {
                self.rules.push((name, None));
                continue;
            }
            self.rules.push((name, Some(self.faces.len())));
            let (descriptors, display) = face_descriptors(&rule);
            self.index.insert(key, self.faces.len());
            self.faces.push(Face {
                rule,
                base,
                descriptors,
                display,
                script: None,
                free: false,
                next_source: 0,
                status: Status::Idle,
            });
            // The new face has seen no text.
            self.mark = 0;
        }
    }

    /// The rule `key` is to be loaded, whether text needs it or not.
    pub(crate) fn force(&mut self, key: String) {
        self.forced.insert(key);
    }

    /// A script's face loads once text needs it (`None`: not any more).
    pub(crate) fn watch(&mut self, number: u32, face: Option<WebFontFace>) {
        // (Its place is taken by a later one.)
        if let Some(f) = self.faces.iter_mut().find(|f| f.script == Some(number)) {
            f.status = Status::Loaded;
            f.script = None;
            f.free = true;
        }
        let Some(descriptors) = face else { return };
        let face = Face {
            rule: FontFaceRule::default(),
            base: None,
            descriptors,
            display: FontDisplay::Swap,
            script: Some(number),
            free: false,
            next_source: 0,
            status: Status::Idle,
        };
        match self.faces.iter().position(|f| f.free) {
            Some(i) => self.faces[i] = face,
            None if self.faces.len() < MAX_FACES => self.faces.push(face),
            None => return,
        }
        self.mark = 0;
    }

    /// The text of `tree` in the families of the faces nothing asked for
    /// yet, without what an earlier call returned (since a rule was
    /// added): the lists of fragments looked through are marked
    /// ([`FragmentList::mark`]), and a layout shares those of unchanged
    /// subtrees with the previous one.
    pub(crate) fn unseen_text(&mut self, tree: &FragmentTree) -> UsedText {
        let mut out = UsedText::new();
        let idle = self.idle_families();
        if idle.is_empty() {
            return out;
        }
        if self.mark == 0 {
            static NEXT: AtomicU32 = AtomicU32::new(1);
            self.mark = NEXT.fetch_add(1, Ordering::Relaxed).max(1);
        }
        let mut stack: Vec<&FragmentList> = vec![&tree.root.children];
        while let Some(list) = stack.pop() {
            if list.mark(self.mark) {
                continue;
            }
            for f in list {
                let Fragment::Text(t) = f else {
                    stack.extend(f.child_list());
                    continue;
                };
                add_text(&mut out, &idle, &t.style, &t.text);
            }
        }
        out
    }

    /// The (lowercase) families of the faces nothing asked for yet.
    fn idle_families(&self) -> HashSet<String> {
        self.faces
            .iter()
            .filter(|f| f.status == Status::Idle)
            .map(|f| f.descriptors.family.trim().to_lowercase())
            .collect()
    }

    /// The text of the document in the families of the faces nothing asked
    /// for yet, as styled: what a layout surely shows. (Not form controls',
    /// counters', markers', and that inside `<svg>`: a layout tells.)
    pub(crate) fn styled_text(
        &self,
        dom: &Dom,
        document: NodeId,
        styles: &ComputedStyles,
    ) -> UsedText {
        let mut out = UsedText::new();
        let idle = self.idle_families();
        if idle.is_empty() {
            return out;
        }
        let mut stack: Vec<NodeId> = dom.document_element(document).into_iter().collect();
        while let Some(n) = stack.pop() {
            let (Some(e), Some(s)) = (dom.element(n), styles.element_styles(n)) else {
                continue;
            };
            if s.primary.display == Display::None
                || e.namespace != Some(Namespace::Html)
                || matches!(
                    &*e.local_name,
                    "select"
                        | "textarea"
                        | "input"
                        | "iframe"
                        | "object"
                        | "canvas"
                        | "video"
                        | "audio"
                        | "img"
                        | "details"
                        | "noscript"
                )
                || s.primary.content_visibility != Default::default()
            {
                continue;
            }
            for pseudo in [&s.before, &s.after].into_iter().flatten() {
                if let Content::Items(items) = &pseudo.content {
                    for i in items.iter() {
                        if let ContentItem::String(t) | ContentItem::Attr(t) = i {
                            add_text(&mut out, &idle, pseudo, t);
                        }
                    }
                }
            }
            for c in dom.flat_children(n) {
                match dom.data(c) {
                    NodeData::Text(t) => {
                        // (`text-transform` shows other characters.)
                        if !t.trim().is_empty() && s.primary.text_transform == TextTransform::None {
                            add_text(&mut out, &idle, &s.primary, t);
                        }
                    }
                    NodeData::Element(_) => stack.push(c),
                    _ => {}
                }
            }
        }
        out
    }

    /// The fetches for the faces the text `used` needs. `local()` sources
    /// are registered right away (then `registered` is set).
    pub(crate) fn wanted(&mut self, used: &UsedText, fonts: &mut FontContext) -> Wanted {
        let mut out = Wanted::default();
        let mut forced: HashSet<usize> = HashSet::new();
        if !self.forced.is_empty() {
            for (key, face) in &self.rules {
                if self.forced.contains(key) {
                    forced.extend(*face);
                    out.report = true;
                }
            }
            let rules = &self.rules;
            self.forced.retain(|k| !rules.iter().any(|(r, _)| r == k));
        }
        for i in 0..self.faces.len() {
            let face = &self.faces[i];
            if face.status != Status::Idle {
                continue;
            }
            let family = face.descriptors.family.trim().to_lowercase();
            let needed = forced.contains(&i)
                || used.get(&family).is_some_and(|chars| {
                    face.descriptors.unicode_range.is_empty()
                        || chars.iter().any(|&c| face.descriptors.covers(c))
                });
            if !needed {
                continue;
            }
            if let Some(number) = face.script {
                self.faces[i].status = Status::Loaded;
                out.scripts.push(number);
                continue;
            }
            match self.next_source(i, fonts) {
                Some(Ok(r)) => out.requests.push(r),
                Some(Err(())) => out.registered = true,
                None => {}
            }
        }
        out
    }

    /// Advances face `i` to its next usable source: `Some(Ok(request))` to
    /// fetch, `Some(Err(()))` if a `local()` font was registered, `None` if
    /// no source is left.
    fn next_source(
        &mut self,
        i: usize,
        fonts: &mut FontContext,
    ) -> Option<Result<FontRequest, ()>> {
        let face = &mut self.faces[i];
        while let Some(source) = face.rule.sources.get(face.next_source).cloned() {
            face.next_source += 1;
            match source {
                FontFaceSource::Local(name) => {
                    if fonts.register_local_font(&name, &face.descriptors) {
                        face.status = Status::Loaded;
                        return Some(Err(()));
                    }
                }
                FontFaceSource::Url {
                    url,
                    format,
                    modifiers,
                } => {
                    if format
                        .as_deref()
                        .is_some_and(|f| !FontFormat::supported_hint(f))
                    {
                        continue;
                    }
                    let resolved = match &face.base {
                        Some(b) => b.join(url.trim()),
                        None => Url::parse(url.trim()),
                    };
                    let Ok(resolved) = resolved else { continue };
                    face.status = Status::Loading { key: u64::MAX };
                    return Some(Ok(FontRequest {
                        face: i,
                        url: resolved,
                        modifiers,
                    }));
                }
            }
        }
        face.status = Status::Failed;
        None
    }

    /// Associates a started fetch with its face.
    pub(crate) fn started(&mut self, face: usize, key: u64) {
        if let Some(f) = self.faces.get_mut(face) {
            f.status = Status::Loading { key };
            self.keys.insert(key, face);
        }
    }

    /// Whether `key` is a font fetch.
    pub(crate) fn owns(&self, key: u64) -> bool {
        self.keys.contains_key(&key)
    }

    /// A font fetch finished: registers the face (`Ok(data)`) or moves on
    /// to the next source. Returns whether a face was registered and the
    /// next fetch, if any.
    pub(crate) fn loaded(
        &mut self,
        key: u64,
        data: Result<Arc<Vec<u8>>, String>,
        fonts: &mut FontContext,
    ) -> (bool, Option<FontRequest>) {
        let Some(i) = self.keys.remove(&key) else {
            return (false, None);
        };
        if let Ok(bytes) = &data {
            let face = &mut self.faces[i];
            match fonts.register_web_font(bytes, &face.descriptors) {
                Ok(()) => {
                    face.status = Status::Loaded;
                    return (true, None);
                }
                Err(e) => {
                    if std::env::var_os("RUSTOMIUM_TRACE_RENDERER").is_some() {
                        eprintln!(
                            "rustomium-renderer: web font '{}' rejected: {e}",
                            face.descriptors.family
                        );
                    }
                }
            }
        }
        match self.next_source(i, fonts) {
            Some(Ok(r)) => (false, Some(r)),
            Some(Err(())) => (true, None),
            None => (false, None),
        }
    }

    /// Whether a face that blocks rendering (`font-display: auto | block`)
    /// is still loading.
    pub(crate) fn blocking(&self) -> bool {
        self.faces
            .iter()
            .any(|f| f.display.blocks() && matches!(f.status, Status::Loading { .. }))
    }

    /// The families (lowercase) of the faces [`WebFonts::blocking`] is about.
    pub(crate) fn blocking_families(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .faces
            .iter()
            .filter(|f| f.display.blocks() && matches!(f.status, Status::Loading { .. }))
            .map(|f| f.descriptors.family.trim().to_lowercase())
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Whether any face is loading.
    pub(crate) fn loading(&self) -> bool {
        self.faces
            .iter()
            .any(|f| matches!(f.status, Status::Loading { .. }))
    }

    /// The key and the status of every rule, for `document.fonts`.
    pub(crate) fn statuses(&self) -> Vec<(String, &'static str)> {
        self.rules
            .iter()
            .map(|(key, face)| {
                let status = match face.map(|i| &self.faces[i].status) {
                    Some(Status::Idle) => "unloaded",
                    Some(Status::Loading { .. }) => "loading",
                    Some(Status::Loaded) => "loaded",
                    Some(Status::Failed) | None => "error",
                };
                (key.clone(), status)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustomium_style::stylesheet::{Origin, Stylesheet};

    fn rules(css: &str) -> Vec<(FontFaceRule, Option<Url>)> {
        let base = Url::parse("https://example.com/css/site.css").expect("url");
        Stylesheet::parse(css, Origin::Author, Some(&base.href()))
            .font_faces
            .into_iter()
            .map(|r| (r, Some(base.clone())))
            .collect()
    }

    #[test]
    fn descriptors_are_parsed() {
        let r = rules(
            "@font-face { font-family: X; src: url(a.woff2); font-weight: 300 700; \
             font-style: italic; font-stretch: condensed; font-display: swap }",
        );
        let (face, display) = face_descriptors(&r[0].0);
        assert_eq!(face.family, "X");
        assert_eq!(face.weight, Some((300.0, 700.0)));
        assert_eq!(face.italic, Some(true));
        assert_eq!(face.stretch, Some(75.0));
        assert_eq!(display, FontDisplay::Swap);
        let r = rules("@font-face { font-family: Y; src: url(a.woff2); font-weight: bold }");
        let (face, display) = face_descriptors(&r[0].0);
        assert_eq!(face.weight, Some((700.0, 700.0)));
        assert_eq!(display, FontDisplay::Auto);
    }

    #[test]
    fn only_used_faces_are_fetched_in_source_order() {
        let mut fonts = FontContext::bundled_only();
        let mut wf = WebFonts::default();
        let css = "@font-face { font-family: Used; src: local(Nope), url(x.eot) format('embedded-opentype'), url(../f/u.woff2) format('woff2'), url(u.woff) }\
                   @font-face { font-family: Unused; src: url(n.woff2) }\
                   @font-face { font-family: Used; src: url(cyr.woff2); unicode-range: U+0400-04FF }";
        let mut used = HashMap::new();
        used.insert(
            "used".to_owned(),
            "hello".chars().collect::<HashSet<char>>(),
        );
        wf.add_rules(rules(css));
        let Wanted {
            requests: reqs,
            registered,
            ..
        } = wf.wanted(&used, &mut fonts);
        assert!(!registered);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].url.href(), "https://example.com/f/u.woff2");
        wf.started(reqs[0].face, 7);
        assert!(wf.owns(7) && wf.blocking());
        // The same rules again start nothing new.
        wf.add_rules(rules(css));
        assert!(wf.wanted(&used, &mut fonts).requests.is_empty());
        // A failed (or undecodable) source falls through to the next one.
        let (ok, next) = wf.loaded(7, Ok(Arc::new(b"garbage".to_vec())), &mut fonts);
        assert!(!ok);
        let next = next.expect("next source");
        assert_eq!(next.url.href(), "https://example.com/css/u.woff");
        wf.started(next.face, 8);
        let (ok, next) = wf.loaded(8, Err("404".into()), &mut fonts);
        assert!(!ok && next.is_none());
        assert!(!wf.loading());
        assert!(
            wf.statuses()
                .iter()
                .any(|(f, s)| f.contains("Used") && *s == "error")
        );
        // A script asks for the unused one.
        let key = wf.statuses()[1].0.clone();
        assert_eq!(wf.statuses()[1].1, "unloaded");
        wf.force(key);
        let w = wf.wanted(&HashMap::new(), &mut fonts);
        assert!(w.report && w.requests.len() == 1);
        assert_eq!(w.requests[0].url.href(), "https://example.com/css/n.woff2");
        // A script's own face is wanted once text needs it.
        wf.watch(3, Some(WebFontFace::new("Mine")));
        assert!(wf.wanted(&used, &mut fonts).scripts.is_empty());
        used.insert("mine".to_owned(), HashSet::from(['x']));
        assert_eq!(wf.wanted(&used, &mut fonts).scripts, [3]);
        assert!(wf.wanted(&used, &mut fonts).scripts.is_empty());
        // Removed ones make place for others.
        let n = wf.faces.len();
        wf.watch(4, Some(WebFontFace::new("Mine")));
        wf.watch(4, None);
        wf.watch(5, Some(WebFontFace::new("Mine")));
        assert_eq!(wf.faces.len(), n + 1);
    }

    /// Text is looked through once: a relayout shows only what it changed,
    /// and everything again once a rule was added.
    #[test]
    fn unseen_text_is_what_relayouts_changed() {
        use crate::incremental_tests::Page;
        let mut p = Page::new(
            "<!doctype html><style>p { font-family: Used } b { font-family: Other }</style>\
             <div><p>abc</p><p id=q>def</p></div><b>ghi</b>",
        );
        let sorted = |used: UsedText| {
            let mut v: Vec<(String, String)> = used
                .into_iter()
                .map(|(f, set)| {
                    let mut c: Vec<char> = set.into_iter().collect();
                    c.sort_unstable();
                    (f, c.into_iter().collect())
                })
                .collect();
            v.sort();
            v
        };
        let mut wf = WebFonts::default();
        let tree = p.engine.ensure_layout(&p.dom, p.document).clone();
        assert!(wf.unseen_text(&tree).is_empty(), "no faces");
        wf.add_rules(rules(
            "@font-face { font-family: Used; src: url(a.woff2); unicode-range: U+0400-04FF }",
        ));
        assert_eq!(
            sorted(wf.unseen_text(&tree)),
            [("used".into(), "abcdef".into())]
        );
        assert!(wf.unseen_text(&tree).is_empty());
        let text = p.text_of("q");
        p.dom.replace_data(text, 0, 3, "xyz");
        let tree = p.engine.ensure_layout(&p.dom, p.document).clone();
        assert_eq!(
            sorted(wf.unseen_text(&tree)),
            [("used".into(), "xyz".into())]
        );
        wf.add_rules(rules(
            "@font-face { font-family: Other; src: url(b.woff2) }",
        ));
        assert_eq!(
            sorted(wf.unseen_text(&tree)),
            [
                ("other".into(), "ghi".into()),
                ("used".into(), "abcxyz".into())
            ]
        );
    }

    #[test]
    fn styled_text_is_text_a_layout_shows() {
        use crate::incremental_tests::Page;
        let mut p = Page::new(
            "<!doctype html><style>body { font-family: Used } i { display: none }\
             u { text-transform: uppercase } b { display: contents }\
             em::before { content: 'pq' } em::after { content: counter(x) }</style>\
             <div>ab <b>cd</b><i>ef</i><u>gh</u><em></em><svg><text>ij</text></svg></div>\
             <details><summary>s</summary>kl</details><input value=mn><img alt=rt>",
        );
        let mut wf = WebFonts::default();
        wf.add_rules(rules("@font-face { font-family: Used; src: url(a.woff2) }"));
        p.engine.ensure_layout(&p.dom, p.document);
        let styles = p.engine.styles().expect("styles");
        let styled = wf.styled_text(&p.dom, p.document, styles);
        let laid_out = wf.unseen_text(p.engine.last_layout().expect("layout"));
        let mut found: Vec<char> = styled["used"].iter().copied().collect();
        found.sort_unstable();
        found.retain(|c| *c != ' ');
        assert_eq!(found.into_iter().collect::<String>(), "abcdpq");
        assert!(styled["used"].is_subset(&laid_out["used"]));
    }
}
