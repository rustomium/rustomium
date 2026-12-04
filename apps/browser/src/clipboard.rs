//! The system clipboard (through `arboard`), for page copy / cut / paste,
//! `navigator.clipboard` and the browser's own text fields. Renderers
//! never touch the clipboard: they ask the browser process, which
//! validates sizes and only lets the focused, active tab read.
//!
//! The clipboard is opened lazily on first use; failures (no display,
//! another process holding the clipboard) are logged and ignored.

use rustomium_renderer::protocol::MAX_CLIPBOARD_LEN;

/// Lazily opened system clipboard.
#[derive(Default)]
pub(crate) struct SystemClipboard {
    inner: Option<arboard::Clipboard>,
    failed: bool,
}

impl std::fmt::Debug for SystemClipboard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemClipboard")
            .field("open", &self.inner.is_some())
            .finish()
    }
}

impl SystemClipboard {
    fn get(&mut self) -> Option<&mut arboard::Clipboard> {
        if self.inner.is_none() && !self.failed {
            match arboard::Clipboard::new() {
                Ok(c) => self.inner = Some(c),
                Err(e) => {
                    self.failed = true;
                    eprintln!("rustomium: clipboard unavailable: {e}");
                }
            }
        }
        self.inner.as_mut()
    }

    /// Writes text (and HTML, with the text as the plain alternative).
    pub(crate) fn write(&mut self, text: &str, html: Option<&str>) {
        if text.len() > MAX_CLIPBOARD_LEN || html.is_some_and(|h| h.len() > MAX_CLIPBOARD_LEN) {
            return;
        }
        let Some(c) = self.get() else { return };
        let r = match html {
            Some(h) if !h.is_empty() => c.set_html(h, Some(text)),
            _ => c.set_text(text),
        };
        if let Err(e) = r {
            eprintln!("rustomium: cannot write the clipboard: {e}");
        }
    }

    /// Reads the clipboard text (`None` if empty, not text, too large or
    /// unavailable).
    pub(crate) fn read_text(&mut self) -> Option<String> {
        let text = self.get()?.get_text().ok()?;
        (text.len() <= MAX_CLIPBOARD_LEN).then_some(text)
    }

    /// Reads the clipboard HTML, if the platform and the content have it.
    pub(crate) fn read_html(&mut self) -> Option<String> {
        let html = self.get()?.get().html().ok()?;
        (html.len() <= MAX_CLIPBOARD_LEN).then_some(html)
    }
}

/// Browser text fields (the omnibox, the find bar) copy and paste through
/// the system clipboard.
impl rustomium_ui::Clipboard for SystemClipboard {
    fn read_text(&mut self) -> Option<String> {
        SystemClipboard::read_text(self)
    }

    fn write_text(&mut self, text: &str) {
        self.write(text, None);
    }
}
