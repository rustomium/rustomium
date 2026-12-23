//! The rules for each insertion mode and for foreign content.
//!
//! <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-inhtml>
//! <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-inforeign>

use std::borrow::Cow;

use super::names::{
    APPLET, BODY, BUTTON, CAPTION, COLGROUP, DD, DT, FORM, FRAMESET, H1, H2, H3, H4, H5, H6, HTML,
    LI, MARQUEE, OBJECT, OPTGROUP, OPTION, P, RTC, RUBY, SCRIPT, SELECT, TABLE, TBODY, TD,
    TEMPLATE, TFOOT, TH, THEAD, TR,
};
use super::{
    F_HTML_IP, F_MATHML_TEXT_IP, InsertionMode as Mode, Namespace, NsAttribute, QuirksMode, Scope,
    Step, TreeBuilder, TreeSink, quirks_mode_for_doctype,
};
use crate::tokenizer::{State, Tag, Token};

use Step::{Done, Reprocess};

fn is_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' ')
}

/// Splits `s` into its leading ASCII whitespace and the rest.
fn split_ws(s: &str) -> (&str, &str) {
    let n = s.bytes().take_while(|&b| is_ws(b as char)).count();
    s.split_at(n)
}

/// Splits `s` into its leading non-whitespace run and the rest.
fn split_non_ws(s: &str) -> (&str, &str) {
    let n = s.find(is_ws).unwrap_or(s.len());
    s.split_at(n)
}

/// Only the whitespace characters of `s`.
fn only_ws(s: &str) -> String {
    s.chars().filter(|&c| is_ws(c)).collect()
}

fn plain_attributes(tag: &Tag) -> Vec<NsAttribute> {
    tag.attributes
        .iter()
        .map(|a| NsAttribute::plain(a.name.clone(), a.value.clone()))
        .collect()
}

const HEADINGS: &[super::names::Atom] = &[H1, H2, H3, H4, H5, H6];

impl<S: TreeSink> TreeBuilder<S> {
    /// Processes `token` using the rules for `mode`.
    pub(super) fn step(&mut self, mode: Mode, token: Token) -> Step {
        match mode {
            Mode::Initial => self.initial(token),
            Mode::BeforeHtml => self.before_html(token),
            Mode::BeforeHead => self.before_head(token),
            Mode::InHead => self.in_head(token),
            Mode::InHeadNoscript => self.in_head_noscript(token),
            Mode::AfterHead => self.after_head(token),
            Mode::InBody => self.in_body(token),
            Mode::Text => self.text(token),
            Mode::InTable => self.in_table(token),
            Mode::InTableText => self.in_table_text(token),
            Mode::InCaption => self.in_caption(token),
            Mode::InColumnGroup => self.in_column_group(token),
            Mode::InTableBody => self.in_table_body(token),
            Mode::InRow => self.in_row(token),
            Mode::InCell => self.in_cell(token),
            Mode::InTemplate => self.in_template(token),
            Mode::AfterBody => self.after_body(token),
            Mode::InFrameset => self.in_frameset(token),
            Mode::AfterFrameset => self.after_frameset(token),
            Mode::AfterAfterBody => self.after_after_body(token),
            Mode::AfterAfterFrameset => self.after_after_frameset(token),
        }
    }

    fn set_quirks(&mut self, mode: QuirksMode) {
        self.quirks = mode;
        self.sink.set_quirks_mode(mode);
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-template-contents>
    fn parsing_template_contents(&self) -> bool {
        self.has_template_on_stack()
            || self
                .context
                .is_some_and(|(ns, name, _)| ns == Namespace::Html && name == TEMPLATE)
    }

    fn context_is(&self, name: super::names::Atom) -> bool {
        self.context
            .is_some_and(|(ns, n, _)| ns == Namespace::Html && n == name)
    }

    fn form_pointer_is_set(&self) -> bool {
        self.form.is_some() || self.form_handle.is_some()
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#generic-raw-text-element-parsing-algorithm>
    fn parse_text_element(&mut self, tag: &Tag, state: State) {
        self.insert_html_element(tag);
        self.switch_tokenizer(state);
        self.original_mode = self.mode;
        self.mode = Mode::Text;
    }

    fn clear_stack_back_to(&mut self, names: &[super::names::Atom]) {
        while let Some(current) = self.current() {
            if self.is_html_one_of(current, names) {
                break;
            }
            self.pop();
        }
    }

    // ------------------------------------------------------------------

    /// <https://html.spec.whatwg.org/multipage/parsing.html#the-initial-insertion-mode>
    fn initial(&mut self, token: Token) -> Step {
        match token {
            Token::Characters(s) => {
                let (_, rest) = split_ws(&s);
                if rest.is_empty() {
                    return Done;
                }
                let rest = rest.to_owned();
                self.initial_anything_else();
                Reprocess(Token::Characters(rest))
            }
            Token::Comment(data) => {
                let loc = self.document_loc();
                self.insert_comment(data, Some(loc));
                Done
            }
            Token::ProcessingInstruction { target, data } => {
                let loc = self.document_loc();
                self.insert_processing_instruction(target, data, Some(loc));
                Done
            }
            Token::Doctype(d) => {
                if d.name.as_deref() != Some("html")
                    || d.public_id.is_some()
                    || d.system_id
                        .as_deref()
                        .is_some_and(|s| s != "about:legacy-compat")
                {
                    self.parse_error("bad doctype");
                }
                let node = self.sink.create_doctype(
                    d.name.clone().unwrap_or_default(),
                    d.public_id.clone().unwrap_or_default(),
                    d.system_id.clone().unwrap_or_default(),
                );
                let doc = self.doc.clone();
                self.sink.insert(&doc, None, &node);
                if !self.opts.iframe_srcdoc {
                    self.set_quirks(quirks_mode_for_doctype(&d));
                }
                self.mode = Mode::BeforeHtml;
                Done
            }
            other => {
                self.initial_anything_else();
                Reprocess(other)
            }
        }
    }

    fn initial_anything_else(&mut self) {
        if !self.opts.iframe_srcdoc {
            self.parse_error("missing doctype");
            self.set_quirks(QuirksMode::Quirks);
        }
        self.mode = Mode::BeforeHtml;
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#the-before-html-insertion-mode>
    fn before_html(&mut self, token: Token) -> Step {
        match token {
            Token::Doctype(_) => Done,
            Token::Comment(data) => {
                let loc = self.document_loc();
                self.insert_comment(data, Some(loc));
                Done
            }
            Token::ProcessingInstruction { target, data } => {
                let loc = self.document_loc();
                self.insert_processing_instruction(target, data, Some(loc));
                Done
            }
            Token::Characters(s) => {
                let (_, rest) = split_ws(&s);
                if rest.is_empty() {
                    return Done;
                }
                let rest = rest.to_owned();
                self.before_html_anything_else();
                Reprocess(Token::Characters(rest))
            }
            Token::StartTag(tag) if tag.name == "html" => {
                let id = self.create_html_element(&tag);
                let loc = self.document_loc();
                self.insert_at(&loc, id);
                self.push(id);
                self.mode = Mode::BeforeHead;
                Done
            }
            Token::EndTag(tag) if !matches!(tag.name.as_str(), "head" | "body" | "html" | "br") => {
                self.parse_error("unexpected end tag before html");
                Done
            }
            other => {
                self.before_html_anything_else();
                Reprocess(other)
            }
        }
    }

    fn before_html_anything_else(&mut self) {
        let id = self.create_element(Namespace::Html, "html".to_owned(), Vec::new());
        let loc = self.document_loc();
        self.insert_at(&loc, id);
        self.push(id);
        self.mode = Mode::BeforeHead;
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#the-before-head-insertion-mode>
    fn before_head(&mut self, token: Token) -> Step {
        match token {
            Token::Characters(s) => {
                let (_, rest) = split_ws(&s);
                if rest.is_empty() {
                    return Done;
                }
                let rest = rest.to_owned();
                self.before_head_anything_else();
                Reprocess(Token::Characters(rest))
            }
            Token::Comment(data) => {
                self.insert_comment(data, None);
                Done
            }
            Token::ProcessingInstruction { target, data } => {
                self.insert_processing_instruction(target, data, None);
                Done
            }
            Token::Doctype(_) => Done,
            Token::StartTag(tag) if tag.name == "html" => self.in_body(Token::StartTag(tag)),
            Token::StartTag(tag) if tag.name == "head" => {
                let id = self.insert_html_element(&tag);
                self.head = Some(id);
                self.mode = Mode::InHead;
                Done
            }
            Token::EndTag(tag) if !matches!(tag.name.as_str(), "head" | "body" | "html" | "br") => {
                self.parse_error("unexpected end tag before head");
                Done
            }
            other => {
                self.before_head_anything_else();
                Reprocess(other)
            }
        }
    }

    fn before_head_anything_else(&mut self) {
        let id = self.insert_phantom("head");
        self.head = Some(id);
        self.mode = Mode::InHead;
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-inhead>
    pub(super) fn in_head(&mut self, token: Token) -> Step {
        match token {
            Token::Characters(s) => {
                let (ws, rest) = split_ws(&s);
                self.insert_text(ws);
                if rest.is_empty() {
                    return Done;
                }
                let rest = rest.to_owned();
                self.pop();
                self.mode = Mode::AfterHead;
                Reprocess(Token::Characters(rest))
            }
            Token::Comment(data) => {
                self.insert_comment(data, None);
                Done
            }
            Token::ProcessingInstruction { target, data } => {
                self.insert_processing_instruction(target, data, None);
                Done
            }
            Token::Doctype(_) => Done,
            Token::StartTag(tag) => match tag.name.as_str() {
                "html" => self.in_body(Token::StartTag(tag)),
                "base" | "basefont" | "bgsound" | "link" | "meta" => {
                    self.insert_html_element(&tag);
                    self.pop();
                    Done
                }
                "title" => {
                    self.parse_text_element(&tag, State::Rcdata);
                    Done
                }
                "noscript" if self.opts.scripting => {
                    self.parse_text_element(&tag, State::Rawtext);
                    Done
                }
                "noframes" | "style" => {
                    self.parse_text_element(&tag, State::Rawtext);
                    Done
                }
                "noscript" => {
                    self.insert_html_element(&tag);
                    self.mode = Mode::InHeadNoscript;
                    Done
                }
                "script" => {
                    self.insert_html_element(&tag);
                    self.switch_tokenizer(State::ScriptData);
                    self.original_mode = self.mode;
                    self.mode = Mode::Text;
                    Done
                }
                "template" => {
                    self.insert_template_element(&tag);
                    self.push_marker();
                    self.frameset_ok = false;
                    self.mode = Mode::InTemplate;
                    self.template_modes.push(Mode::InTemplate);
                    Done
                }
                "head" => {
                    self.parse_error("unexpected head");
                    Done
                }
                _ => self.in_head_anything_else(Token::StartTag(tag)),
            },
            Token::EndTag(tag) => match tag.name.as_str() {
                "head" => {
                    self.pop();
                    self.mode = Mode::AfterHead;
                    Done
                }
                "body" | "html" | "br" => self.in_head_anything_else(Token::EndTag(tag)),
                "template" => {
                    if !self.has_template_on_stack() {
                        self.parse_error("unexpected </template>");
                        return Done;
                    }
                    self.generate_all_implied_end_tags_thoroughly();
                    if !self.current_is(TEMPLATE) {
                        self.parse_error("unclosed elements in template");
                    }
                    self.pop_until(TEMPLATE);
                    self.clear_formatting_to_last_marker();
                    self.template_modes.pop();
                    self.reset_insertion_mode();
                    Done
                }
                _ => {
                    self.parse_error("unexpected end tag in head");
                    Done
                }
            },
            Token::Eof => self.in_head_anything_else(Token::Eof),
        }
    }

    fn in_head_anything_else(&mut self, token: Token) -> Step {
        self.pop();
        self.mode = Mode::AfterHead;
        Reprocess(token)
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-inheadnoscript>
    fn in_head_noscript(&mut self, token: Token) -> Step {
        match token {
            Token::Doctype(_) => Done,
            Token::StartTag(tag) if tag.name == "html" => self.in_body(Token::StartTag(tag)),
            Token::EndTag(tag) if tag.name == "noscript" => {
                self.pop();
                self.mode = Mode::InHead;
                Done
            }
            Token::Characters(s) => {
                let (ws, rest) = split_ws(&s);
                self.insert_text(ws);
                if rest.is_empty() {
                    return Done;
                }
                let rest = rest.to_owned();
                self.in_head_noscript_anything_else(Token::Characters(rest))
            }
            token @ (Token::Comment(_) | Token::ProcessingInstruction { .. }) => {
                self.in_head(token)
            }
            Token::StartTag(tag)
                if matches!(
                    tag.name.as_str(),
                    "basefont" | "bgsound" | "link" | "meta" | "noframes" | "style"
                ) =>
            {
                self.in_head(Token::StartTag(tag))
            }
            Token::StartTag(tag) if matches!(tag.name.as_str(), "head" | "noscript") => {
                self.parse_error("unexpected tag in noscript");
                Done
            }
            Token::EndTag(tag) if tag.name != "br" => {
                self.parse_error("unexpected end tag in noscript");
                Done
            }
            other => self.in_head_noscript_anything_else(other),
        }
    }

    fn in_head_noscript_anything_else(&mut self, token: Token) -> Step {
        self.parse_error("unexpected token in noscript");
        self.pop();
        self.mode = Mode::InHead;
        Reprocess(token)
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#the-after-head-insertion-mode>
    fn after_head(&mut self, token: Token) -> Step {
        match token {
            Token::Characters(s) => {
                let (ws, rest) = split_ws(&s);
                self.insert_text(ws);
                if rest.is_empty() {
                    return Done;
                }
                let rest = rest.to_owned();
                self.after_head_anything_else(Token::Characters(rest))
            }
            Token::Comment(data) => {
                self.insert_comment(data, None);
                Done
            }
            Token::ProcessingInstruction { target, data } => {
                self.insert_processing_instruction(target, data, None);
                Done
            }
            Token::Doctype(_) => Done,
            Token::StartTag(tag) => match tag.name.as_str() {
                "html" => self.in_body(Token::StartTag(tag)),
                "body" => {
                    self.insert_html_element(&tag);
                    self.frameset_ok = false;
                    self.mode = Mode::InBody;
                    Done
                }
                "frameset" => {
                    self.insert_html_element(&tag);
                    self.mode = Mode::InFrameset;
                    Done
                }
                "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script"
                | "style" | "template" | "title" => {
                    self.parse_error("head element after head");
                    let Some(head) = self.head else {
                        return self.in_head(Token::StartTag(tag));
                    };
                    self.push(head);
                    let step = self.in_head(Token::StartTag(tag));
                    self.remove_from_stack(head);
                    step
                }
                "head" => {
                    self.parse_error("unexpected head");
                    Done
                }
                _ => self.after_head_anything_else(Token::StartTag(tag)),
            },
            Token::EndTag(tag) => match tag.name.as_str() {
                "template" => self.in_head(Token::EndTag(tag)),
                "body" | "html" | "br" => self.after_head_anything_else(Token::EndTag(tag)),
                _ => {
                    self.parse_error("unexpected end tag after head");
                    Done
                }
            },
            Token::Eof => self.after_head_anything_else(Token::Eof),
        }
    }

    fn after_head_anything_else(&mut self, token: Token) -> Step {
        self.insert_phantom("body");
        self.frameset_ok = true;
        self.mode = Mode::InBody;
        Reprocess(token)
    }

    // ------------------------------------------------------------------
    // In body
    // ------------------------------------------------------------------

    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-inbody>
    pub(super) fn in_body(&mut self, token: Token) -> Step {
        match token {
            Token::Characters(s) => {
                self.in_body_characters(&s);
                Done
            }
            Token::Comment(data) => {
                self.insert_comment(data, None);
                Done
            }
            Token::ProcessingInstruction { target, data } => {
                self.insert_processing_instruction(target, data, None);
                Done
            }
            Token::Doctype(_) => Done,
            Token::StartTag(tag) => self.in_body_start_tag(tag),
            Token::EndTag(tag) => self.in_body_end_tag(tag),
            Token::Eof => {
                if !self.template_modes.is_empty() {
                    return self.in_template(Token::Eof);
                }
                self.stop_parsing();
                Done
            }
        }
    }

    fn in_body_characters(&mut self, s: &str) {
        let text: Cow<'_, str> = if s.contains('\0') {
            self.parse_error("unexpected null character");
            Cow::Owned(s.replace('\0', ""))
        } else {
            Cow::Borrowed(s)
        };
        if text.is_empty() {
            return;
        }
        self.reconstruct_formatting();
        self.insert_text(&text);
        if text.chars().any(|c| !is_ws(c)) {
            self.frameset_ok = false;
        }
    }

    fn in_body_start_tag(&mut self, mut tag: Tag) -> Step {
        match tag.name.as_str() {
            "html" => {
                self.parse_error("unexpected html start tag");
                if !self.has_template_on_stack()
                    && let Some(root) = self.stack.first()
                {
                    let handle = self.handle(root.rec);
                    self.sink
                        .add_attributes_if_missing(&handle, plain_attributes(&tag));
                }
            }
            "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script" | "style"
            | "template" | "title" => return self.in_head(Token::StartTag(tag)),
            "body" => {
                self.parse_error("unexpected body start tag");
                if self.stack.len() > 1
                    && self.is_html(self.stack[1].rec, BODY)
                    && !self.has_template_on_stack()
                {
                    self.frameset_ok = false;
                    let handle = self.handle(self.stack[1].rec);
                    self.sink
                        .add_attributes_if_missing(&handle, plain_attributes(&tag));
                }
            }
            "frameset" => {
                self.parse_error("unexpected frameset start tag");
                if self.stack.len() > 1 && self.is_html(self.stack[1].rec, BODY) && self.frameset_ok
                {
                    let body = self.handle(self.stack[1].rec);
                    self.sink.remove(&body);
                    while self.stack.len() > 1 {
                        self.pop();
                    }
                    self.insert_html_element(&tag);
                    self.mode = Mode::InFrameset;
                }
            }
            "address" | "article" | "aside" | "blockquote" | "center" | "details" | "dialog"
            | "dir" | "div" | "dl" | "fieldset" | "figcaption" | "figure" | "footer" | "header"
            | "hgroup" | "main" | "menu" | "nav" | "ol" | "p" | "search" | "section"
            | "summary" | "ul" => {
                self.close_p_if_in_button_scope();
                self.insert_html_element(&tag);
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.close_p_if_in_button_scope();
                if self.current_is_one_of(HEADINGS) {
                    self.parse_error("nested heading");
                    self.pop();
                }
                self.insert_html_element(&tag);
            }
            "pre" | "listing" => {
                self.close_p_if_in_button_scope();
                self.insert_html_element(&tag);
                self.ignore_lf = true;
                self.frameset_ok = false;
            }
            "form" => {
                let in_template = self.parsing_template_contents();
                if self.form_pointer_is_set() && !in_template {
                    self.parse_error("nested form");
                } else {
                    self.close_p_if_in_button_scope();
                    let id = self.insert_html_element(&tag);
                    if !in_template {
                        self.set_form(Some(id));
                    }
                }
            }
            "li" => {
                self.frameset_ok = false;
                for i in (0..self.stack.len()).rev() {
                    let node = self.stack[i].rec;
                    if self.is_html(node, LI) {
                        self.generate_implied_end_tags(Some(LI));
                        if !self.current_is(LI) {
                            self.parse_error("unclosed elements in li");
                        }
                        self.pop_until(LI);
                        break;
                    }
                    if self.rec(node).flags & super::F_SPECIAL != 0
                        && !self
                            .is_html_one_of(node, &[super::names::ADDRESS, super::names::DIV, P])
                    {
                        break;
                    }
                }
                self.close_p_if_in_button_scope();
                self.insert_html_element(&tag);
            }
            "dd" | "dt" => {
                self.frameset_ok = false;
                for i in (0..self.stack.len()).rev() {
                    let node = self.stack[i].rec;
                    if self.is_html_one_of(node, &[DD, DT]) {
                        let name = self.rec(node).name;
                        self.generate_implied_end_tags(Some(name));
                        if !self.current_is(name) {
                            self.parse_error("unclosed elements in dd/dt");
                        }
                        self.pop_until(name);
                        break;
                    }
                    if self.rec(node).flags & super::F_SPECIAL != 0
                        && !self
                            .is_html_one_of(node, &[super::names::ADDRESS, super::names::DIV, P])
                    {
                        break;
                    }
                }
                self.close_p_if_in_button_scope();
                self.insert_html_element(&tag);
            }
            "plaintext" => {
                self.close_p_if_in_button_scope();
                self.insert_html_element(&tag);
                self.switch_tokenizer(State::Plaintext);
            }
            "button" => {
                if self.in_scope(BUTTON, Scope::Default) {
                    self.parse_error("nested button");
                    self.generate_implied_end_tags(None);
                    self.pop_until(BUTTON);
                }
                self.reconstruct_formatting();
                self.insert_html_element(&tag);
                self.frameset_ok = false;
            }
            "a" => {
                if let Some(existing) = self.formatting_after_last_marker("a") {
                    self.parse_error("nested a");
                    self.adoption_agency("a");
                    if self.afe_contains(existing) {
                        self.afe_remove(existing);
                    }
                    if self.on_stack(existing) {
                        self.remove_from_stack(existing);
                    }
                }
                self.reconstruct_formatting();
                let id = self.insert_html_element(&tag);
                self.push_formatting(id, &tag);
            }
            "b" | "big" | "code" | "em" | "font" | "i" | "s" | "small" | "strike" | "strong"
            | "tt" | "u" => {
                self.reconstruct_formatting();
                let id = self.insert_html_element(&tag);
                self.push_formatting(id, &tag);
            }
            "nobr" => {
                self.reconstruct_formatting();
                if self.in_scope(super::names::NOBR, Scope::Default) {
                    self.parse_error("nested nobr");
                    if !self.adoption_agency("nobr") {
                        self.any_other_end_tag("nobr");
                    }
                    self.reconstruct_formatting();
                }
                let id = self.insert_html_element(&tag);
                self.push_formatting(id, &tag);
            }
            "applet" | "marquee" | "object" => {
                self.reconstruct_formatting();
                self.insert_html_element(&tag);
                self.push_marker();
                self.frameset_ok = false;
            }
            "table" => {
                if self.quirks != QuirksMode::Quirks {
                    self.close_p_if_in_button_scope();
                }
                self.insert_html_element(&tag);
                self.frameset_ok = false;
                self.mode = Mode::InTable;
            }
            "area" | "br" | "embed" | "img" | "keygen" | "wbr" => {
                self.reconstruct_formatting();
                self.insert_html_element(&tag);
                self.pop();
                self.frameset_ok = false;
            }
            "input" => {
                if self.context_is(SELECT) {
                    self.parse_error("input in select fragment");
                    return Done;
                }
                if self.in_scope(SELECT, Scope::Default) {
                    self.parse_error("input in select");
                    self.pop_until(SELECT);
                }
                self.reconstruct_formatting();
                self.insert_html_element(&tag);
                self.pop();
                if !tag
                    .attribute("type")
                    .is_some_and(|t| t.eq_ignore_ascii_case("hidden"))
                {
                    self.frameset_ok = false;
                }
            }
            "param" | "source" | "track" => {
                self.insert_html_element(&tag);
                self.pop();
            }
            "hr" => {
                self.close_p_if_in_button_scope();
                if self.in_scope(SELECT, Scope::Default) {
                    self.generate_implied_end_tags(None);
                    if self.in_scope(OPTION, Scope::Default)
                        || self.in_scope(OPTGROUP, Scope::Default)
                    {
                        self.parse_error("hr in option");
                    }
                }
                self.insert_html_element(&tag);
                self.pop();
                self.frameset_ok = false;
            }
            "image" => {
                self.parse_error("image start tag");
                tag.name = "img".to_owned();
                return self.in_body_start_tag(tag);
            }
            "textarea" => {
                self.insert_html_element(&tag);
                self.ignore_lf = true;
                self.switch_tokenizer(State::Rcdata);
                self.original_mode = self.mode;
                self.frameset_ok = false;
                self.mode = Mode::Text;
            }
            "xmp" => {
                self.close_p_if_in_button_scope();
                self.reconstruct_formatting();
                self.frameset_ok = false;
                self.parse_text_element(&tag, State::Rawtext);
            }
            "iframe" => {
                self.frameset_ok = false;
                self.parse_text_element(&tag, State::Rawtext);
            }
            "noembed" => self.parse_text_element(&tag, State::Rawtext),
            "noscript" if self.opts.scripting => self.parse_text_element(&tag, State::Rawtext),
            "select" => {
                if self.context_is(SELECT) {
                    self.parse_error("select in select fragment");
                } else if self.in_scope(SELECT, Scope::Default) {
                    self.parse_error("nested select");
                    self.pop_until(SELECT);
                } else {
                    self.reconstruct_formatting();
                    self.insert_html_element(&tag);
                    self.frameset_ok = false;
                }
            }
            "option" => {
                if self.in_scope(SELECT, Scope::Default) {
                    self.generate_implied_end_tags(Some(OPTGROUP));
                    if self.in_scope(OPTION, Scope::Default) {
                        self.parse_error("nested option");
                    }
                } else if self.current_is(OPTION) {
                    self.pop();
                }
                self.reconstruct_formatting();
                self.insert_html_element(&tag);
            }
            "optgroup" => {
                if self.in_scope(SELECT, Scope::Default) {
                    self.generate_implied_end_tags(None);
                    if self.in_scope(OPTION, Scope::Default)
                        || self.in_scope(OPTGROUP, Scope::Default)
                    {
                        self.parse_error("nested optgroup");
                    }
                } else if self.current_is(OPTION) {
                    self.pop();
                }
                self.reconstruct_formatting();
                self.insert_html_element(&tag);
            }
            "rb" | "rtc" => {
                if self.in_scope(RUBY, Scope::Default) {
                    self.generate_implied_end_tags(None);
                    if !self.current_is(RUBY) {
                        self.parse_error("unclosed elements in ruby");
                    }
                }
                self.insert_html_element(&tag);
            }
            "rp" | "rt" => {
                if self.in_scope(RUBY, Scope::Default) {
                    self.generate_implied_end_tags(Some(RTC));
                    if !self.current_is_one_of(&[RTC, RUBY]) {
                        self.parse_error("unclosed elements in ruby");
                    }
                }
                self.insert_html_element(&tag);
            }
            "math" => {
                self.reconstruct_formatting();
                self.insert_foreign_element(&tag, Namespace::MathMl);
                if tag.self_closing {
                    self.pop();
                }
            }
            "svg" => {
                self.reconstruct_formatting();
                self.insert_foreign_element(&tag, Namespace::Svg);
                if tag.self_closing {
                    self.pop();
                }
            }
            "caption" | "col" | "colgroup" | "frame" | "head" | "tbody" | "td" | "tfoot" | "th"
            | "thead" | "tr" => {
                self.parse_error("unexpected table/head tag in body");
            }
            _ => {
                self.reconstruct_formatting();
                self.insert_html_element(&tag);
            }
        }
        Done
    }

    /// True if the stack has a body element in scope; otherwise a parse error.
    fn body_end_tag_allowed(&mut self) -> bool {
        if !self.in_scope(BODY, Scope::Default) {
            self.parse_error("end tag without body in scope");
            return false;
        }
        true
    }

    fn in_body_end_tag(&mut self, tag: Tag) -> Step {
        match tag.name.as_str() {
            "template" => return self.in_head(Token::EndTag(tag)),
            "body" => {
                if self.body_end_tag_allowed() {
                    self.mode = Mode::AfterBody;
                }
            }
            "html" => {
                if self.body_end_tag_allowed() {
                    self.mode = Mode::AfterBody;
                    return Reprocess(Token::EndTag(tag));
                }
            }
            "address" | "article" | "aside" | "blockquote" | "button" | "center" | "details"
            | "dialog" | "dir" | "div" | "dl" | "fieldset" | "figcaption" | "figure" | "footer"
            | "header" | "hgroup" | "listing" | "main" | "menu" | "nav" | "ol" | "pre"
            | "search" | "section" | "select" | "summary" | "ul" => {
                let Some(name) = self.atoms.get(&tag.name) else {
                    return Done;
                };
                if !self.in_scope(name, Scope::Default) {
                    self.parse_error("end tag not in scope");
                    return Done;
                }
                self.generate_implied_end_tags(None);
                if !self.current_is(name) {
                    self.parse_error("unclosed elements");
                }
                self.pop_until(name);
            }
            "form" => {
                if self.parsing_template_contents() {
                    if !self.in_scope(FORM, Scope::Default) {
                        self.parse_error("form end tag not in scope");
                        return Done;
                    }
                    self.generate_implied_end_tags(None);
                    if !self.current_is(FORM) {
                        self.parse_error("unclosed elements in form");
                    }
                    self.pop_until(FORM);
                } else {
                    let node = self.form;
                    self.set_form(None);
                    // Keep the record alive while we still use it below.
                    let Some(node) =
                        node.filter(|&n| self.is_live(n) && self.rec_in_scope(n, Scope::Default))
                    else {
                        self.parse_error("form end tag without open form");
                        return Done;
                    };
                    self.generate_implied_end_tags(None);
                    if self.current() != Some(node) {
                        self.parse_error("unclosed elements in form");
                    }
                    self.remove_from_stack(node);
                }
            }
            "p" => {
                if !self.in_scope(P, Scope::Button) {
                    self.parse_error("p end tag without p");
                    self.insert_phantom("p");
                }
                self.close_p_element();
            }
            "li" => {
                if !self.in_scope(LI, Scope::ListItem) {
                    self.parse_error("li end tag not in scope");
                    return Done;
                }
                self.generate_implied_end_tags(Some(LI));
                if !self.current_is(LI) {
                    self.parse_error("unclosed elements in li");
                }
                self.pop_until(LI);
            }
            "dd" | "dt" => {
                let name = if tag.name == "dd" { DD } else { DT };
                if !self.in_scope(name, Scope::Default) {
                    self.parse_error("end tag not in scope");
                    return Done;
                }
                self.generate_implied_end_tags(Some(name));
                if !self.current_is(name) {
                    self.parse_error("unclosed elements");
                }
                self.pop_until(name);
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                if !self.in_scope_any(HEADINGS, Scope::Default) {
                    self.parse_error("heading end tag not in scope");
                    return Done;
                }
                self.generate_implied_end_tags(None);
                if !self
                    .current()
                    .is_some_and(|c| self.atoms.name(self.rec(c).name) == tag.name)
                {
                    self.parse_error("unclosed elements in heading");
                }
                self.pop_until_one_of(HEADINGS);
            }
            "a" | "b" | "big" | "code" | "em" | "font" | "i" | "nobr" | "s" | "small"
            | "strike" | "strong" | "tt" | "u" => {
                if !self.adoption_agency(&tag.name) {
                    self.any_other_end_tag(&tag.name);
                }
            }
            "applet" | "marquee" | "object" => {
                let name = match tag.name.as_str() {
                    "applet" => APPLET,
                    "marquee" => MARQUEE,
                    _ => OBJECT,
                };
                if !self.in_scope(name, Scope::Default) {
                    self.parse_error("end tag not in scope");
                    return Done;
                }
                self.generate_implied_end_tags(None);
                if !self.current_is(name) {
                    self.parse_error("unclosed elements");
                }
                self.pop_until(name);
                self.clear_formatting_to_last_marker();
            }
            "br" => {
                self.parse_error("br end tag");
                self.reconstruct_formatting();
                self.insert_phantom("br");
                self.pop();
                self.frameset_ok = false;
            }
            _ => self.any_other_end_tag(&tag.name),
        }
        Done
    }

    /// "Any other end tag" in the "in body" insertion mode.
    fn any_other_end_tag(&mut self, name: &str) {
        let Some(atom) = self.atoms.get(name) else {
            self.parse_error("end tag without open element");
            return;
        };
        let Some(index) = self.last_index_of(atom) else {
            self.parse_error("end tag without open element");
            return;
        };
        let special = self.boundary(Scope::Special);
        if special != super::NONE && (index as u32) < special {
            self.parse_error("end tag crosses a special element");
            return;
        }
        self.generate_implied_end_tags(Some(atom));
        if self.stack.len() != index + 1 {
            self.parse_error("unclosed elements");
        }
        while self.stack.len() > index {
            self.pop();
        }
    }

    // ------------------------------------------------------------------
    // Text and tables
    // ------------------------------------------------------------------

    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-incdata>
    fn text(&mut self, token: Token) -> Step {
        match token {
            Token::Characters(s) => {
                self.insert_text(&s);
                Done
            }
            Token::Eof => {
                self.parse_error("eof in text");
                self.pop();
                self.mode = self.original_mode;
                Reprocess(Token::Eof)
            }
            Token::EndTag(tag) => {
                let script = tag.name == "script" && self.current_is(SCRIPT);
                let popped = self.current().map(|c| self.handle(c));
                self.pop();
                self.mode = self.original_mode;
                if script {
                    self.pending_script = popped;
                }
                Done
            }
            _ => Done,
        }
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-intable>
    fn in_table(&mut self, token: Token) -> Step {
        match token {
            Token::Characters(s)
                if self.current_is_one_of(&[TABLE, TBODY, TEMPLATE, TFOOT, THEAD, TR]) =>
            {
                self.pending_table_text.clear();
                self.pending_table_text_dirty = false;
                self.original_mode = self.mode;
                self.mode = Mode::InTableText;
                Reprocess(Token::Characters(s))
            }
            Token::Comment(data) => {
                self.insert_comment(data, None);
                Done
            }
            Token::ProcessingInstruction { target, data } => {
                self.insert_processing_instruction(target, data, None);
                Done
            }
            Token::Doctype(_) => Done,
            Token::StartTag(tag) => match tag.name.as_str() {
                "caption" => {
                    self.clear_stack_back_to(&[TABLE, TEMPLATE, HTML]);
                    self.push_marker();
                    self.insert_html_element(&tag);
                    self.mode = Mode::InCaption;
                    Done
                }
                "colgroup" => {
                    self.clear_stack_back_to(&[TABLE, TEMPLATE, HTML]);
                    self.insert_html_element(&tag);
                    self.mode = Mode::InColumnGroup;
                    Done
                }
                "col" => {
                    self.clear_stack_back_to(&[TABLE, TEMPLATE, HTML]);
                    self.insert_phantom("colgroup");
                    self.mode = Mode::InColumnGroup;
                    Reprocess(Token::StartTag(tag))
                }
                "tbody" | "tfoot" | "thead" => {
                    self.clear_stack_back_to(&[TABLE, TEMPLATE, HTML]);
                    self.insert_html_element(&tag);
                    self.mode = Mode::InTableBody;
                    Done
                }
                "td" | "th" | "tr" => {
                    self.clear_stack_back_to(&[TABLE, TEMPLATE, HTML]);
                    self.insert_phantom("tbody");
                    self.mode = Mode::InTableBody;
                    Reprocess(Token::StartTag(tag))
                }
                "table" => {
                    self.parse_error("nested table");
                    if !self.in_scope(TABLE, Scope::Table) {
                        return Done;
                    }
                    self.pop_until(TABLE);
                    self.reset_insertion_mode();
                    Reprocess(Token::StartTag(tag))
                }
                "style" | "script" | "template" => self.in_head(Token::StartTag(tag)),
                "input"
                    if tag
                        .attribute("type")
                        .is_some_and(|t| t.eq_ignore_ascii_case("hidden")) =>
                {
                    self.parse_error("hidden input in table");
                    self.insert_html_element(&tag);
                    self.pop();
                    Done
                }
                "form" => {
                    self.parse_error("form in table");
                    let in_template = self.parsing_template_contents();
                    if self.form_pointer_is_set() && !in_template {
                        return Done;
                    }
                    let id = self.insert_html_element(&tag);
                    if !in_template {
                        self.set_form(Some(id));
                    }
                    self.pop();
                    Done
                }
                _ => self.in_table_anything_else(Token::StartTag(tag)),
            },
            Token::EndTag(tag) => match tag.name.as_str() {
                "table" => {
                    if !self.in_scope(TABLE, Scope::Table) {
                        self.parse_error("table end tag not in scope");
                        return Done;
                    }
                    self.pop_until(TABLE);
                    self.reset_insertion_mode();
                    Done
                }
                "body" | "caption" | "col" | "colgroup" | "html" | "tbody" | "td" | "tfoot"
                | "th" | "thead" | "tr" => {
                    self.parse_error("unexpected end tag in table");
                    Done
                }
                "template" => self.in_head(Token::EndTag(tag)),
                _ => self.in_table_anything_else(Token::EndTag(tag)),
            },
            Token::Eof => self.in_body(Token::Eof),
            other => self.in_table_anything_else(other),
        }
    }

    fn in_table_anything_else(&mut self, token: Token) -> Step {
        self.parse_error("foster-parented content in table");
        let saved = self.foster_parenting;
        self.foster_parenting = true;
        let step = self.in_body(token);
        self.foster_parenting = saved;
        step
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-intabletext>
    fn in_table_text(&mut self, token: Token) -> Step {
        if let Token::Characters(s) = &token {
            for c in s.chars() {
                if c == '\0' {
                    self.parse_error("unexpected null character");
                    continue;
                }
                if !is_ws(c) {
                    self.pending_table_text_dirty = true;
                }
                self.pending_table_text.push(c);
            }
            return Done;
        }
        let text = std::mem::take(&mut self.pending_table_text);
        if self.pending_table_text_dirty {
            self.parse_error("non-whitespace text in table");
            let saved = self.foster_parenting;
            self.foster_parenting = true;
            self.in_body_characters(&text);
            self.foster_parenting = saved;
        } else {
            self.insert_text(&text);
        }
        self.pending_table_text_dirty = false;
        self.mode = self.original_mode;
        Reprocess(token)
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-incaption>
    fn in_caption(&mut self, token: Token) -> Step {
        let closes_caption = match &token {
            Token::EndTag(t) => t.name == "caption" || t.name == "table",
            Token::StartTag(t) => matches!(
                t.name.as_str(),
                "caption" | "col" | "colgroup" | "tbody" | "td" | "tfoot" | "th" | "thead" | "tr"
            ),
            _ => false,
        };
        if closes_caption {
            if !self.in_scope(CAPTION, Scope::Table) {
                self.parse_error("caption not in scope");
                return Done;
            }
            self.generate_implied_end_tags(None);
            if !self.current_is(CAPTION) {
                self.parse_error("unclosed elements in caption");
            }
            self.pop_until(CAPTION);
            self.clear_formatting_to_last_marker();
            self.mode = Mode::InTable;
            return match token {
                Token::EndTag(t) if t.name == "caption" => Done,
                other => Reprocess(other),
            };
        }
        match token {
            Token::EndTag(t)
                if matches!(
                    t.name.as_str(),
                    "body"
                        | "col"
                        | "colgroup"
                        | "html"
                        | "tbody"
                        | "td"
                        | "tfoot"
                        | "th"
                        | "thead"
                        | "tr"
                ) =>
            {
                self.parse_error("unexpected end tag in caption");
                Done
            }
            other => self.in_body(other),
        }
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-incolgroup>
    fn in_column_group(&mut self, token: Token) -> Step {
        match token {
            Token::Characters(s) => {
                let (ws, rest) = split_ws(&s);
                self.insert_text(ws);
                if rest.is_empty() {
                    return Done;
                }
                if !self.current_is(COLGROUP) {
                    self.parse_error("text in column group");
                    let (_, after) = split_non_ws(rest);
                    return if after.is_empty() {
                        Done
                    } else {
                        Reprocess(Token::Characters(after.to_owned()))
                    };
                }
                let rest = rest.to_owned();
                self.pop();
                self.mode = Mode::InTable;
                Reprocess(Token::Characters(rest))
            }
            Token::Comment(data) => {
                self.insert_comment(data, None);
                Done
            }
            Token::ProcessingInstruction { target, data } => {
                self.insert_processing_instruction(target, data, None);
                Done
            }
            Token::Doctype(_) => Done,
            Token::StartTag(tag) if tag.name == "html" => self.in_body(Token::StartTag(tag)),
            Token::StartTag(tag) if tag.name == "col" => {
                self.insert_html_element(&tag);
                self.pop();
                Done
            }
            Token::EndTag(tag) if tag.name == "colgroup" => {
                if !self.current_is(COLGROUP) {
                    self.parse_error("colgroup end tag without colgroup");
                    return Done;
                }
                self.pop();
                self.mode = Mode::InTable;
                Done
            }
            Token::EndTag(tag) if tag.name == "col" => {
                self.parse_error("col end tag");
                Done
            }
            Token::StartTag(tag) if tag.name == "template" => self.in_head(Token::StartTag(tag)),
            Token::EndTag(tag) if tag.name == "template" => self.in_head(Token::EndTag(tag)),
            Token::Eof => self.in_body(Token::Eof),
            other => {
                if !self.current_is(COLGROUP) {
                    self.parse_error("unexpected token in column group");
                    return Done;
                }
                self.pop();
                self.mode = Mode::InTable;
                Reprocess(other)
            }
        }
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-intbody>
    fn in_table_body(&mut self, token: Token) -> Step {
        const CONTEXT: &[super::names::Atom] = &[TBODY, TFOOT, THEAD, TEMPLATE, HTML];
        match token {
            Token::StartTag(tag) if tag.name == "tr" => {
                self.clear_stack_back_to(CONTEXT);
                self.insert_html_element(&tag);
                self.mode = Mode::InRow;
                Done
            }
            Token::StartTag(tag) if tag.name == "th" || tag.name == "td" => {
                self.parse_error("cell without row");
                self.clear_stack_back_to(CONTEXT);
                self.insert_phantom("tr");
                self.mode = Mode::InRow;
                Reprocess(Token::StartTag(tag))
            }
            Token::EndTag(tag) if matches!(tag.name.as_str(), "tbody" | "tfoot" | "thead") => {
                let name = match tag.name.as_str() {
                    "tbody" => TBODY,
                    "tfoot" => TFOOT,
                    _ => THEAD,
                };
                if !self.in_scope(name, Scope::Table) {
                    self.parse_error("table section end tag not in scope");
                    return Done;
                }
                self.clear_stack_back_to(CONTEXT);
                self.pop();
                self.mode = Mode::InTable;
                Done
            }
            Token::StartTag(ref tag)
                if matches!(
                    tag.name.as_str(),
                    "caption" | "col" | "colgroup" | "tbody" | "tfoot" | "thead"
                ) =>
            {
                self.close_table_body(token)
            }
            Token::EndTag(ref tag) if tag.name == "table" => self.close_table_body(token),
            Token::EndTag(tag)
                if matches!(
                    tag.name.as_str(),
                    "body" | "caption" | "col" | "colgroup" | "html" | "td" | "th" | "tr"
                ) =>
            {
                self.parse_error("unexpected end tag in table body");
                Done
            }
            other => self.in_table(other),
        }
    }

    fn close_table_body(&mut self, token: Token) -> Step {
        if !self.in_scope_any(&[TBODY, THEAD, TFOOT], Scope::Table) {
            self.parse_error("no table section in scope");
            return Done;
        }
        self.clear_stack_back_to(&[TBODY, TFOOT, THEAD, TEMPLATE, HTML]);
        self.pop();
        self.mode = Mode::InTable;
        Reprocess(token)
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-intr>
    fn in_row(&mut self, token: Token) -> Step {
        const CONTEXT: &[super::names::Atom] = &[TR, TEMPLATE, HTML];
        match token {
            Token::StartTag(tag) if tag.name == "th" || tag.name == "td" => {
                self.clear_stack_back_to(CONTEXT);
                self.insert_html_element(&tag);
                self.mode = Mode::InCell;
                self.push_marker();
                Done
            }
            Token::EndTag(tag) if tag.name == "tr" => {
                if !self.in_scope(TR, Scope::Table) {
                    self.parse_error("tr end tag not in scope");
                    return Done;
                }
                self.clear_stack_back_to(CONTEXT);
                self.pop();
                self.mode = Mode::InTableBody;
                Done
            }
            Token::StartTag(ref tag)
                if matches!(
                    tag.name.as_str(),
                    "caption" | "col" | "colgroup" | "tbody" | "tfoot" | "thead" | "tr"
                ) =>
            {
                self.close_row(token)
            }
            Token::EndTag(ref tag) if tag.name == "table" => self.close_row(token),
            Token::EndTag(ref tag) if matches!(tag.name.as_str(), "tbody" | "tfoot" | "thead") => {
                let name = match tag.name.as_str() {
                    "tbody" => TBODY,
                    "tfoot" => TFOOT,
                    _ => THEAD,
                };
                if !self.in_scope(name, Scope::Table) {
                    self.parse_error("table section end tag not in scope");
                    return Done;
                }
                self.close_row(token)
            }
            Token::EndTag(tag)
                if matches!(
                    tag.name.as_str(),
                    "body" | "caption" | "col" | "colgroup" | "html" | "td" | "th"
                ) =>
            {
                self.parse_error("unexpected end tag in row");
                Done
            }
            other => self.in_table(other),
        }
    }

    fn close_row(&mut self, token: Token) -> Step {
        if !self.in_scope(TR, Scope::Table) {
            self.parse_error("tr not in scope");
            return Done;
        }
        self.clear_stack_back_to(&[TR, TEMPLATE, HTML]);
        self.pop();
        self.mode = Mode::InTableBody;
        Reprocess(token)
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-intd>
    fn in_cell(&mut self, token: Token) -> Step {
        match token {
            Token::EndTag(tag) if tag.name == "td" || tag.name == "th" => {
                let name = if tag.name == "td" { TD } else { TH };
                if !self.in_scope(name, Scope::Table) {
                    self.parse_error("cell end tag not in scope");
                    return Done;
                }
                self.generate_implied_end_tags(None);
                if !self.current_is(name) {
                    self.parse_error("unclosed elements in cell");
                }
                self.pop_until(name);
                self.clear_formatting_to_last_marker();
                self.mode = Mode::InRow;
                Done
            }
            Token::StartTag(ref tag)
                if matches!(
                    tag.name.as_str(),
                    "caption"
                        | "col"
                        | "colgroup"
                        | "tbody"
                        | "td"
                        | "tfoot"
                        | "th"
                        | "thead"
                        | "tr"
                ) =>
            {
                if !self.in_scope_any(&[TD, TH], Scope::Table) {
                    self.parse_error("no cell in scope");
                    return Done;
                }
                self.close_cell();
                Reprocess(token)
            }
            Token::EndTag(tag)
                if matches!(
                    tag.name.as_str(),
                    "body" | "caption" | "col" | "colgroup" | "html"
                ) =>
            {
                self.parse_error("unexpected end tag in cell");
                Done
            }
            Token::EndTag(ref tag)
                if matches!(
                    tag.name.as_str(),
                    "table" | "tbody" | "tfoot" | "thead" | "tr"
                ) =>
            {
                let name = match tag.name.as_str() {
                    "table" => TABLE,
                    "tbody" => TBODY,
                    "tfoot" => TFOOT,
                    "thead" => THEAD,
                    _ => TR,
                };
                if !self.in_scope(name, Scope::Table) {
                    self.parse_error("end tag not in table scope");
                    return Done;
                }
                self.close_cell();
                Reprocess(token)
            }
            other => self.in_body(other),
        }
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#close-the-cell>
    fn close_cell(&mut self) {
        self.generate_implied_end_tags(None);
        if !self.current_is_one_of(&[TD, TH]) {
            self.parse_error("unclosed elements in cell");
        }
        self.pop_until_one_of(&[TD, TH]);
        self.clear_formatting_to_last_marker();
        self.mode = Mode::InRow;
    }

    // ------------------------------------------------------------------
    // Template, after body, framesets
    // ------------------------------------------------------------------

    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-intemplate>
    pub(super) fn in_template(&mut self, token: Token) -> Step {
        match token {
            token @ (Token::Characters(_)
            | Token::Comment(_)
            | Token::ProcessingInstruction { .. }
            | Token::Doctype(_)) => self.in_body(token),
            Token::StartTag(tag) => {
                let new_mode = match tag.name.as_str() {
                    "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script"
                    | "style" | "template" | "title" => return self.in_head(Token::StartTag(tag)),
                    "caption" | "colgroup" | "tbody" | "tfoot" | "thead" => Mode::InTable,
                    "col" => Mode::InColumnGroup,
                    "tr" => Mode::InTableBody,
                    "td" | "th" => Mode::InRow,
                    _ => Mode::InBody,
                };
                self.template_modes.pop();
                self.template_modes.push(new_mode);
                self.mode = new_mode;
                Reprocess(Token::StartTag(tag))
            }
            Token::EndTag(tag) if tag.name == "template" => self.in_head(Token::EndTag(tag)),
            Token::EndTag(_) => {
                self.parse_error("unexpected end tag in template");
                Done
            }
            Token::Eof => {
                if !self.has_template_on_stack() {
                    self.stop_parsing();
                    return Done;
                }
                self.parse_error("eof in template");
                self.pop_until(TEMPLATE);
                self.clear_formatting_to_last_marker();
                self.template_modes.pop();
                self.reset_insertion_mode();
                Reprocess(Token::Eof)
            }
        }
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-afterbody>
    fn after_body(&mut self, token: Token) -> Step {
        match token {
            Token::Characters(s) => {
                let (ws, rest) = split_ws(&s);
                if !ws.is_empty() {
                    self.in_body_characters(ws);
                }
                if rest.is_empty() {
                    return Done;
                }
                self.parse_error("text after body");
                self.mode = Mode::InBody;
                Reprocess(Token::Characters(rest.to_owned()))
            }
            Token::Comment(data) => {
                let loc = self.html_element_loc();
                self.insert_comment(data, Some(loc));
                Done
            }
            Token::ProcessingInstruction { target, data } => {
                let loc = self.html_element_loc();
                self.insert_processing_instruction(target, data, Some(loc));
                Done
            }
            Token::Doctype(_) => Done,
            Token::StartTag(tag) if tag.name == "html" => self.in_body(Token::StartTag(tag)),
            Token::EndTag(tag) if tag.name == "html" => {
                if self.context.is_some() {
                    self.parse_error("html end tag in fragment");
                } else {
                    self.mode = Mode::AfterAfterBody;
                }
                Done
            }
            Token::Eof => {
                self.stop_parsing();
                Done
            }
            other => {
                self.parse_error("content after body");
                self.mode = Mode::InBody;
                Reprocess(other)
            }
        }
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-inframeset>
    fn in_frameset(&mut self, token: Token) -> Step {
        match token {
            Token::Characters(s) => {
                let ws = only_ws(&s);
                self.insert_text(&ws);
                Done
            }
            Token::Comment(data) => {
                self.insert_comment(data, None);
                Done
            }
            Token::ProcessingInstruction { target, data } => {
                self.insert_processing_instruction(target, data, None);
                Done
            }
            Token::Doctype(_) => Done,
            Token::StartTag(tag) => match tag.name.as_str() {
                "html" => self.in_body(Token::StartTag(tag)),
                "frameset" => {
                    self.insert_html_element(&tag);
                    Done
                }
                "frame" => {
                    self.insert_html_element(&tag);
                    self.pop();
                    Done
                }
                "noframes" => self.in_head(Token::StartTag(tag)),
                _ => {
                    self.parse_error("unexpected start tag in frameset");
                    Done
                }
            },
            Token::EndTag(tag) if tag.name == "frameset" => {
                if self.stack.len() <= 1 {
                    self.parse_error("frameset end tag in fragment");
                    return Done;
                }
                self.pop();
                if self.context.is_none() && !self.current_is(FRAMESET) {
                    self.mode = Mode::AfterFrameset;
                }
                Done
            }
            Token::EndTag(_) => {
                self.parse_error("unexpected end tag in frameset");
                Done
            }
            Token::Eof => {
                self.stop_parsing();
                Done
            }
        }
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-afterframeset>
    fn after_frameset(&mut self, token: Token) -> Step {
        match token {
            Token::Characters(s) => {
                let ws = only_ws(&s);
                self.insert_text(&ws);
                Done
            }
            Token::Comment(data) => {
                self.insert_comment(data, None);
                Done
            }
            Token::ProcessingInstruction { target, data } => {
                self.insert_processing_instruction(target, data, None);
                Done
            }
            Token::Doctype(_) => Done,
            Token::StartTag(tag) if tag.name == "html" => self.in_body(Token::StartTag(tag)),
            Token::EndTag(tag) if tag.name == "html" => {
                self.mode = Mode::AfterAfterFrameset;
                Done
            }
            Token::StartTag(tag) if tag.name == "noframes" => self.in_head(Token::StartTag(tag)),
            Token::Eof => {
                self.stop_parsing();
                Done
            }
            _ => {
                self.parse_error("unexpected token after frameset");
                Done
            }
        }
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#the-after-after-body-insertion-mode>
    fn after_after_body(&mut self, token: Token) -> Step {
        match token {
            Token::Comment(data) => {
                let loc = self.document_loc();
                self.insert_comment(data, Some(loc));
                Done
            }
            Token::ProcessingInstruction { target, data } => {
                let loc = self.document_loc();
                self.insert_processing_instruction(target, data, Some(loc));
                Done
            }
            Token::Doctype(_) => Done,
            Token::Characters(s) => {
                let (ws, rest) = split_ws(&s);
                if !ws.is_empty() {
                    self.in_body_characters(ws);
                }
                if rest.is_empty() {
                    return Done;
                }
                self.parse_error("text after html");
                self.mode = Mode::InBody;
                Reprocess(Token::Characters(rest.to_owned()))
            }
            Token::StartTag(tag) if tag.name == "html" => self.in_body(Token::StartTag(tag)),
            Token::Eof => {
                self.stop_parsing();
                Done
            }
            other => {
                self.parse_error("content after html");
                self.mode = Mode::InBody;
                Reprocess(other)
            }
        }
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#the-after-after-frameset-insertion-mode>
    fn after_after_frameset(&mut self, token: Token) -> Step {
        match token {
            Token::Comment(data) => {
                let loc = self.document_loc();
                self.insert_comment(data, Some(loc));
                Done
            }
            Token::ProcessingInstruction { target, data } => {
                let loc = self.document_loc();
                self.insert_processing_instruction(target, data, Some(loc));
                Done
            }
            Token::Doctype(_) => Done,
            Token::Characters(s) => {
                let ws = only_ws(&s);
                if !ws.is_empty() {
                    self.in_body_characters(&ws);
                }
                Done
            }
            Token::StartTag(tag) if tag.name == "html" => self.in_body(Token::StartTag(tag)),
            Token::StartTag(tag) if tag.name == "noframes" => self.in_head(Token::StartTag(tag)),
            Token::Eof => {
                self.stop_parsing();
                Done
            }
            _ => {
                self.parse_error("unexpected token after frameset");
                Done
            }
        }
    }

    // ------------------------------------------------------------------
    // Foreign content
    // ------------------------------------------------------------------

    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-inforeign>
    pub(super) fn foreign_content(&mut self, token: Token) -> Step {
        match token {
            Token::Characters(s) => {
                let clears_frameset_ok = s.chars().any(|c| !is_ws(c) && c != '\0');
                let text = if s.contains('\0') {
                    self.parse_error("unexpected null character");
                    s.replace('\0', "\u{FFFD}")
                } else {
                    s
                };
                self.insert_text(&text);
                if clears_frameset_ok {
                    self.frameset_ok = false;
                }
                Done
            }
            Token::Comment(data) => {
                self.insert_comment(data, None);
                Done
            }
            Token::ProcessingInstruction { target, data } => {
                self.insert_processing_instruction(target, data, None);
                Done
            }
            Token::Doctype(_) => Done,
            Token::StartTag(tag) if breaks_out_of_foreign_content(&tag) => {
                self.parse_error("HTML start tag in foreign content");
                self.pop_until_html_or_integration_point();
                Reprocess(Token::StartTag(tag))
            }
            Token::EndTag(tag) if tag.name == "br" || tag.name == "p" => {
                self.parse_error("HTML end tag in foreign content");
                self.pop_until_html_or_integration_point();
                Reprocess(Token::EndTag(tag))
            }
            Token::StartTag(tag) => {
                let ns = self
                    .adjusted_current_node()
                    .map_or(Namespace::Html, |(ns, _, _)| ns);
                self.insert_foreign_element(&tag, ns);
                if tag.self_closing {
                    if tag.name == "script" && ns == Namespace::Svg {
                        self.pending_script = self.current().map(|c| self.handle(c));
                    }
                    self.pop();
                }
                Done
            }
            Token::EndTag(tag) => {
                if tag.name == "script"
                    && let Some(current) = self.current()
                    && self.rec(current).ns == Namespace::Svg
                    && self.atoms.name(self.rec(current).name) == "script"
                {
                    self.pending_script = Some(self.handle(current));
                    self.pop();
                    return Done;
                }
                self.foreign_end_tag(tag)
            }
            Token::Eof => self.step(self.mode, Token::Eof),
        }
    }

    fn pop_until_html_or_integration_point(&mut self) {
        while let Some(current) = self.current() {
            let r = self.rec(current);
            if r.ns == Namespace::Html || r.flags & (F_MATHML_TEXT_IP | F_HTML_IP) != 0 {
                break;
            }
            self.pop();
        }
    }

    /// "Any other end tag" in foreign content.
    fn foreign_end_tag(&mut self, tag: Tag) -> Step {
        let Some(mut i) = self.stack.len().checked_sub(1) else {
            return Done;
        };
        if !self
            .atoms
            .name(self.rec(self.stack[i].rec).name)
            .eq_ignore_ascii_case(&tag.name)
        {
            self.parse_error("mismatched end tag in foreign content");
        }
        loop {
            if i == 0 {
                return Done;
            }
            let rec = self.rec(self.stack[i].rec);
            if self.atoms.name(rec.name).eq_ignore_ascii_case(&tag.name) {
                while self.stack.len() > i {
                    self.pop();
                }
                return Done;
            }
            i -= 1;
            if self.rec(self.stack[i].rec).ns == Namespace::Html {
                return self.step(self.mode, Token::EndTag(tag));
            }
        }
    }
}

/// Start tags that make the parser leave foreign content.
fn breaks_out_of_foreign_content(tag: &Tag) -> bool {
    match tag.name.as_str() {
        "b" | "big" | "blockquote" | "body" | "br" | "center" | "code" | "dd" | "div" | "dl"
        | "dt" | "em" | "embed" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "head" | "hr" | "i"
        | "img" | "li" | "listing" | "menu" | "meta" | "nobr" | "ol" | "p" | "pre" | "ruby"
        | "s" | "small" | "span" | "strong" | "strike" | "sub" | "sup" | "table" | "tt" | "u"
        | "ul" | "var" => true,
        "font" => tag
            .attributes
            .iter()
            .any(|a| matches!(a.name.as_str(), "color" | "face" | "size")),
        _ => false,
    }
}
