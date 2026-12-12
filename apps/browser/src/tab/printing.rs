//! Print layouts of the tab's document (docs/design-printing.md §5): the
//! tab asks its renderer to lay the live document out for print and
//! collects the pages it sends back.

use std::sync::Arc;

use rustomium_gfx::DisplayList;
use rustomium_gfx::transfer::ListDecoder;
use rustomium_renderer::print::{PrintInfo, PrintLink, PrintSettings, PrintedPage};
use rustomium_renderer::{FromRenderer, ToRenderer};

use super::{Tab, TabUpdate};

/// A printed page, decoded.
#[derive(Debug, Clone)]
pub(crate) struct PrintPage {
    /// The page box size in CSS px.
    pub(crate) size: (f32, f32),
    /// What is on it (page px).
    pub(crate) list: Arc<DisplayList>,
    /// Its links.
    #[allow(dead_code, reason = "the vector PDF writer uses them")]
    pub(crate) links: Vec<PrintLink>,
}

/// A finished print layout.
#[derive(Debug)]
pub(crate) struct Printed {
    /// The job.
    pub(crate) job: u64,
    /// The pages.
    pub(crate) pages: Vec<PrintPage>,
    /// About the document.
    pub(crate) info: PrintInfo,
}

/// The print layout in flight.
pub(super) struct PrintJob {
    job: u64,
    decoder: ListDecoder,
    pages: Vec<PrintPage>,
}

impl Tab {
    /// Starts a print session: `beforeprint`.
    pub(crate) fn print_begin(&mut self) {
        self.send(ToRenderer::PrintBegin);
    }

    /// Ends the print session: `afterprint`, back to the screen.
    pub(crate) fn print_end(&mut self) {
        self.print_job = None;
        self.send(ToRenderer::PrintEnd);
    }

    /// Asks for the pages of the document printed with `settings`; they
    /// come as [`TabUpdate::Printed`] with `job` (a newer job replaces
    /// this one). `false` if the tab has no renderer.
    pub(crate) fn print_layout(&mut self, job: u64, settings: PrintSettings) -> bool {
        if self.renderer.is_none() {
            return false;
        }
        self.print_job = Some(PrintJob {
            job,
            decoder: ListDecoder::new(),
            pages: Vec::new(),
        });
        self.send(ToRenderer::PrintLayout { job, settings });
        true
    }

    /// A print message of the renderer (already validated).
    pub(super) fn print_message(&mut self, msg: FromRenderer, out: &mut Vec<TabUpdate>) {
        match msg {
            FromRenderer::PrintPage {
                job, index, page, ..
            } => {
                let Some(p) = self.print_job.as_mut().filter(|p| p.job == job) else {
                    return;
                };
                let PrintedPage {
                    size,
                    list,
                    links,
                    last_part,
                } = *page;
                // Pages come in order, each in one or more parts.
                if index as usize != p.pages.len() {
                    self.print_job = None;
                    return;
                }
                match p.decoder.decode(list) {
                    Ok(list) if last_part => p.pages.push(PrintPage { size, list, links }),
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("rustomium: bad printed page: {e}");
                        self.print_job = None;
                    }
                }
            }
            FromRenderer::PrintDone { job, info } => {
                if self.print_job.as_ref().is_some_and(|p| p.job == job) {
                    let p = self.print_job.take().expect("checked");
                    if p.pages.len() == info.pages as usize {
                        out.push(TabUpdate::Printed(Box::new(Printed {
                            job,
                            pages: p.pages,
                            info,
                        })));
                    }
                }
            }
            _ => {}
        }
    }
}
