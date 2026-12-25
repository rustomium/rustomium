//! HTML elements: the node → interface mapping and the hand-written parts
//! of `HTMLElement` and a few element interfaces. Most IDL attributes of
//! HTML elements are `[Reflect]`ed and implemented by generated defaults.

use rustomium_dom::{Dom, Namespace, NodeData, NodeId};

use crate::Imp;
use crate::dom::node::{with_dom, with_dom_mut};
use crate::generated as g;
use crate::generated::{
    HTMLElementMethods, HTMLScriptElementMethods, HTMLTemplateElementMethods,
    HTMLTitleElementMethods,
};
use crate::rt::{self, InterfaceSpec, JsResult, ObjRef, Vm};

/// The interface of an HTML element by local name.
fn html_spec(local: &str) -> &'static InterfaceSpec {
    match local {
        "a" => &g::HTML_ANCHOR_ELEMENT_SPEC,
        "area" => &g::HTML_AREA_ELEMENT_SPEC,
        "audio" => &g::HTML_AUDIO_ELEMENT_SPEC,
        "base" => &g::HTML_BASE_ELEMENT_SPEC,
        "blockquote" | "q" => &g::HTML_QUOTE_ELEMENT_SPEC,
        "body" => &g::HTML_BODY_ELEMENT_SPEC,
        "br" => &g::HTMLBR_ELEMENT_SPEC,
        "button" => &g::HTML_BUTTON_ELEMENT_SPEC,
        "canvas" => &g::HTML_CANVAS_ELEMENT_SPEC,
        "caption" => &g::HTML_TABLE_CAPTION_ELEMENT_SPEC,
        "col" | "colgroup" => &g::HTML_TABLE_COL_ELEMENT_SPEC,
        "data" => &g::HTML_DATA_ELEMENT_SPEC,
        "datalist" => &g::HTML_DATA_LIST_ELEMENT_SPEC,
        "del" | "ins" => &g::HTML_MOD_ELEMENT_SPEC,
        "details" => &g::HTML_DETAILS_ELEMENT_SPEC,
        "dialog" => &g::HTML_DIALOG_ELEMENT_SPEC,
        "dir" => &g::HTML_DIRECTORY_ELEMENT_SPEC,
        "div" => &g::HTML_DIV_ELEMENT_SPEC,
        "dl" => &g::HTMLD_LIST_ELEMENT_SPEC,
        "embed" => &g::HTML_EMBED_ELEMENT_SPEC,
        "fieldset" => &g::HTML_FIELD_SET_ELEMENT_SPEC,
        "font" => &g::HTML_FONT_ELEMENT_SPEC,
        "form" => &g::HTML_FORM_ELEMENT_SPEC,
        "frame" => &g::HTML_FRAME_ELEMENT_SPEC,
        "frameset" => &g::HTML_FRAME_SET_ELEMENT_SPEC,
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => &g::HTML_HEADING_ELEMENT_SPEC,
        "head" => &g::HTML_HEAD_ELEMENT_SPEC,
        "hr" => &g::HTMLHR_ELEMENT_SPEC,
        "html" => &g::HTML_HTML_ELEMENT_SPEC,
        "iframe" => &g::HTMLI_FRAME_ELEMENT_SPEC,
        "img" => &g::HTML_IMAGE_ELEMENT_SPEC,
        "input" => &g::HTML_INPUT_ELEMENT_SPEC,
        "label" => &g::HTML_LABEL_ELEMENT_SPEC,
        "legend" => &g::HTML_LEGEND_ELEMENT_SPEC,
        "li" => &g::HTMLLI_ELEMENT_SPEC,
        "link" => &g::HTML_LINK_ELEMENT_SPEC,
        "map" => &g::HTML_MAP_ELEMENT_SPEC,
        "marquee" => &g::HTML_MARQUEE_ELEMENT_SPEC,
        "menu" => &g::HTML_MENU_ELEMENT_SPEC,
        "meta" => &g::HTML_META_ELEMENT_SPEC,
        "meter" => &g::HTML_METER_ELEMENT_SPEC,
        "object" => &g::HTML_OBJECT_ELEMENT_SPEC,
        "ol" => &g::HTMLO_LIST_ELEMENT_SPEC,
        "optgroup" => &g::HTML_OPT_GROUP_ELEMENT_SPEC,
        "option" => &g::HTML_OPTION_ELEMENT_SPEC,
        "output" => &g::HTML_OUTPUT_ELEMENT_SPEC,
        "p" => &g::HTML_PARAGRAPH_ELEMENT_SPEC,
        "param" => &g::HTML_PARAM_ELEMENT_SPEC,
        "picture" => &g::HTML_PICTURE_ELEMENT_SPEC,
        "pre" | "listing" | "xmp" => &g::HTML_PRE_ELEMENT_SPEC,
        "progress" => &g::HTML_PROGRESS_ELEMENT_SPEC,
        "script" => &g::HTML_SCRIPT_ELEMENT_SPEC,
        "select" => &g::HTML_SELECT_ELEMENT_SPEC,
        "slot" => &g::HTML_SLOT_ELEMENT_SPEC,
        "source" => &g::HTML_SOURCE_ELEMENT_SPEC,
        "span" => &g::HTML_SPAN_ELEMENT_SPEC,
        "style" => &g::HTML_STYLE_ELEMENT_SPEC,
        "table" => &g::HTML_TABLE_ELEMENT_SPEC,
        "tbody" | "thead" | "tfoot" => &g::HTML_TABLE_SECTION_ELEMENT_SPEC,
        "td" | "th" => &g::HTML_TABLE_CELL_ELEMENT_SPEC,
        "template" => &g::HTML_TEMPLATE_ELEMENT_SPEC,
        "textarea" => &g::HTML_TEXT_AREA_ELEMENT_SPEC,
        "time" => &g::HTML_TIME_ELEMENT_SPEC,
        "title" => &g::HTML_TITLE_ELEMENT_SPEC,
        "tr" => &g::HTML_TABLE_ROW_ELEMENT_SPEC,
        "track" => &g::HTML_TRACK_ELEMENT_SPEC,
        "ul" => &g::HTMLU_LIST_ELEMENT_SPEC,
        "video" => &g::HTML_VIDEO_ELEMENT_SPEC,
        "abbr" | "address" | "article" | "aside" | "b" | "bdi" | "bdo" | "cite" | "code" | "dd"
        | "dfn" | "dt" | "em" | "figcaption" | "figure" | "footer" | "header" | "hgroup" | "i"
        | "kbd" | "main" | "mark" | "nav" | "noscript" | "rp" | "rt" | "ruby" | "s" | "samp"
        | "search" | "section" | "small" | "strong" | "sub" | "summary" | "sup" | "u" | "var"
        | "wbr" | "acronym" | "basefont" | "big" | "center" | "nobr" | "noembed" | "noframes"
        | "plaintext" | "rb" | "rtc" | "strike" | "tt" => &g::HTML_ELEMENT_SPEC,
        n if n.contains('-') => &g::HTML_ELEMENT_SPEC,
        _ => &g::HTML_UNKNOWN_ELEMENT_SPEC,
    }
}

/// The interface of HTML elements with local name `local` (custom element
/// names map to `HTMLElement`).
pub fn interface_for_local_name(local: &str) -> &'static InterfaceSpec {
    html_spec(local)
}

/// The most derived interface of a node.
pub fn spec_for_node(dom: &Dom, id: NodeId) -> &'static InterfaceSpec {
    match dom.data(id) {
        NodeData::Element(e) => match e.namespace {
            Some(Namespace::Html)
                if dom.custom_element_state(id) == rustomium_dom::CustomElementState::Failed
                    && dom.is_value(id).is_none() =>
            {
                &g::HTML_UNKNOWN_ELEMENT_SPEC
            }
            Some(Namespace::Html) => html_spec(&e.local_name),
            Some(Namespace::Svg) => crate::dom::svg::spec_for_local_name(&e.local_name),
            Some(Namespace::MathMl) => &crate::dom::svg::MATH_ML_ELEMENT_SPEC,
            _ => &g::ELEMENT_SPEC,
        },
        NodeData::Text(_) => &g::TEXT_SPEC,
        NodeData::Comment(_) => &g::COMMENT_SPEC,
        NodeData::ProcessingInstruction { .. } => &g::PROCESSING_INSTRUCTION_SPEC,
        NodeData::Document(d) if d.xml_document_interface => &g::XML_DOCUMENT_SPEC,
        NodeData::Document(_) => &g::DOCUMENT_SPEC,
        NodeData::DocumentType { .. } => &g::DOCUMENT_TYPE_SPEC,
        NodeData::DocumentFragment { .. } if dom.is_shadow_root(id) => &g::SHADOW_ROOT_SPEC,
        NodeData::DocumentFragment { .. } => &g::DOCUMENT_FRAGMENT_SPEC,
        NodeData::Attr(_) => &g::ATTR_SPEC,
    }
}

/// Resolves `url` against the base URL of `node`'s document.
pub fn resolve_url(vm: &Vm, node: NodeId, url: &str) -> String {
    let doc = with_dom(vm, |d| d.node_document(node));
    let base = crate::dom::document::document_base_url(vm, doc);
    // The query of a URL in a document with a legacy encoding is encoded
    // with that encoding (the URL parser's encoding override).
    let encoding = with_dom(vm, |d| rustomium_forms::submit::document_encoding(d, doc));
    let parsed = rustomium_url::Url::parse(&base).and_then(|b| {
        if encoding.name() == "UTF-8" {
            b.join(url.trim())
        } else {
            rustomium_url::Url::parse_with_encoding(url.trim(), Some(&b), &|q| {
                rustomium_forms::submit::encode(q, encoding)
            })
        }
    });
    match parsed {
        Ok(u) => u.href(),
        Err(_) => url.to_owned(),
    }
}

fn child_text(vm: &Vm, el: NodeId) -> String {
    with_dom(vm, |d| {
        d.children(el)
            .filter_map(|c| match d.data(c) {
                NodeData::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    })
}

/// The "rendered text fragment" of `input`: text nodes, with a `<br>` for
/// each line break (CR, LF or CRLF).
///
/// <https://html.spec.whatwg.org/multipage/dom.html#rendered-text-fragment>
fn rendered_text_fragment(vm: &mut Vm, doc: NodeId, input: &str) -> NodeId {
    with_dom_mut(vm, |d| {
        let fragment = d.create_document_fragment(doc);
        let mut rest = input;
        while !rest.is_empty() {
            let end = rest.find(['\r', '\n']).unwrap_or(rest.len());
            if end > 0 {
                let text = d.create_text(doc, &rest[..end]);
                let _ = d.append_child(fragment, text);
            }
            rest = &rest[end..];
            if !rest.is_empty() {
                let skip = if rest.starts_with("\r\n") { 2 } else { 1 };
                rest = &rest[skip..];
                let br = d.create_element(doc, Some(Namespace::Html), None, "br", Vec::new());
                let _ = d.append_child(fragment, br);
            }
        }
        fragment
    })
}

/// "Set the inner text steps": replaces the children of `this` with the
/// rendered text fragment of `value`.
fn set_inner_text(vm: &mut Vm, this: NodeId, value: &str) {
    let (doc, removed) = with_dom(vm, |d| (d.node_document(this), d.children(this).collect()));
    let fragment = rendered_text_fragment(vm, doc, value);
    crate::dom::mutation::replace_all(vm, Some(fragment), this, removed);
}

/// "Merge with the next text node" of Text node `node`.
fn merge_with_next_text(vm: &mut Vm, node: NodeId) -> JsResult<()> {
    let Some((next, len, data)) = with_dom(vm, |d| {
        let next = d.next_sibling(node)?;
        let NodeData::Text(t) = d.data(next) else {
            return None;
        };
        let len = match d.data(node) {
            NodeData::Text(own) => own.as_str().encode_utf16().count(),
            _ => return None,
        };
        Some((next, len, t.as_str().to_owned()))
    }) else {
        return Ok(());
    };
    crate::dom::chardata::replace_data(vm, node, len as u32, 0, &data)?;
    crate::dom::mutation::remove(vm, next);
    Ok(())
}

impl HTMLElementMethods for Imp {
    fn attach_internals(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        crate::dom::custom_elements::attach_internals(vm, this)
    }
    fn inner_text(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(crate::view::inner_text(vm, this))
    }
    fn set_inner_text(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        set_inner_text(vm, this, &value);
        Ok(())
    }
    fn outer_text(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(crate::view::inner_text(vm, this))
    }
    // https://html.spec.whatwg.org/multipage/dom.html#set-the-outer-text
    fn set_outer_text(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        let (parent, prev, next, doc) = with_dom(vm, |d| {
            (
                d.parent(this),
                d.previous_sibling(this),
                d.next_sibling(this),
                d.node_document(this),
            )
        });
        let Some(parent) = parent else {
            return Err(rt::dom_exception(
                vm,
                "NoModificationAllowedError",
                "The element has no parent.",
            ));
        };
        let fragment = rendered_text_fragment(vm, doc, &value);
        if with_dom(vm, |d| d.first_child(fragment).is_none()) {
            let empty = with_dom_mut(vm, |d| d.create_text(doc, ""));
            crate::dom::mutation::append(vm, empty, fragment)?;
        }
        crate::dom::mutation::replace(vm, fragment, this, parent)?;
        if let Some(next) = next
            && let Some(before) = with_dom(vm, |d| d.previous_sibling(next))
            && crate::dom::mutation::is_text(vm, before)
        {
            merge_with_next_text(vm, before)?;
        }
        if let Some(prev) = prev
            && crate::dom::mutation::is_text(vm, prev)
        {
            merge_with_next_text(vm, prev)?;
        }
        Ok(())
    }
    fn dataset(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        crate::dom::collections::dataset(vm, this)
    }
    fn tab_index(vm: &mut Vm, this: NodeId) -> JsResult<i32> {
        let default = with_dom(vm, |d| {
            let focusable = [
                "a", "area", "button", "input", "select", "textarea", "iframe",
            ];
            if focusable.iter().any(|n| d.is_html_element(this, n)) {
                0
            } else {
                -1
            }
        });
        Ok(rt::reflect::get_long(vm, this, "tabindex", default))
    }
    fn set_tab_index(vm: &mut Vm, this: NodeId, value: i32) -> JsResult<()> {
        rt::reflect::set_long(vm, this, "tabindex", value)
    }
    fn click(vm: &mut Vm, this: NodeId) -> JsResult<()> {
        let disabled = with_dom(vm, |d| {
            ["input", "button", "select", "textarea"]
                .iter()
                .any(|n| d.is_html_element(this, n))
                && d.get_attribute(this, "disabled").is_some()
        });
        if disabled {
            return Ok(());
        }
        let w = rt::wrap_node(vm, this);
        let proto = rt::interface_proto(vm, &g::MOUSE_EVENT_SPEC);
        let e = crate::dom::events::new_event_object(
            vm,
            &g::MOUSE_EVENT_CLASS,
            proto,
            "click",
            true,
            true,
        );
        crate::dom::events::set_composed(vm, e);
        crate::dom::events::dispatch(vm, w, e)?;
        Ok(())
    }
    fn focus(_vm: &mut Vm, _this: NodeId, _o: g::dicts::FocusOptions) -> JsResult<()> {
        Ok(())
    }
    fn blur(_vm: &mut Vm, _this: NodeId) -> JsResult<()> {
        Ok(())
    }
    // https://html.spec.whatwg.org/multipage/interaction.html#dom-autocorrect
    fn autocorrect(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(with_dom(vm, |d| used_autocorrection(d, this)))
    }
    fn set_autocorrect(vm: &mut Vm, this: NodeId, value: bool) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "autocorrect", if value { "on" } else { "off" })
    }
    // https://html.spec.whatwg.org/multipage/interaction.html#dom-spellcheck
    // (the default is the user agent's: inherited, else true, as in Chrome).
    fn spellcheck(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(with_dom(vm, |d| {
            inherited_keyword(
                d,
                this,
                "spellcheck",
                &[("true", true), ("", true), ("false", false)],
            )
            .unwrap_or(true)
        }))
    }
    fn set_spellcheck(vm: &mut Vm, this: NodeId, value: bool) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "spellcheck", if value { "true" } else { "false" })
    }
    // https://html.spec.whatwg.org/multipage/dnd.html#dom-draggable
    fn draggable(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(with_dom(vm, |d| {
            match d
                .get_attribute(this, "draggable")
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("true") => true,
                Some("false") => false,
                _ => {
                    d.is_html_element(this, "img")
                        || (d.is_html_element(this, "a") && d.get_attribute(this, "href").is_some())
                }
            }
        }))
    }
    fn set_draggable(vm: &mut Vm, this: NodeId, value: bool) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "draggable", if value { "true" } else { "false" })
    }
    // https://html.spec.whatwg.org/multipage/dom.html#dom-translate
    fn translate(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(with_dom(vm, |d| {
            inherited_keyword(
                d,
                this,
                "translate",
                &[("yes", true), ("", true), ("no", false)],
            )
            .unwrap_or(true)
        }))
    }
    fn set_translate(vm: &mut Vm, this: NodeId, value: bool) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "translate", if value { "yes" } else { "no" })
    }
    // https://html.spec.whatwg.org/multipage/interaction.html#dom-autocapitalize
    fn autocapitalize(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(with_dom(vm, |d| autocapitalization_hint(d, this)).to_owned())
    }
    // https://html.spec.whatwg.org/multipage/interaction.html#dom-writingsuggestions
    fn writing_suggestions(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        let on = with_dom(vm, |d| {
            inherited_keyword(
                d,
                this,
                "writingsuggestions",
                &[("true", true), ("", true), ("false", false)],
            )
            .unwrap_or(true)
        });
        Ok(if on { "true" } else { "false" }.to_owned())
    }
    fn set_writing_suggestions(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "writingsuggestions", &value)
    }
}

/// The own autocapitalization hint of `el` as the `autocapitalize` IDL
/// attribute exposes it ("" for the default state): the `autocapitalize`
/// attribute's state, else that of the form owner of an
/// autocapitalize-and-autocorrect inheriting element.
fn autocapitalization_hint(dom: &Dom, el: NodeId) -> &'static str {
    let state = |e: NodeId| match dom
        .get_attribute(e, "autocapitalize")
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("off" | "none") => "none",
        Some("on" | "sentences") => "sentences",
        Some("words") => "words",
        Some("characters") => "characters",
        _ => "",
    };
    let own = state(el);
    if !own.is_empty() {
        return own;
    }
    let inheriting = [
        "button", "fieldset", "input", "output", "select", "textarea",
    ]
    .iter()
    .any(|n| dom.is_html_element(el, n));
    if !inheriting {
        return "";
    }
    rustomium_forms::owner::form_owner(dom, el).map_or("", state)
}

/// The state of enumerated attribute `name` (ASCII case-insensitive
/// `keywords`) on `el` or, when missing or invalid there, its nearest
/// ancestor element with a valid one (the inherit state).
fn inherited_keyword(dom: &Dom, el: NodeId, name: &str, keywords: &[(&str, bool)]) -> Option<bool> {
    let mut n = Some(el);
    while let Some(e) = n {
        if let Some(v) = dom.get_attribute(e, name)
            && let Some(&(_, state)) = keywords.iter().find(|(k, _)| v.eq_ignore_ascii_case(k))
        {
            return Some(state);
        }
        n = dom.parent_element(e);
    }
    None
}

/// The used autocorrection state of `el` (HTML §6.8.7): off for URL,
/// e-mail and password inputs; else the `autocorrect` attribute's state
/// (`off`, or on for any other value); else that of the form owner of an
/// autocapitalize-and-autocorrect inheriting element; else on.
fn used_autocorrection(dom: &Dom, el: NodeId) -> bool {
    use rustomium_forms::types::{InputType, input_type};
    if dom.is_html_element(el, "input")
        && matches!(
            input_type(dom, el),
            InputType::Url | InputType::Email | InputType::Password
        )
    {
        return false;
    }
    let state = |e: NodeId| {
        dom.get_attribute(e, "autocorrect")
            .map(|v| !v.eq_ignore_ascii_case("off"))
    };
    if let Some(s) = state(el) {
        return s;
    }
    let inheriting = [
        "button", "fieldset", "input", "output", "select", "textarea",
    ]
    .iter()
    .any(|n| dom.is_html_element(el, n));
    if inheriting && let Some(form) = rustomium_forms::owner::form_owner(dom, el) {
        return state(form).unwrap_or(true);
    }
    true
}

impl g::HTMLIFrameElementMethods for Imp {
    fn content_document(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        // Cross-origin documents are not exposed.
        Ok(crate::frames::frame_content_document(vm, this))
    }
    fn content_window(vm: &mut Vm, this: NodeId) -> JsResult<Option<ObjRef>> {
        Ok(crate::frames::frame_content_window(vm, this))
    }
    fn get_svg_document(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(crate::frames::frame_svg_document(vm, this))
    }
    fn srcdoc(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(rt::reflect::get_string(vm, this, "srcdoc"))
    }
    fn set_srcdoc(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "srcdoc", &value)
    }
    fn referrer_policy(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(rt::reflect::get_referrer_policy(vm, this))
    }
    fn set_referrer_policy(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "referrerpolicy", &value)
    }
    fn loading(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(rt::reflect::get_loading(vm, this))
    }
    fn set_loading(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "loading", &value)
    }
}

// The enumerated attributes of `img`, `a`, `area`, `link` and `script`
// (reflected limited to only known values; `src`, `crossOrigin` and the
// image state are elsewhere).

impl g::HTMLImageElementMethods for Imp {
    fn referrer_policy(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(rt::reflect::get_referrer_policy(vm, this))
    }
    fn set_referrer_policy(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "referrerpolicy", &value)
    }
    fn decoding(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(rt::reflect::get_enumerated(
            vm,
            this,
            "decoding",
            &["sync", "async", "auto"],
            "auto",
            "auto",
        ))
    }
    fn set_decoding(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "decoding", &value)
    }
    fn loading(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(rt::reflect::get_loading(vm, this))
    }
    fn set_loading(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "loading", &value)
    }
    fn fetch_priority(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(rt::reflect::get_fetch_priority(vm, this))
    }
    fn set_fetch_priority(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "fetchpriority", &value)
    }
}

impl g::HTMLAnchorElementMethods for Imp {
    // https://html.spec.whatwg.org/multipage/text-level-semantics.html#dom-a-text
    fn text(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(with_dom(vm, |d| d.text_content(this).unwrap_or_default()))
    }
    fn set_text(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        crate::dom::node::string_replace_all(vm, this, &value);
        Ok(())
    }
    fn referrer_policy(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(rt::reflect::get_referrer_policy(vm, this))
    }
    fn set_referrer_policy(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "referrerpolicy", &value)
    }
}

impl g::HTMLAreaElementMethods for Imp {
    fn referrer_policy(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(rt::reflect::get_referrer_policy(vm, this))
    }
    fn set_referrer_policy(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "referrerpolicy", &value)
    }
}

impl g::HTMLLinkElementMethods for Imp {
    fn referrer_policy(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(rt::reflect::get_referrer_policy(vm, this))
    }
    fn set_referrer_policy(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "referrerpolicy", &value)
    }
    fn fetch_priority(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(rt::reflect::get_fetch_priority(vm, this))
    }
    fn set_fetch_priority(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "fetchpriority", &value)
    }
}

impl g::HTMLMediaElementMethods for Imp {
    fn loading(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(rt::reflect::get_loading(vm, this))
    }
    fn set_loading(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "loading", &value)
    }
}

impl g::HTMLBaseElementMethods for Imp {
    // https://html.spec.whatwg.org/multipage/semantics.html#dom-base-href:
    // the attribute parsed against the document's fallback base URL (not
    // against the `<base>` elements themselves).
    fn href(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        let url = rt::reflect::get_attr(vm, this, "href").unwrap_or_default();
        let doc = with_dom(vm, |d| d.node_document(this));
        let base = crate::dom::document::fallback_base_url(vm, doc);
        Ok(
            match rustomium_url::Url::parse(&base).and_then(|b| b.join(url.trim())) {
                Ok(u) => u.href(),
                Err(_) => url,
            },
        )
    }
    fn set_href(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "href", &value)
    }
}

impl g::HTMLTableCellElementMethods for Imp {
    fn scope(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(rt::reflect::get_enumerated(
            vm,
            this,
            "scope",
            &["row", "col", "rowgroup", "colgroup"],
            "",
            "",
        ))
    }
    fn set_scope(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "scope", &value)
    }
}

/// The marquee loop count: the `loop` attribute when it is a valid integer
/// greater than zero, else -1.
///
/// <https://html.spec.whatwg.org/multipage/obsolete.html#marquee-loop-count>
fn marquee_loop_count(vm: &mut Vm, el: NodeId) -> i32 {
    match rt::reflect::get_attr(vm, el, "loop").and_then(|v| rt::reflect::parse_integer(&v)) {
        Some(n) if n > 0 && n <= i64::from(i32::MAX) => n as i32,
        _ => -1,
    }
}

impl g::HTMLMarqueeElementMethods for Imp {
    fn loop_(vm: &mut Vm, this: NodeId) -> JsResult<i32> {
        Ok(marquee_loop_count(vm, this))
    }
    fn set_loop(vm: &mut Vm, this: NodeId, value: i32) -> JsResult<()> {
        if value != marquee_loop_count(vm, this) && (value > 0 || value == -1) {
            rt::reflect::set_long(vm, this, "loop", value)?;
        }
        Ok(())
    }
}

/// A `[SameObject]` collection of the HTML descendants of `el` with the
/// given local names, cached on `el` under `key`.
fn descendants_collection(
    vm: &mut Vm,
    el: NodeId,
    key: &str,
    names: &'static [&'static str],
) -> JsResult<ObjRef> {
    let v = rt::wrap::cached(vm, el, key, |vm| {
        Ok(rt::Value::Object(crate::dom::collections::collection(
            vm,
            crate::dom::collections::CollectionKind::Html(el, names, None),
        )))
    })?;
    rt::conv::object(vm, &v)
}

impl g::HTMLDataListElementMethods for Imp {
    fn options(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        descendants_collection(vm, this, "__options", &["option"])
    }
}

impl g::HTMLMapElementMethods for Imp {
    fn areas(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        descendants_collection(vm, this, "__areas", &["area"])
    }
}

impl HTMLTemplateElementMethods for Imp {
    fn shadow_root_mode(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        // Enumerated attribute limited to known values ("open", "closed").
        let v = rt::reflect::get_attr(vm, this, "shadowrootmode")
            .map(|v| v.to_ascii_lowercase())
            .unwrap_or_default();
        Ok(if v == "open" || v == "closed" {
            v
        } else {
            String::new()
        })
    }
    fn set_shadow_root_mode(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "shadowrootmode", &value)
    }
    fn shadow_root_slot_assignment(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(rt::reflect::get_enumerated(
            vm,
            this,
            "shadowrootslotassignment",
            &["named", "manual"],
            "named",
            "named",
        ))
    }
    fn set_shadow_root_slot_assignment(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "shadowrootslotassignment", &value)
    }
    fn content(vm: &mut Vm, this: NodeId) -> JsResult<NodeId> {
        let c = with_dom(vm, |d| d.template_contents(this));
        match c {
            Some(c) => Ok(c),
            None => Ok(with_dom_mut(vm, |d| {
                let doc = d.node_document(this);
                d.create_document_fragment(doc)
            })),
        }
    }
}

impl HTMLScriptElementMethods for Imp {
    fn src(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(match rt::reflect::get_attr(vm, this, "src") {
            Some(v) => resolve_url(vm, this, &v),
            None => String::new(),
        })
    }
    fn set_src(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        crate::dom::attrs::set_attribute_value(vm, this, "src", &value);
        Ok(())
    }
    fn text_content(vm: &mut Vm, this: NodeId) -> JsResult<Option<String>> {
        Ok(with_dom(vm, |d| d.text_content(this)))
    }
    fn set_text_content(vm: &mut Vm, this: NodeId, value: Option<String>) -> JsResult<()> {
        let value = value.unwrap_or_default();
        crate::trusted_types::note_script(vm, this, &value);
        crate::dom::node::string_replace_all(vm, this, &value);
        Ok(())
    }
    fn inner_text(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(crate::view::inner_text(vm, this))
    }
    fn set_inner_text(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        // (Line breaks become elements: they are not in the script's text.)
        let text: String = value.split(['\r', '\n']).collect();
        crate::trusted_types::note_script(vm, this, &text);
        set_inner_text(vm, this, &value);
        Ok(())
    }
    fn text(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(child_text(vm, this))
    }
    fn set_text(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        crate::trusted_types::note_script(vm, this, &value);
        crate::dom::node::string_replace_all(vm, this, &value);
        Ok(())
    }
    fn referrer_policy(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(rt::reflect::get_referrer_policy(vm, this))
    }
    fn set_referrer_policy(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "referrerpolicy", &value)
    }
    fn fetch_priority(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(rt::reflect::get_fetch_priority(vm, this))
    }
    fn set_fetch_priority(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "fetchpriority", &value)
    }
    // https://html.spec.whatwg.org/multipage/scripting.html#dom-script-supports
    fn supports(_vm: &mut Vm, type_: String) -> JsResult<bool> {
        Ok(matches!(type_.as_str(), "classic" | "module" | "importmap"))
    }
}

impl HTMLTitleElementMethods for Imp {
    fn text(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(child_text(vm, this))
    }
    fn set_text(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        crate::dom::node::string_replace_all(vm, this, &value);
        Ok(())
    }
}

// ------------------------------------------------------------ form controls

// The form control interfaces and the activation behaviour live in
// `crate::dom::forms`.
pub use crate::dom::forms::activation;
