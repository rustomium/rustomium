//! Print sessions and print layout requests from the browser (see
//! `crate::print` and docs/design-printing.md §3).

use rustomium_gfx::transfer::ListEncoder;

use super::Renderer;
use crate::print::{PrintDocument, PrintInfo, PrintSettings, PrintedPage};
use crate::protocol::FromRenderer;

/// Most parts one page is sent in (each part carries more of its images).
const MAX_PARTS: usize = 64;

impl Renderer {
    /// `beforeprint` (once per print session: `window.print()` fires it
    /// itself before asking the browser).
    pub(super) fn print_begin(&mut self) {
        if let Some(doc) = self.doc.as_mut() {
            doc.with_page(|p| p.call_hook("printBegin", &[]));
            doc.after_script();
        }
        self.process_outbox();
    }

    /// `afterprint`, and the screen layout comes back with the next frame.
    pub(super) fn print_end(&mut self) {
        if let Some(doc) = self.doc.as_mut() {
            doc.with_page(|p| p.call_hook("printEnd", &[]));
            doc.after_script();
            doc.dirty = true;
        }
        self.process_outbox();
    }

    /// Lays the document out for print and sends its pages.
    pub(super) fn print_layout(&mut self, job: u64, settings: PrintSettings) {
        let settings = settings.sanitized();
        let Some(doc) = self.doc.as_mut() else {
            self.send(FromRenderer::PrintDone {
                job,
                info: PrintInfo::default(),
            });
            return;
        };
        let title = doc.title().to_owned();
        let url = doc.url.clone();
        let base = doc.base_url().clone();
        let scripting = doc.has_page();
        let printed = {
            let Some((dom, document)) = doc.dom() else {
                self.send(FromRenderer::PrintDone {
                    job,
                    info: PrintInfo::default(),
                });
                return;
            };
            let mut engine = doc.engine.borrow_mut();
            engine.print_pages(
                &dom,
                document,
                &settings,
                &PrintDocument {
                    title: &title,
                    url: &url,
                    base: &base,
                    scripting,
                },
            )
        };
        // The screen layout comes back with the next frame.
        doc.dirty = true;
        let (pages, info) = printed;
        let count = u32::try_from(pages.len()).unwrap_or(u32::MAX);
        // (A fresh encoder per job: the browser decodes with a fresh
        // decoder, in order.)
        let mut encoder = ListEncoder::new();
        for (i, page) in pages.into_iter().enumerate() {
            let mut links = Some(page.links);
            for part in 0..MAX_PARTS {
                let list = encoder.encode(&page.list);
                let last = !encoder.deferred() || part + 1 == MAX_PARTS;
                self.send(FromRenderer::PrintPage {
                    job,
                    index: u32::try_from(i).unwrap_or(u32::MAX),
                    count,
                    page: Box::new(PrintedPage {
                        size: page.size,
                        list,
                        links: if last {
                            links.take().unwrap_or_default()
                        } else {
                            Vec::new()
                        },
                        last_part: last,
                    }),
                });
                if last {
                    break;
                }
            }
        }
        self.send(FromRenderer::PrintDone { job, info });
    }
}
