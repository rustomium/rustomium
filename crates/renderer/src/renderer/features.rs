//! Browser features that start in the renderer: download requests, the
//! cache mode of reloads, and the password manager's hooks (sign-in forms
//! found, sign-in field focused, credentials submitted, filling).
//!
//! The renderer only *reports* and *fills*: downloads are decided and
//! written by the browser, and saved passwords live in the browser, which
//! checks every report against this renderer's site lock before it sends
//! credentials (see `rustomium_features::passwords`). Only the top-level
//! document takes part (frames never see or report credentials).

use rustomium_dom::NodeId;
use rustomium_forms::autofill::{self, LoginFieldKind as FormsKind};
use rustomium_net::CacheMode;
use rustomium_script::InitValue;
use rustomium_url::Url;

use super::{PendingNavigation, Renderer};
use crate::protocol::{
    ClickModifiers, DownloadBody, FromRenderer, LoginField, LoginFieldKind, NavigationId,
};

/// Per-renderer state of these features.
#[derive(Debug, Default)]
pub(super) struct FeatureState {
    /// The cache mode of the next document request (reloads).
    pub(super) next_cache: Option<CacheMode>,
    /// The answers to a `POST` that go on as downloads, by the generation
    /// of their navigation, which is over with them if it is given.
    receiving: Vec<(u64, Option<NavigationId>)>,
    /// The user typed into the current document (credentials are only
    /// reported after real input).
    typed: bool,
    /// The sign-in field reported as focused.
    focused_login: Option<NodeId>,
    /// `LoginFormsFound` was sent for the current document.
    forms_reported: Option<u64>,
    /// The last credentials reported (no duplicates per document).
    last_reported: Option<(u64, String, String)>,
}

fn http_url(url: &Url) -> Option<String> {
    matches!(url.scheme(), "http" | "https").then(|| {
        let mut u = url.without_fragment();
        u.set_username("");
        u.set_password("");
        u.href()
    })
}

impl Renderer {
    /// The request of a reload: the cache mode it asked for.
    pub(super) fn reload(&mut self, id: NavigationId, url: &str, bypass_cache: bool) {
        self.features.next_cache = Some(if bypass_cache {
            CacheMode::Reload
        } else {
            CacheMode::NoCache
        });
        self.navigate(id, url);
        self.features.next_cache = None;
    }

    /// Asks the browser to download `url`, whose answer is `body` if that
    /// is here.
    pub(super) fn request_download(&self, url: String, body: Option<DownloadBody>) {
        self.send(FromRenderer::Download {
            url,
            suggested_name: None,
            referrer: self.doc.as_ref().and_then(|d| http_url(&d.url)),
            body: body.map(Box::new),
        });
    }

    /// The answer to the navigation `id` is no document: the current one
    /// stays, and its loads continue under their generation.
    pub(super) fn keep_document(&mut self, id: NavigationId) {
        self.send_complete(id);
        self.go_on_loading();
    }

    fn go_on_loading(&mut self) {
        let Some(doc) = self.doc.as_mut() else { return };
        self.loader.set_generation(doc.loads);
        // The answers to its frames were given up for the navigation.
        doc.fail_frames();
    }

    /// The answer to the navigation `p` is a download.
    pub(super) fn download_response(&mut self, p: &PendingNavigation, url: &Url) {
        let allowed = self.may_download();
        if !p.post {
            if allowed {
                self.request_download(url.href(), None);
            }
            self.keep_document(p.id);
            return;
        }
        // (A frame's process may go once its navigation is over: that is
        // when the body is there.)
        let waits = allowed && self.is_frame();
        if allowed {
            let id = waits.then_some(p.id);
            self.features.receiving.push((p.generation, id));
        }
        if !waits {
            self.keep_document(p.id);
        } else {
            self.go_on_loading();
        }
    }

    /// The answer to a `POST` that is a download is complete.
    pub(super) fn downloaded(&mut self, generation: u64, url: String, body: DownloadBody) {
        let receiving = &mut self.features.receiving;
        let Some(i) = receiving.iter().position(|(g, _)| *g == generation) else {
            return;
        };
        let (_, id) = receiving.remove(i);
        self.request_download(url, Some(body));
        if let Some(id) = id {
            self.send_complete(id);
        }
    }

    /// A link activation that is a download: `<a download>` for same-origin
    /// and `data:` URLs, or any HTTP(S) link with Alt held (Save link).
    /// Returns whether the browser was asked.
    pub(super) fn link_download(
        &mut self,
        target: Option<NodeId>,
        url: &str,
        modifiers: ClickModifiers,
    ) -> bool {
        let Some(doc) = self.doc.as_ref() else {
            return false;
        };
        let Ok(link) = Url::parse(url) else {
            return false;
        };
        let attribute = target.and_then(|t| {
            let (dom, _) = doc.dom()?;
            let a = std::iter::once(t).chain(dom.ancestors(t)).find(|&n| {
                (dom.is_html_element(n, "a") || dom.is_html_element(n, "area"))
                    && dom.has_attribute(n, "href")
            })?;
            dom.get_attribute(a, "download").map(str::to_owned)
        });
        let same_origin = link.origin() == doc.url.origin() || link.scheme() == "data";
        let download = match &attribute {
            Some(_) if same_origin => true,
            _ => modifiers.alt && matches!(link.scheme(), "http" | "https"),
        };
        if !download {
            return false;
        }
        let referrer = http_url(&doc.url);
        if !self
            .doc
            .as_mut()
            .is_some_and(|d| target.is_none() || d.may_download(target))
        {
            return true;
        }
        self.send(FromRenderer::Download {
            url: link.href(),
            suggested_name: attribute.filter(|n| !n.trim().is_empty()),
            referrer,
            body: None,
        });
        true
    }

    /// The user typed (keys or text) into the page.
    pub(super) fn note_typing(&mut self) {
        self.features.typed = true;
    }

    /// The document's URL, if it may take part in password management.
    fn login_url(&self) -> Option<(String, u64)> {
        let doc = self.doc.as_ref()?;
        http_url(&doc.url).map(|u| (u, doc.generation))
    }

    /// A field's border box in document coordinates, if it is rendered.
    fn field_rect(&self, el: NodeId) -> Option<(f32, f32, f32, f32)> {
        let doc = self.doc.as_ref()?;
        let e = doc.engine.borrow();
        let tree = e.last_layout()?;
        let (_, abs) = crate::forms::find_box(tree, el)?;
        (abs.width > 0.0 && abs.height > 0.0).then_some((abs.x, abs.y, abs.width, abs.height))
    }

    /// After a focus change: tells the browser when a sign-in field gets
    /// or loses the focus (its dropdown and the generator are browser UI).
    pub(super) fn login_focus_changed(&mut self, now: Option<NodeId>) {
        let Some((url, _)) = self.login_url() else {
            return;
        };
        let kind = now.and_then(|el| {
            let doc = self.doc.as_ref()?;
            let (dom, document) = doc.dom()?;
            let kind = autofill::field_kind(&dom, document, el)?;
            let len = |name: &str| {
                dom.get_attribute(el, name)
                    .and_then(|v| v.trim().parse::<u32>().ok())
            };
            Some((kind, len("minlength"), len("maxlength")))
        });
        let field = match (now, kind) {
            (Some(el), Some((kind, min_length, max_length))) => {
                self.field_rect(el).map(|rect| LoginField {
                    kind: match kind {
                        FormsKind::Username => LoginFieldKind::Username,
                        FormsKind::CurrentPassword => LoginFieldKind::CurrentPassword,
                        FormsKind::NewPassword => LoginFieldKind::NewPassword,
                    },
                    rect,
                    min_length,
                    max_length,
                })
            }
            _ => None,
        };
        let new_focus = field.is_some().then_some(now).flatten();
        if new_focus == self.features.focused_login {
            return;
        }
        self.features.focused_login = new_focus;
        self.send(FromRenderer::LoginFieldFocused { url, field });
    }

    /// Once the document has loaded: reports a visible sign-in form, so
    /// the browser can fill credentials saved for this exact origin.
    pub(super) fn report_login_forms(&mut self) {
        let Some((url, generation)) = self.login_url() else {
            return;
        };
        if self.features.forms_reported == Some(generation) {
            return;
        }
        let password = {
            let Some(doc) = self.doc.as_ref() else { return };
            let Some((dom, document)) = doc.dom() else {
                return;
            };
            autofill::login_forms(&dom, document)
                .into_iter()
                .find(|f| !f.new_password)
                .map(|f| f.passwords[0])
        };
        let Some(password) = password else { return };
        if self.field_rect(password).is_none() {
            return;
        }
        self.features.forms_reported = Some(generation);
        self.send(FromRenderer::LoginFormsFound { url });
    }

    /// Before the document goes away (a navigation, a form submission, or
    /// a script changing the URL after signing in): reports credentials
    /// the user entered, once.
    pub(super) fn capture_credentials(&mut self) {
        if !self.features.typed {
            return;
        }
        let Some((url, generation)) = self.login_url() else {
            return;
        };
        let captured = {
            let Some(doc) = self.doc.as_ref() else { return };
            let Some((dom, document)) = doc.dom() else {
                return;
            };
            autofill::captured(&dom, document)
        };
        let Some(c) = captured else { return };
        let key = (generation, c.username.clone(), c.password.clone());
        if self.features.last_reported.as_ref() == Some(&key) {
            return;
        }
        self.features.last_reported = Some(key);
        self.send(FromRenderer::CredentialsSubmitted {
            url,
            username: c.username,
            password: c.password,
            new_password: c.new_password,
        });
    }

    /// A new document committed: per-document state starts over.
    pub(super) fn features_new_document(&mut self) {
        self.features.typed = false;
        self.features.focused_login = None;
    }

    /// Whether the current document still has `origin`.
    fn has_origin(&self, origin: &str) -> bool {
        self.doc
            .as_ref()
            .is_some_and(|d| d.url.origin().ascii_serialization() == origin)
    }

    /// Fills saved credentials sent by the browser.
    pub(super) fn fill_credentials(&mut self, origin: &str, username: &str, password: &str) {
        if !self.has_origin(origin) {
            return;
        }
        let focused = self.forms_focused();
        let changed = {
            let Some(doc) = self.doc.as_mut() else { return };
            doc.with_dom_mut(|dom, document| {
                let form = autofill::form_to_fill(dom, document, focused)?;
                Some(autofill::fill(dom, &form, username, password))
            })
            .flatten()
            .unwrap_or_default()
        };
        self.after_fill(&changed);
    }

    /// Fills a generated password into the focused new-password field and
    /// its confirmation.
    pub(super) fn fill_generated(&mut self, origin: &str, password: &str) {
        if !self.has_origin(origin) {
            return;
        }
        let Some(focused) = self.forms_focused() else {
            return;
        };
        let changed = {
            let Some(doc) = self.doc.as_mut() else { return };
            doc.with_dom_mut(|dom, document| {
                let fields = autofill::new_password_fields(dom, document, focused);
                let len = password.encode_utf16().count();
                for &f in &fields {
                    rustomium_forms::value::set_user_value(
                        dom,
                        f,
                        password.to_owned(),
                        rustomium_dom::forms::TextSelection::caret(len),
                    );
                }
                fields
            })
            .unwrap_or_default()
        };
        // A generated password is the user's choice: it may be saved.
        self.features.typed = true;
        self.after_fill(&changed);
    }

    /// `input` and `change` events for filled fields, and a repaint.
    fn after_fill(&mut self, changed: &[NodeId]) {
        for &el in changed {
            let init = [
                ("bubbles", InitValue::Bool(true)),
                ("cancelable", InitValue::Bool(false)),
            ];
            self.dispatch(el, "input", &init);
            self.dispatch(el, "change", &init);
        }
        if let Some(doc) = self.doc.as_mut() {
            doc.dirty = true;
            doc.next_render_at = std::time::Instant::now();
            doc.with_page(|p| p.invalidate_layout());
        }
        self.process_outbox();
    }
}
