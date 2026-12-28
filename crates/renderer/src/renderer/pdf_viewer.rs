//! The PDF viewer's side of the renderer (docs/design-pdf.md): toolbar
//! commands from the browser ([`ToRenderer::Pdf`]) and the state reported
//! back ([`FromRenderer::PdfState`]).

use rustomium_dom::{Dom, NodeId};

use super::Renderer;
use crate::pdf::{PX_PER_PT, PdfView};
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

/// Carries out `command` on `pdf`, whose view is scrolled to `sy` and is
/// `vw` × `vh` CSS px: returns the zoom it set (when it changed) and the
/// vertical scroll offset to go to.
pub(crate) fn plan_command(
    pdf: &PdfView,
    command: PdfCommand,
    sy: f32,
    vw: f32,
    vh: f32,
) -> (Option<f32>, f32) {
    let max = |pdf: &PdfView| (pdf.document_height() - vh).max(0.0);
    match command {
        PdfCommand::GoToPage(n) => {
            let n = (n.max(1) as usize).min(pdf.file().page_count());
            (None, pdf.page_scroll(n - 1).clamp(0.0, max(pdf)))
        }
        PdfCommand::ZoomIn | PdfCommand::ZoomOut | PdfCommand::FitWidth => {
            let zoom = match command {
                PdfCommand::ZoomIn => zoom_step(pdf.zoom(), true),
                PdfCommand::ZoomOut => zoom_step(pdf.zoom(), false),
                _ => pdf.fit_width_zoom(vw),
            };
            // Keep the point at the top of the view (below a toolbar) on
            // the same spot of its page.
            let bar = pdf.toolbar_height();
            let page = pdf.current_page(sy, bar).max(1) - 1;
            let top = pdf.page_top(page);
            let height = pdf
                .file()
                .page_size(page)
                .map_or(1.0, |(_, h)| h * PX_PER_PT * pdf.zoom());
            let frac = ((sy + bar - top) / height).clamp(-1.0, 1.0);
            let old_zoom = pdf.zoom();
            let zoom = pdf.set_zoom(zoom);
            let new_top = pdf.page_top(page);
            let new_height = height / old_zoom * zoom;
            let y = new_top + frac * new_height - bar;
            ((zoom != old_zoom).then_some(zoom), y.clamp(0.0, max(pdf)))
        }
    }
}

/// The command of an in-frame toolbar button (`data-pdf-cmd`), for a view
/// showing page `current`; `None` for the download button.
fn toolbar_command(cmd: &str, current: usize) -> Option<Option<PdfCommand>> {
    let current = current as u32;
    Some(match cmd {
        "prev" => Some(PdfCommand::GoToPage(current.saturating_sub(1).max(1))),
        "next" => Some(PdfCommand::GoToPage(current + 1)),
        "zoom-in" => Some(PdfCommand::ZoomIn),
        "zoom-out" => Some(PdfCommand::ZoomOut),
        "fit" => Some(PdfCommand::FitWidth),
        "download" => None,
        _ => return None,
    })
}

/// Sets the text of the element with id `id` in `doc` (a viewer's toolbar
/// label).
fn set_label(dom: &mut Dom, doc: NodeId, id: &str, text: &str) {
    let Some(el) = dom.descendants(doc).find(|&n| {
        dom.element(n)
            .is_some_and(|e| e.attribute("id") == Some(id))
    }) else {
        return;
    };
    if let Some(t) = dom.first_child(el)
        && dom.character_data(t).is_some_and(|d| d != text)
    {
        dom.replace_data(t, 0, u32::MAX, text);
    }
}

impl Renderer {
    /// Carries out a toolbar command (only for PDF documents).
    pub(super) fn pdf_command(&mut self, command: PdfCommand) {
        let Some(doc) = self.doc.as_mut() else { return };
        let Some(pdf) = doc.pdf() else { return };
        let (sx, sy, vw, vh) = {
            let e = doc.engine.borrow();
            (e.scroll.0, e.scroll.1, e.viewport.width, e.viewport.height)
        };
        let (zoom, y) = plan_command(&pdf, command, sy, vw, vh);
        if let Some(zoom) = zoom {
            doc.with_dom_mut(|dom, document| {
                if let Some(root) = dom.document_element(document) {
                    dom.set_attribute(root, "style", &format!("--z:{zoom}"));
                }
            });
        }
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
        self.pdf_sync_toolbars();
    }

    /// A click on (inside) `target`: when it is a button of a PDF viewer's
    /// own toolbar (a viewer in a frame of this page, or this renderer's
    /// document when it is an out-of-process frame), carries out its
    /// command and returns true.
    pub(super) fn pdf_toolbar_click(&mut self, target: NodeId) -> bool {
        let Some(doc) = self.doc.as_mut() else {
            return false;
        };
        let found = doc.dom().and_then(|(dom, document)| {
            if !dom.contains(target) {
                return None;
            }
            let el = std::iter::once(target)
                .chain(dom.ancestors(target))
                .find(|&n| {
                    dom.element(n)
                        .is_some_and(|e| e.attribute("data-pdf-cmd").is_some())
                })?;
            let cmd = dom.get_attribute(el, "data-pdf-cmd")?.to_owned();
            let viewer = dom.node_document(el);
            let view = if viewer == document {
                doc.pdf().filter(|p| p.token().is_some())?
            } else {
                doc.engine
                    .borrow()
                    .pdf_frames
                    .borrow()
                    .bound(&dom, viewer)?
            };
            let url = dom.document_data(viewer)?.url.as_deref()?.to_owned();
            Some((cmd, viewer, viewer == document, view, url))
        });
        let Some((cmd, viewer, top, view, url)) = found else {
            return false;
        };
        let (sy, vh) = if top {
            let e = doc.engine.borrow();
            (e.scroll.1, e.viewport.height)
        } else {
            let mut e = doc.engine.borrow_mut();
            let Some(c) = e.child_for_document(viewer) else {
                return true;
            };
            (c.engine.scroll.1, c.content.height)
        };
        let Some(command) = toolbar_command(&cmd, view.current_page(sy, vh)) else {
            return true;
        };
        let Some(command) = command else {
            self.send(FromRenderer::Download {
                url,
                suggested_name: None,
                referrer: None,
                body: None,
            });
            return true;
        };
        if top {
            self.pdf_command(command);
            return true;
        }
        let zoom = {
            let mut e = doc.engine.borrow_mut();
            let Some(c) = e.child_for_document(viewer) else {
                return true;
            };
            let (sx, sy) = c.engine.scroll;
            let (zoom, y) = plan_command(&view, command, sy, c.content.width, c.content.height);
            c.engine.scroll = (sx, y);
            zoom
        };
        if let Some(zoom) = zoom {
            doc.with_dom_mut(|dom, _| {
                if let Some(root) = dom.document_element(viewer) {
                    dom.set_attribute(root, "style", &format!("--z:{zoom}"));
                }
            });
        }
        doc.dirty = true;
        self.pdf_sync_toolbars();
        true
    }

    /// Updates the page and zoom labels of the PDF viewers' own toolbars
    /// (viewers in frames, or this out-of-process frame's viewer).
    pub(super) fn pdf_sync_toolbars(&mut self) {
        let Some(doc) = self.doc.as_mut() else { return };
        let mut views = Vec::new();
        {
            let e = doc.engine.borrow();
            if let Some(p) = &e.pdf
                && p.token().is_some()
                && let Some((_, document)) = doc.dom()
            {
                views.push((document, p.clone(), e.scroll.1, e.viewport.height));
            }
            e.pdf_frame_views(&mut views);
        }
        let changed: Vec<(NodeId, usize, f32)> = views
            .into_iter()
            .filter_map(|(d, v, sy, vh)| {
                let page = v.current_page(sy, vh);
                let zoom = v.zoom();
                v.set_shown(page, zoom).then_some((d, page, zoom))
            })
            .collect();
        if changed.is_empty() {
            return;
        }
        doc.with_dom_mut(|dom, _| {
            for (d, page, zoom) in changed {
                if dom.contains(d) {
                    set_label(dom, d, "pdf-page", &page.to_string());
                    set_label(dom, d, "pdf-zoom", &format!("{}%", (zoom * 100.0).round()));
                }
            }
        });
    }

    /// Sends the viewer state when it changed (a PDF opened, its current
    /// page or zoom changed, or a document that is not a PDF replaced one).
    pub(super) fn pdf_report(&mut self) {
        let state = self.doc.as_ref().and_then(|doc| {
            // A viewer with its own toolbar (in an out-of-process frame)
            // does not drive the tab's toolbar.
            let pdf = doc.pdf().filter(|p| p.token().is_none())?;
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
    use super::{PdfCommand, plan_command, toolbar_command, zoom_step};
    use crate::pdf::{PAGE_GAP, PdfFile, PdfView, TOOLBAR_HEIGHT};

    #[test]
    fn maps_toolbar_buttons_to_commands() {
        assert_eq!(
            toolbar_command("next", 2),
            Some(Some(PdfCommand::GoToPage(3)))
        );
        assert_eq!(
            toolbar_command("prev", 2),
            Some(Some(PdfCommand::GoToPage(1)))
        );
        assert_eq!(
            toolbar_command("prev", 1),
            Some(Some(PdfCommand::GoToPage(1)))
        );
        assert_eq!(
            toolbar_command("zoom-in", 1),
            Some(Some(PdfCommand::ZoomIn))
        );
        assert_eq!(
            toolbar_command("zoom-out", 1),
            Some(Some(PdfCommand::ZoomOut))
        );
        assert_eq!(toolbar_command("fit", 1), Some(Some(PdfCommand::FitWidth)));
        assert_eq!(toolbar_command("download", 1), Some(None));
        assert_eq!(toolbar_command("other", 1), None);
    }

    #[test]
    fn plans_commands_below_the_toolbar() {
        let pdf = crate::pdf::tests::pdf_with_pages(&["", "", ""], "");
        let view = PdfView::embedded(PdfFile::open(pdf).unwrap(), "t".into());
        // Page 2 at the top of the view, below the toolbar.
        let (zoom, y) = plan_command(&view, PdfCommand::GoToPage(2), 0.0, 500.0, 300.0);
        assert_eq!(zoom, None);
        assert_eq!(y, 1056.0 + PAGE_GAP);
        assert_eq!(view.page_top(1) - y, TOOLBAR_HEIGHT + PAGE_GAP);
        // Zooming in keeps page 2 at the top.
        let (zoom, y2) = plan_command(&view, PdfCommand::ZoomIn, y, 500.0, 300.0);
        assert_eq!(zoom, Some(1.1));
        assert_eq!(view.current_page(y2, 300.0), 2);
        // Past the last page: clamped to the end of the document.
        let (_, y3) = plan_command(&view, PdfCommand::GoToPage(99), 0.0, 500.0, 300.0);
        assert_eq!(y3, view.page_scroll(2));
        // Fit width of a 500 px frame.
        let (zoom, _) = plan_command(&view, PdfCommand::FitWidth, 0.0, 500.0, 300.0);
        assert!((zoom.unwrap() - (500.0 - 32.0) / 816.0).abs() < 0.001);
    }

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
