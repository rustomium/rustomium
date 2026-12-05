//! The PDF viewer's side of the renderer (docs/design-pdf.md): toolbar
//! commands from the browser ([`ToRenderer::Pdf`]) and the state reported
//! back ([`FromRenderer::PdfState`]).

use super::Renderer;
use crate::pdf::{PAGE_GAP, PdfView};
use crate::protocol::{FromRenderer, PdfCommand};

/// The zoom steps of the zoom buttons.
const ZOOM_STEPS: [f32; 17] = [
    0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0,
];

/// The next zoom step above (`up`) or below `zoom`.
pub(crate) fn zoom_step(zoom: f32, up: bool) -> f32 {
    if up {
        ZOOM_STEPS
            .iter()
            .copied()
            .find(|&z| z > zoom + 0.005)
            .unwrap_or(ZOOM_STEPS[ZOOM_STEPS.len() - 1])
    } else {
        ZOOM_STEPS
            .iter()
            .rev()
            .copied()
            .find(|&z| z < zoom - 0.005)
            .unwrap_or(ZOOM_STEPS[0])
    }
}

/// The last [`FromRenderer::PdfState`] sent: (title, page, pages, zoom).
pub(crate) type PdfReported = Option<(String, u32, u32, f32)>;

impl Renderer {
    /// Carries out a toolbar command (only for PDF documents).
    pub(super) fn pdf_command(&mut self, command: PdfCommand) {
        let Some(doc) = self.doc.as_mut() else { return };
        let Some(pdf) = doc.pdf() else { return };
        let (sx, sy, vw, vh) = {
            let e = doc.engine.borrow();
            (e.scroll.0, e.scroll.1, e.viewport.width, e.viewport.height)
        };
        let target_y = match command {
            PdfCommand::GoToPage(n) => {
                let n = (n.max(1) as usize).min(pdf.file().page_count());
                Some(pdf.page_top(n - 1) - PAGE_GAP)
            }
            PdfCommand::ZoomIn | PdfCommand::ZoomOut | PdfCommand::FitWidth => {
                let zoom = match command {
                    PdfCommand::ZoomIn => zoom_step(pdf.zoom(), true),
                    PdfCommand::ZoomOut => zoom_step(pdf.zoom(), false),
                    _ => pdf.fit_width_zoom(vw),
                };
                // Keep the point at the top of the view on the same spot of
                // its page.
                let page = pdf.current_page(sy, 0.0).max(1) - 1;
                let top = pdf.page_top(page);
                let height = pdf
                    .file()
                    .page_size(page)
                    .map_or(1.0, |(_, h)| h * crate::pdf::PX_PER_PT * pdf.zoom());
                let frac = ((sy - top) / height).clamp(-1.0, 1.0);
                let old_zoom = pdf.zoom();
                let zoom = pdf.set_zoom(zoom);
                doc.with_dom_mut(|dom, document| {
                    if let Some(root) = dom.document_element(document) {
                        dom.set_attribute(root, "style", &format!("--z:{zoom}"));
                    }
                });
                let new_top = pdf.page_top(page);
                let new_height = height / old_zoom * zoom;
                Some(new_top + frac * new_height)
            }
        };
        let Some(y) = target_y else { return };
        let scrolled = {
            let Some((dom, document)) = doc.dom() else {
                return;
            };
            let mut engine = doc.engine.borrow_mut();
            engine.ensure_layout(&dom, document);
            let pos = engine.clamp_scroll(&dom, document, sx, y.max(0.0));
            engine.scroll = pos;
            pos
        };
        let near = pdf.pages_near(scrolled.1, vh);
        let scale = doc.engine.borrow().viewport.scale;
        if pdf.needs_render(&near, scale) {
            doc.dirty = true;
        }
        self.send(FromRenderer::ScrollTo {
            x: scrolled.0,
            y: scrolled.1,
        });
        self.pdf_report();
    }

    /// Sends the viewer state when it changed (a PDF opened, its current
    /// page or zoom changed, or a document that is not a PDF replaced one).
    pub(super) fn pdf_report(&mut self) {
        let state = self.doc.as_ref().and_then(|doc| {
            let pdf = doc.pdf()?;
            let (sy, vh) = {
                let e = doc.engine.borrow();
                (e.scroll.1, e.viewport.height)
            };
            Some(state_of(&pdf, &doc.url.href(), sy, vh))
        });
        let state = match (state, &self.pdf_reported) {
            (Some(s), _) => s,
            (None, Some(_)) => (String::new(), 0, 0, 1.0),
            (None, None) => return,
        };
        if self.pdf_reported.as_ref() == Some(&state) {
            return;
        }
        let (title, page, pages, zoom) = state.clone();
        self.pdf_reported = (pages > 0).then_some(state);
        self.send(FromRenderer::PdfState {
            title,
            page,
            pages,
            zoom,
        });
    }
}

fn state_of(pdf: &PdfView, url: &str, scroll_y: f32, height: f32) -> (String, u32, u32, f32) {
    let mut title = crate::pdf::display_name(pdf.file(), url);
    if title.len() > crate::protocol::MAX_PDF_TITLE_LEN {
        let mut end = crate::protocol::MAX_PDF_TITLE_LEN;
        while !title.is_char_boundary(end) {
            end -= 1;
        }
        title.truncate(end);
    }
    let pages = pdf.file().page_count() as u32;
    let page = (pdf.current_page(scroll_y, height) as u32).min(pages);
    (title, page, pages, pdf.zoom())
}

#[cfg(test)]
mod tests {
    use super::zoom_step;

    #[test]
    fn steps_zoom() {
        assert_eq!(zoom_step(1.0, true), 1.1);
        assert_eq!(zoom_step(1.0, false), 0.9);
        assert_eq!(zoom_step(1.17, true), 1.25);
        assert_eq!(zoom_step(1.17, false), 1.1);
        assert_eq!(zoom_step(5.0, true), 5.0);
        assert_eq!(zoom_step(0.25, false), 0.25);
    }
}
