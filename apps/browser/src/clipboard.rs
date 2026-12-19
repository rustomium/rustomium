//! The system clipboard, for page copy / cut / paste, `navigator.clipboard`
//! and the browser's own text fields. Renderers never touch the
//! clipboard: they ask the browser process, which validates sizes and only
//! lets the focused, active tab read.
//!
//! Formats: `text/plain`, `text/html` and `image/png`, and the Async
//! Clipboard API's web custom formats (`web <MIME type>`).
//! - Windows: written in one clipboard session with `clipboard-win`
//!   (`CF_UNICODETEXT`, `CF_HTML`, the registered `PNG` format with a
//!   `CF_DIBV5` copy for applications that do not read PNG, and custom
//!   formats as Chrome writes them: `Web Custom Format<n>` named by the JSON
//!   map in `Web Custom Format Map`, so they paste between the two
//!   browsers). Read the same way; images without PNG through `arboard`.
//! - Linux (X11, or Wayland with the data-control protocols) and macOS
//!   (`NSPasteboard`): through `arboard`, which writes one kind of content
//!   per write: an image replaces the text formats written with it. Web
//!   custom formats are kept by this process and read back while the
//!   clipboard's text still is what was written with them.
//!
//! Images cross to renderers as PNG encoded here (from pixels, never the
//! page's own bytes: renderers send decoded RGBA). The clipboard is
//! opened lazily on first use; failures (no display, another process
//! holding the clipboard) are logged and ignored.

#[cfg(not(windows))]
use rustomium_renderer::protocol::ClipboardImage;
use rustomium_renderer::protocol::{
    ClipboardContents, ClipboardWrite, MAX_CLIPBOARD_IMAGE_LEN, MAX_CLIPBOARD_LEN,
};

/// Lazily opened system clipboard.
#[derive(Default)]
pub(crate) struct SystemClipboard {
    inner: Option<arboard::Clipboard>,
    failed: bool,
    /// Web custom formats of the last `navigator.clipboard.write()`, with
    /// the text and HTML written with them (outside Windows).
    #[cfg_attr(windows, allow(dead_code))]
    custom: Option<CustomFormats>,
}

/// Web custom formats with the text and HTML written with them.
type CustomFormats = (Option<String>, Option<String>, Vec<(String, Vec<u8>)>);

impl std::fmt::Debug for SystemClipboard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemClipboard")
            .field("open", &self.inner.is_some())
            .finish()
    }
}

/// Encodes clipboard pixels as PNG (`None` if too large to send).
fn encode_png(width: u32, height: u32, rgba: Vec<u8>) -> Option<Vec<u8>> {
    let png = rustomium_gfx::RgbaImage {
        width,
        height,
        data: rgba,
    }
    .to_png()
    .ok()?;
    (png.len() <= MAX_CLIPBOARD_IMAGE_LEN).then_some(png)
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
        self.custom = None;
        let Some(c) = self.get() else { return };
        let r = match html {
            Some(h) if !h.is_empty() => c.set_html(h, Some(text)),
            _ => c.set_text(text),
        };
        if let Err(e) = r {
            eprintln!("rustomium: cannot write the clipboard: {e}");
        }
    }

    /// Replaces the clipboard's contents with the formats of a
    /// `navigator.clipboard.write()` (already validated).
    pub(crate) fn write_items(&mut self, w: ClipboardWrite) {
        self.custom = None;
        #[cfg(windows)]
        {
            if let Err(e) = win::write(&w) {
                eprintln!("rustomium: cannot write the clipboard: {e}");
            }
        }
        #[cfg(not(windows))]
        {
            let ClipboardWrite {
                text,
                html,
                image,
                custom,
            } = w;
            let Some(c) = self.get() else { return };
            let r = match (&image, &html, &text) {
                (
                    Some(ClipboardImage {
                        width,
                        height,
                        rgba,
                    }),
                    ..,
                ) => c.set_image(arboard::ImageData {
                    width: *width as usize,
                    height: *height as usize,
                    bytes: std::borrow::Cow::Borrowed(rgba),
                }),
                (None, Some(h), t) => c.set_html(h.as_str(), t.as_deref()),
                (None, None, Some(t)) => c.set_text(t),
                (None, None, None) => c.clear(),
            };
            if let Err(e) = r {
                eprintln!("rustomium: cannot write the clipboard: {e}");
                return;
            }
            if !custom.is_empty() {
                // Read back: what the clipboard holds now identifies it.
                let now = (self.read_text(), self.read_html());
                self.custom = Some((now.0, now.1, custom));
            }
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

    /// The clipboard's image as PNG, if it holds one.
    pub(crate) fn read_png(&mut self) -> Option<Vec<u8>> {
        #[cfg(windows)]
        if let Some(png) = win::read_png() {
            return Some(png);
        }
        let image = self.get()?.get_image().ok()?;
        let (w, h) = (
            u32::try_from(image.width).ok()?,
            u32::try_from(image.height).ok()?,
        );
        if image.bytes.len() as u64 != u64::from(w) * u64::from(h) * 4
            || image.bytes.len() > MAX_CLIPBOARD_IMAGE_LEN
        {
            return None;
        }
        encode_png(w, h, image.bytes.into_owned())
    }

    /// Everything a page may read (`navigator.clipboard.read()`).
    pub(crate) fn read_contents(&mut self) -> ClipboardContents {
        #[cfg(windows)]
        {
            let mut c = win::read();
            if c.png.is_none() {
                c.png = self.read_png();
            }
            c
        }
        #[cfg(not(windows))]
        {
            let text = self.read_text();
            let html = self.read_html();
            let png = self.read_png();
            let custom = match &self.custom {
                Some((t, h, formats)) if *t == text && *h == html => formats.clone(),
                _ => Vec::new(),
            };
            ClipboardContents {
                text,
                html,
                png,
                custom,
            }
        }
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

/// The Windows clipboard formats, through `clipboard-win` (safe wrappers of
/// the clipboard functions).
#[cfg(windows)]
mod win {
    use clipboard_win::{Clipboard, formats, options::NoClear, raw};
    use rustomium_renderer::protocol::{
        ClipboardContents, ClipboardImage, ClipboardWrite, MAX_CLIPBOARD_CUSTOM,
        MAX_CLIPBOARD_IMAGE_LEN, MAX_CLIPBOARD_LEN,
    };

    /// `CF_UNICODETEXT`.
    const CF_UNICODETEXT: u32 = 13;
    /// `CF_DIBV5`.
    const CF_DIBV5: u32 = 17;
    /// Chrome's names for web custom formats.
    const CUSTOM_MAP: &str = "Web Custom Format Map";

    fn custom_name(i: usize) -> String {
        format!("Web Custom Format{i}")
    }

    /// The clipboard, opened (retrying while another process holds it).
    fn open() -> Result<Clipboard, String> {
        Clipboard::new_attempts(10).map_err(|e| format!("cannot open the clipboard: {e}"))
    }

    pub(super) fn write(w: &ClipboardWrite) -> Result<(), String> {
        let png = w
            .image
            .as_ref()
            .and_then(|i| super::encode_png(i.width, i.height, i.rgba.clone()));
        let _clipboard = open()?;
        raw::empty().map_err(|e| e.to_string())?;
        if let Some(t) = &w.text {
            raw::set_string_with(t, NoClear).map_err(|e| e.to_string())?;
        }
        if let Some(h) = &w.html {
            let format = formats::Html::new().ok_or("no HTML clipboard format")?;
            raw::set_html_with(format.code(), h, NoClear).map_err(|e| e.to_string())?;
        }
        if let Some(image) = &w.image {
            if let (Some(png), Some(format)) = (&png, raw::register_format("PNG")) {
                raw::set_without_clear(format.get(), png).map_err(|e| e.to_string())?;
            }
            raw::set_without_clear(CF_DIBV5, &dibv5(image)).map_err(|e| e.to_string())?;
        }
        if !w.custom.is_empty() {
            let mut map = serde_json::Map::new();
            for (i, (name, data)) in w.custom.iter().enumerate() {
                // The optional types under their own names, as Chrome.
                if !name.starts_with("web ") {
                    if let Some(format) = raw::register_format(name) {
                        raw::set_without_clear(format.get(), data).map_err(|e| e.to_string())?;
                    }
                    continue;
                }
                let native = custom_name(i);
                let Some(format) = raw::register_format(&native) else {
                    continue;
                };
                raw::set_without_clear(format.get(), data).map_err(|e| e.to_string())?;
                map.insert(name.clone(), serde_json::Value::String(native));
            }
            let json = serde_json::Value::Object(map).to_string();
            if let Some(format) = raw::register_format(CUSTOM_MAP) {
                raw::set_without_clear(format.get(), json.as_bytes()).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    /// A packed `BITMAPV5HEADER` DIB (bottom-up BGRA with alpha) of
    /// `image`.
    fn dibv5(image: &ClipboardImage) -> Vec<u8> {
        let (w, h) = (image.width as usize, image.height as usize);
        let mut out = Vec::with_capacity(124 + w * h * 4);
        let u32le = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_le_bytes());
        u32le(&mut out, 124); // bV5Size
        out.extend_from_slice(&(image.width as i32).to_le_bytes()); // bV5Width
        out.extend_from_slice(&(image.height as i32).to_le_bytes()); // bV5Height (bottom-up)
        out.extend_from_slice(&1u16.to_le_bytes()); // bV5Planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bV5BitCount
        u32le(&mut out, 3); // bV5Compression: BI_BITFIELDS
        u32le(&mut out, (w * h * 4) as u32); // bV5SizeImage
        u32le(&mut out, 2835); // bV5XPelsPerMeter (72 dpi)
        u32le(&mut out, 2835); // bV5YPelsPerMeter
        u32le(&mut out, 0); // bV5ClrUsed
        u32le(&mut out, 0); // bV5ClrImportant
        u32le(&mut out, 0x00FF_0000); // bV5RedMask
        u32le(&mut out, 0x0000_FF00); // bV5GreenMask
        u32le(&mut out, 0x0000_00FF); // bV5BlueMask
        u32le(&mut out, 0xFF00_0000); // bV5AlphaMask
        u32le(&mut out, 0x7352_4742); // bV5CSType: LCS_sRGB
        out.extend_from_slice(&[0; 36]); // bV5Endpoints
        u32le(&mut out, 0); // bV5GammaRed
        u32le(&mut out, 0); // bV5GammaGreen
        u32le(&mut out, 0); // bV5GammaBlue
        u32le(&mut out, 4); // bV5Intent: LCS_GM_IMAGES
        u32le(&mut out, 0); // bV5ProfileData
        u32le(&mut out, 0); // bV5ProfileSize
        u32le(&mut out, 0); // bV5Reserved
        for row in image.rgba.chunks_exact(w * 4).rev() {
            for &[r, g, b, a] in row.as_chunks::<4>().0 {
                out.extend_from_slice(&[b, g, r, a]);
            }
        }
        out
    }

    fn get_vec(format: u32, max: usize) -> Option<Vec<u8>> {
        if !raw::is_format_avail(format) || raw::size(format)?.get() > max {
            return None;
        }
        let mut out = Vec::new();
        raw::get_vec(format, &mut out).ok()?;
        Some(out)
    }

    /// The registered `PNG` format's data, as other applications wrote it
    /// (the renderer decodes and re-encodes it before a page sees it).
    pub(super) fn read_png() -> Option<Vec<u8>> {
        let format = raw::register_format("PNG")?;
        let _clipboard = open().ok()?;
        get_vec(format.get(), MAX_CLIPBOARD_IMAGE_LEN)
    }

    /// Text, HTML, PNG (if written as PNG) and web custom formats.
    pub(super) fn read() -> ClipboardContents {
        let mut out = ClipboardContents::default();
        let Ok(_clipboard) = open() else {
            return out;
        };
        if raw::is_format_avail(CF_UNICODETEXT)
            && raw::size(CF_UNICODETEXT).is_some_and(|n| n.get() <= MAX_CLIPBOARD_LEN * 2)
        {
            let mut text = Vec::new();
            if raw::get_string(&mut text).is_ok() {
                out.text = String::from_utf8(text).ok();
            }
        }
        if let Some(format) = formats::Html::new()
            && raw::is_format_avail(format.code())
            && raw::size(format.code()).is_some_and(|n| n.get() <= MAX_CLIPBOARD_LEN)
        {
            let mut html = Vec::new();
            if raw::get_html(format.code(), &mut html).is_ok() {
                out.html = String::from_utf8(html).ok();
            }
        }
        if let Some(format) = raw::register_format("PNG") {
            out.png = get_vec(format.get(), MAX_CLIPBOARD_IMAGE_LEN);
        }
        for name in ["image/svg+xml", "text/uri-list"] {
            let data = raw::register_format(name).and_then(|f| get_vec(f.get(), MAX_CLIPBOARD_LEN));
            if let Some(data) = data {
                out.custom.push((name.to_owned(), data));
            }
        }
        let map = raw::register_format(CUSTOM_MAP)
            .and_then(|f| get_vec(f.get(), 64 * 1024))
            .and_then(|json| serde_json::from_slice::<serde_json::Value>(&json).ok());
        if let Some(serde_json::Value::Object(map)) = map {
            for (name, native) in map.into_iter().take(MAX_CLIPBOARD_CUSTOM) {
                let Some(native) = native.as_str() else {
                    continue;
                };
                // Only Chrome's names: the map comes from other programs.
                if !name.starts_with("web ")
                    || name.len() > 256
                    || !native.starts_with("Web Custom Format")
                {
                    continue;
                }
                let data =
                    raw::register_format(native).and_then(|f| get_vec(f.get(), MAX_CLIPBOARD_LEN));
                if let Some(data) = data {
                    out.custom.push((name, data));
                }
            }
        }
        out
    }
}
