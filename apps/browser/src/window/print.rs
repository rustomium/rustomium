//! Printing (`window.print()`, Ctrl+P, the menu's "Print to PDF").
//!
//! The tab's own renderer lays the live document out for print
//! (`@media print`, `@page`, page breaks; see `rustomium_renderer::print`)
//! without loading it again, so form input, script changes and pages from
//! a form submission print as they are. The browser gets the pages as
//! display lists and writes them as a vector PDF, saved where the user
//! chooses (a save dialog; `RUSTOMIUM_PRINT_TO=<file>` saves there without
//! one, for tests).

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use std::time::{SystemTime, UNIX_EPOCH};

use rustomium_pdf::{Link, LinkTarget, Metadata, PdfOptions, PdfWriter};
use rustomium_renderer::print::{PrintInfo, PrintLinkTarget, PrintSettings};

use super::WindowState;
use crate::tab::Printed;

/// One PDF being written at a time.
static PRINTING: AtomicBool = AtomicBool::new(false);
/// Print job ids.
static JOBS: AtomicU64 = AtomicU64::new(1);
/// Finished jobs: the tab, and the file written or the error.
static RESULTS: Mutex<Vec<(u64, Result<PathBuf, String>)>> = Mutex::new(Vec::new());

/// A print layout asked of a tab, waiting for its pages.
struct Pending {
    tab: u64,
    job: u64,
    dialog: rfd::FileDialog,
}

thread_local! {
    static PENDING: RefCell<Vec<Pending>> = const { RefCell::new(Vec::new()) };
}

/// Prints the page of `tab` to a PDF file.
pub(super) fn print_tab(state: &mut WindowState, tab: u64) {
    let Some(t) = state.tabs.iter_mut().find(|t| t.id == tab) else {
        return;
    };
    if PRINTING.load(Ordering::Acquire) {
        return;
    }
    let job = JOBS.fetch_add(1, Ordering::Relaxed);
    t.print_begin();
    if !t.print_layout(job, PrintSettings::default()) {
        t.print_end();
        return;
    }
    // (A new job of the tab replaces the one it may still wait for.)
    PENDING.with_borrow_mut(|p| p.retain(|j| j.tab != tab));
    let name = file_name(&t.title, &t.url);
    let dialog = rfd::FileDialog::new()
        .set_parent(&*state.window)
        .set_file_name(&name)
        .add_filter("PDF", &["pdf"]);
    PENDING.with_borrow_mut(|p| p.push(Pending { tab, job, dialog }));
}

/// The pages of a print layout arrived: back to the screen, then render
/// and save them (in the background).
pub(super) fn printed(state: &mut WindowState, tab: u64, printed: Box<Printed>) {
    let Some(pending) = PENDING.with_borrow_mut(|p| {
        let i = p.iter().position(|j| j.tab == tab && j.job == printed.job)?;
        Some(p.remove(i))
    }) else {
        return;
    };
    if let Some(t) = state.tabs.iter_mut().find(|t| t.id == tab) {
        t.print_end();
    }
    let Printed { pages, info, .. } = *printed;
    let url = info.url.clone();
    if PRINTING.swap(true, Ordering::AcqRel) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("rustomium-print".into())
        .spawn(move || {
            let result = print_job(&pages, &info, pending.dialog);
            match &result {
                Ok(p) => eprintln!("rustomium: printed {url} to {}", p.display()),
                Err(e) => eprintln!("rustomium: printing {url} failed: {e}"),
            }
            RESULTS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((pending.tab, result));
            PRINTING.store(false, Ordering::Release);
        });
}

/// Print jobs that finished since the last call.
pub(super) fn finished() -> Vec<(u64, Result<PathBuf, String>)> {
    std::mem::take(&mut *RESULTS.lock().unwrap_or_else(PoisonError::into_inner))
}

/// A file name for the PDF from the page title (or host).
fn file_name(title: &str, url: &str) -> String {
    let base = if title.trim().is_empty() || title == url {
        rustomium_url::Url::parse(url)
            .ok()
            .and_then(|u| u.host().map(|h| h.to_string()))
            .unwrap_or_else(|| "page".into())
    } else {
        title.to_owned()
    };
    let clean: String = base
        .chars()
        .map(|c| {
            if c.is_control() || "<>:\"/\\|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .take(100)
        .collect();
    format!("{}.pdf", clean.trim().trim_end_matches('.'))
}

fn print_job(
    pages: &[crate::tab::PrintPage],
    info: &PrintInfo,
    dialog: rfd::FileDialog,
) -> Result<PathBuf, String> {
    if pages.is_empty() {
        return Err("nothing to print".into());
    }
    let pdf = write_pdf(pages, info);
    let path = match std::env::var_os("RUSTOMIUM_PRINT_TO") {
        Some(p) => PathBuf::from(p),
        None => dialog.save_file().ok_or("canceled")?,
    };
    std::fs::write(&path, pdf).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path)
}

/// A vector PDF of the printed pages (`rustomium_pdf`).
pub(super) fn write_pdf(pages: &[crate::tab::PrintPage], info: &PrintInfo) -> Vec<u8> {
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs());
    let mut writer = PdfWriter::new(Metadata {
        title: info.title.clone(),
        subject: info.url.clone(),
        creator: "rustOmium".into(),
        created,
        ..Metadata::default()
    });
    let options = PdfOptions {
        // Videos print their current frame.
        videos: &crate::video::Frames,
        jpeg: Some(rustomium_canvas::jpeg::encode_jpeg),
        ..PdfOptions::default()
    };
    for page in pages {
        let links: Vec<Link> = page
            .links
            .iter()
            .map(|l| Link {
                rect: l.rect,
                target: match &l.target {
                    PrintLinkTarget::Url(u) => LinkTarget::Url(u.clone()),
                    PrintLinkTarget::Page(p, y) => LinkTarget::Page(*p, *y),
                },
            })
            .collect();
        writer.add_page(page.size, &page.list, &links, &options);
    }
    let stats = writer.stats();
    if stats.rasterized > 0 {
        eprintln!(
            "rustomium: printing drew {} item(s) as images",
            stats.rasterized
        );
    }
    writer.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_are_safe() {
        assert_eq!(file_name("A/B: c?", "https://x.test/"), "A_B_ c_.pdf");
        assert_eq!(file_name("", "https://x.test/a"), "x.test.pdf");
    }
}
