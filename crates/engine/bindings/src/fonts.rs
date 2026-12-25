//! CSS Font Loading (`FontFace`, `FontFaceSet`, `document.fonts`): the
//! native half. The API is written in JavaScript ([`FONTS_PRELUDE`]);
//! script-created faces are registered with the document's fonts
//! ([`crate::ViewHost::font_context`]) while they are in `document.fonts`.
//! The faces of `@font-face` rules come from the embedder
//! ([`crate::ViewHost::font_faces`]), which reports their state with the
//! `fontsUpdated` prelude hook (see [`crate::view::call_hook`]).

use oxide_js::vm::object::{HostClass, HostData, HostPayload, ObjectKind};
use oxide_js::vm::{CallCtx, JsResult, Value, Vm};
use rustomium_style::font_face::{descriptor_to_css, family_to_css, parse_family, rule_descriptor};
use rustomium_style::stylesheet::{FontFaceRule, FontFaceSource, Origin, Stylesheet, font_sources};
use rustomium_text::{LoadedFont, WebFontFace};

/// The script-facing implementation, in JavaScript.
pub const FONTS_PRELUDE: &str = include_str!("fonts.js");

/// A decoded font a script loaded: it is freed with the `FontFace` that
/// holds it (text keeps its own share while the face is in use).
#[derive(Debug)]
struct FontPayload(LoadedFont);

impl HostPayload for FontPayload {}

#[cfg(test)]
impl Drop for FontPayload {
    fn drop(&mut self) {
        tests::count(-1);
    }
}

static FONT_CLASS: HostClass = HostClass {
    name: "LoadedFont",
    parent: None,
    exotic: None,
};

/// `font` in an opaque host object (no prototype, no properties).
fn font_object(vm: &mut Vm, font: LoadedFont) -> Value {
    #[cfg(test)]
    tests::count(1);
    let mut hd = HostData::new(&FONT_CLASS);
    hd.payload = Some(Box::new(FontPayload(font)));
    Value::Object(vm.new_object_with(None, ObjectKind::Host(Box::new(hd))))
}

/// The font in `v`, if it is a [`font_object`].
fn font_of(vm: &Vm, v: &Value) -> Option<LoadedFont> {
    let Value::Object(o) = v else { return None };
    match &vm.obj_for_kind(*o).kind {
        ObjectKind::Host(hd) if std::ptr::eq(hd.class, &FONT_CLASS) => {
            hd.payload::<FontPayload>().map(|p| p.0.clone())
        }
        _ => None,
    }
}

/// What identifies an `@font-face` rule between the embedder and
/// `document.fonts`: its descriptors as text.
pub fn rule_key(rule: &FontFaceRule) -> String {
    let mut key = String::new();
    for (name, value) in &rule.descriptors {
        key.push_str(name);
        key.push(':');
        key.push_str(&rustomium_css_parser::serialize_component_values(value));
        key.push(';');
    }
    key
}

/// The descriptors of a rule that `FontFace` has attributes for (as
/// `CSS_VALUES` in fonts.js).
const DESCRIPTORS: [&str; 10] = [
    "font-style",
    "font-weight",
    "font-stretch",
    "unicode-range",
    "font-feature-settings",
    "font-variation-settings",
    "font-display",
    "ascent-override",
    "descent-override",
    "line-gap-override",
];

/// The matching descriptors of `rule`, for its fonts.
pub fn web_font_face(rule: &FontFaceRule) -> WebFontFace {
    let mut face = WebFontFace::new(rule.family.as_deref().unwrap_or_default());
    face.unicode_range.clone_from(&rule.unicode_range);
    if let Some(w) = rule_descriptor(rule, "font-weight") {
        let parts: Vec<f32> = w
            .split_whitespace()
            .filter_map(|w| match w {
                "normal" => Some(400.0),
                "bold" => Some(700.0),
                n => n.parse().ok(),
            })
            .collect();
        face.weight = match parts.as_slice() {
            [a] => Some((*a, *a)),
            [a, b] => Some((a.min(*b), a.max(*b))),
            _ => None,
        };
    }
    if let Some(s) = rule_descriptor(rule, "font-style") {
        face.italic = match s.split_whitespace().next() {
            Some("italic" | "oblique") => Some(true),
            Some("normal") => Some(false),
            _ => None,
        };
    }
    if let Some(s) = rule_descriptor(rule, "font-stretch") {
        face.stretch = match s.split_whitespace().next().unwrap_or_default() {
            "ultra-condensed" => Some(50.0),
            "extra-condensed" => Some(62.5),
            "condensed" => Some(75.0),
            "semi-condensed" => Some(87.5),
            "normal" => Some(100.0),
            "semi-expanded" => Some(112.5),
            "expanded" => Some(125.0),
            "extra-expanded" => Some(150.0),
            "ultra-expanded" => Some(200.0),
            p => p.strip_suffix('%').and_then(|n| n.parse().ok()),
        };
    }
    // (Feature tags are case-sensitive.)
    if let Some(list) = rule_descriptor(rule, "font-feature-settings")
        .and_then(|v| rustomium_style::font_features::parse_feature_settings_text(&v))
    {
        face.features = list
            .into_iter()
            .map(|(tag, value)| rustomium_text::FontFeature { tag, value })
            .collect();
    }
    if let Some(list) = rule_descriptor(rule, "font-variation-settings")
        .and_then(|v| rustomium_style::font_features::parse_variation_settings_text(&v))
    {
        face.variations = list
            .into_iter()
            .map(|(tag, value)| rustomium_text::FontVariation { tag, value })
            .collect();
    }
    face
}

fn string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

/// `N.decode(buffer)`: the decoded font (an opaque object), or an error message.
fn n_decode(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let data = match c.arg(0) {
        Value::Object(o) => match &vm.obj_for_kind(o).kind {
            ObjectKind::ArrayBuffer(b) => b.bytes.get().map(<[u8]>::to_vec).unwrap_or_default(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    Ok(match LoadedFont::decode(&data) {
        Ok(font) => font_object(vm, font),
        Err(e) => Value::str(&e.to_string()),
    })
}

/// `N.loadLocal(name)`: the installed font `name` (a
/// `local()` source); `null` if no such font is installed (or the document
/// has no system fonts).
fn n_load_local(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let name = string(vm, &c.arg(0))?;
    let font = crate::canvas::with_fonts(vm, |fonts| fonts.load_local_font(&name));
    Ok(match font {
        Some(font) => font_object(vm, font),
        None => Value::Null,
    })
}

/// The face the arguments from `first` on describe: the family, then the
/// (valid) weight, style, stretch, unicode-range, feature and variation
/// settings.
fn face_arg(vm: &mut Vm, c: &CallCtx<'_>, first: usize) -> JsResult<WebFontFace> {
    const NAMES: [&str; 6] = [
        "font-weight",
        "font-style",
        "font-stretch",
        "unicode-range",
        "font-feature-settings",
        "font-variation-settings",
    ];
    let family = string(vm, &c.arg(first))?;
    let mut css = String::from("@font-face {");
    for (i, name) in NAMES.iter().enumerate() {
        let value = string(vm, &c.arg(first + 1 + i))?;
        css.push_str(&format!("{name}:{value};"));
    }
    css.push('}');
    let sheet = Stylesheet::parse(&css, Origin::Author, None);
    let mut face = sheet
        .font_faces
        .first()
        .map(web_font_face)
        .unwrap_or_else(|| WebFontFace::new(""));
    // (The whole range is no restriction.)
    if face.unicode_range == [(0, 0x10_ffff)] {
        face.unicode_range.clear();
    }
    face.family = family;
    Ok(face)
}

fn changed(vm: &Vm) {
    if let Some(h) = crate::view::host_of(vm) {
        h.fonts_changed();
    }
}

/// `N.addFace(font, family, …)`: uses the loaded font for text; returns the
/// number of the face (0 if it cannot be used).
fn n_add_face(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let face = face_arg(vm, c, 1)?;
    let Some(font) = font_of(vm, &c.arg(0)) else {
        return Ok(Value::Number(0.0));
    };
    let added = crate::canvas::with_fonts(vm, |fonts| fonts.register_loaded_font(&font, &face));
    changed(vm);
    Ok(Value::Number(added.map_or(0.0, |n| n as f64)))
}

/// `N.removeFace(face)`: undoes `N.addFace`.
fn n_remove_face(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let number = vm.to_number(&c.arg(0))? as u64;
    crate::canvas::with_fonts(vm, |fonts| fonts.unregister_web_font(number));
    changed(vm);
    Ok(Value::Undefined)
}

/// `N.watch(number, family, …)`: calls the `fontWanted` hook with `number`
/// once text needs the face.
fn n_watch(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let number = vm.to_number(&c.arg(0))? as u32;
    let face = face_arg(vm, c, 1)?;
    if let Some(h) = crate::view::host_of(vm) {
        h.watch_font(number, Some(face));
    }
    Ok(Value::Undefined)
}

/// `N.unwatch(number)`.
fn n_unwatch(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let number = vm.to_number(&c.arg(0))? as u32;
    if let Some(h) = crate::view::host_of(vm) {
        h.watch_font(number, None);
    }
    Ok(Value::Undefined)
}

/// `N.descriptor(name, value)`: the descriptor's value serialized, `null`
/// if it is invalid.
pub(crate) fn n_descriptor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let name = string(vm, &c.arg(0))?;
    let value = string(vm, &c.arg(1))?;
    Ok(descriptor_to_css(&name, &value).map_or(Value::Null, |v| Value::str(&v)))
}

/// `N.family(name)`: a family name serialized.
fn n_family(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let name = string(vm, &c.arg(0))?;
    Ok(Value::str(&family_to_css(&name)))
}

/// `N.unquote(text)`: what the CSS string `text` holds, `null` if it is none.
fn n_unquote(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let text = string(vm, &c.arg(0))?;
    Ok(parse_family(&text).map_or(Value::Null, |v| Value::str(&v)))
}

/// `N.parseFont(value)`: weight, style (0 normal, 1 italic, 2 oblique),
/// width (percentage) and families of a CSS `font` value; `null` if it is
/// invalid.
fn n_parse_font(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let text = string(vm, &c.arg(0))?;
    let Some(f) = rustomium_canvas::font::parse_font(&text, 16.0) else {
        return Ok(Value::Null);
    };
    let style = match (f.italic, f.oblique) {
        (_, true) => 2.0,
        (true, _) => 1.0,
        _ => 0.0,
    };
    let width = match f.stretch {
        Some("ultra-condensed") => 50.0,
        Some("extra-condensed") => 62.5,
        Some("condensed") => 75.0,
        Some("semi-condensed") => 87.5,
        Some("semi-expanded") => 112.5,
        Some("expanded") => 125.0,
        Some("extra-expanded") => 150.0,
        Some("ultra-expanded") => 200.0,
        _ => 100.0,
    };
    let mut out = vec![
        Value::Number(f64::from(f.weight)),
        Value::Number(style),
        Value::Number(width),
    ];
    out.extend(f.families.iter().map(|f| Value::str(&f.name)));
    Ok(Value::Object(vm.new_array(out)))
}

/// Font sources for the prelude: each as
/// `[local, name or URL, integrity metadata, with credentials]`.
fn sources_value(vm: &mut Vm, sources: &[FontFaceSource]) -> Value {
    let mut out = Vec::with_capacity(sources.len());
    for s in sources {
        let items = match s {
            FontFaceSource::Local(name) => vec![Value::Bool(true), Value::str(name)],
            FontFaceSource::Url { url, modifiers, .. } => vec![
                Value::Bool(false),
                Value::str(url),
                Value::str(modifiers.integrity.as_deref().unwrap_or_default()),
                Value::Bool(modifiers.cross_origin == Some(true)),
            ],
        };
        out.push(Value::Object(vm.new_array(items)));
    }
    Value::Object(vm.new_array(out))
}

/// `N.sources(src)`: the sources of a `src` descriptor (see
/// [`sources_value`]).
fn n_sources(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let text = string(vm, &c.arg(0))?;
    let values = rustomium_css_parser::parse_component_values(&text).output;
    Ok(sources_value(vm, &font_sources(&values)))
}

/// `N.cssFaces()`: the `@font-face` rules of the document, each as its key,
/// family, sources (see [`sources_value`]) and descriptors ([`DESCRIPTORS`],
/// `null` for those it does not have).
fn n_css_faces(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let env = crate::state::env(vm);
    let rules = match (crate::view::host_of(vm), crate::view::document(vm)) {
        (Some(h), Some(doc)) => {
            let dom = env.dom.borrow();
            h.font_faces(&dom, doc)
        }
        _ => Vec::new(),
    };
    let mut out = Vec::with_capacity(rules.len());
    for rule in rules {
        let sources = sources_value(vm, &rule.sources);
        let mut items = vec![
            Value::str(&rule_key(&rule)),
            Value::str(rule.family.as_deref().unwrap_or_default()),
            sources,
        ];
        items.extend(
            DESCRIPTORS
                .iter()
                .map(|name| rule_descriptor(&rule, name).map_or(Value::Null, |v| Value::str(&v))),
        );
        out.push(Value::Object(vm.new_array(items)));
    }
    Ok(Value::Object(vm.new_array(out)))
}

/// `N.loadCss(key)`: asks the embedder to load the font of an `@font-face`
/// rule; `false` if it does not (the caller loads it).
fn n_load_css(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let key = string(vm, &c.arg(0))?;
    let asked = match (crate::view::host_of(vm), crate::view::document(vm)) {
        (Some(h), Some(doc)) => h.load_font_face(doc, &key),
        _ => false,
    };
    Ok(Value::Bool(asked))
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("decode", 1, n_decode),
    ("loadLocal", 1, n_load_local),
    ("addFace", 8, n_add_face),
    ("removeFace", 1, n_remove_face),
    ("watch", 8, n_watch),
    ("unwatch", 1, n_unwatch),
    ("descriptor", 2, n_descriptor),
    ("family", 1, n_family),
    ("unquote", 1, n_unquote),
    ("parseFont", 1, n_parse_font),
    ("sources", 1, n_sources),
    ("cssFaces", 0, n_css_faces),
    ("loadCss", 1, n_load_css),
    ("setHook", 2, crate::view::n_set_hook),
    ("allowed", 2, crate::csp::n_allowed),
];

/// Runs [`FONTS_PRELUDE`] in the current realm.
pub(crate) fn install_fonts_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:fonts", FONTS_PRELUDE, NATIVES);
}

#[cfg(test)]
mod tests {

    thread_local! {
        /// How many [`FontPayload`]s there are.
        static LIVE: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
    }

    pub(super) fn count(change: i32) {
        LIVE.set(LIVE.get() + change);
    }

    #[test]
    fn dropped_faces_free_their_fonts() {
        const FONT: &[u8] = include_bytes!("../../text/tests/fixtures/ahem-subset.woff2");
        let mut rt = oxide_js::Runtime::new_bare();
        let mut dom = rustomium_dom::Dom::new();
        let options = rustomium_dom::ParseOptions::default();
        let doc = rustomium_dom::parse_document(&mut dom, "<!doctype html>", options);
        let env = crate::install(rt.vm_mut(), dom, "https://example.test/");
        crate::set_document(rt.vm_mut(), &env, doc);
        let mut run = |js: &str| {
            rt.eval_script(js, "test.js").expect("runs");
            rt.run_jobs().expect("runs");
            let live = LIVE.get();
            // (The second one ends the lazy sweep of the first.)
            rt.collect_garbage();
            rt.collect_garbage();
            (live, LIVE.get())
        };
        let js = format!(
            "const data = new Uint8Array({FONT:?}).buffer;
             var kept = new FontFace('kept', data);
             (() => {{ for (let i = 0; i < 50; i++) new FontFace('f' + i, data); }})();"
        );
        assert_eq!(run(&js), (51, 1), "only the font of the face in use stays");
        // One in `document.fonts` stays without a reference to it.
        let js = "for (let i = 0; i < 50; i++) {
               const f = new FontFace('g' + i, data);
               document.fonts.add(f);
               if (i) document.fonts.delete(f);
             }
             kept = null;";
        assert_eq!(run(js), (51, 1));
        assert_eq!(run("document.fonts.clear()"), (1, 0));
    }
}
