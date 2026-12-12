//! Printing (`window.print()`, Ctrl+P, the menu's "Print to PDF").
//!
//! The tab's own renderer lays the live document out for print
//! (`@media print`, `@page`, page breaks; see `rustomium_renderer::print`)
//! without loading it again, so form input, script changes and pages from
//! a form submission print as they are. The browser gets the pages as
//! display lists, renders them and writes a PDF, saved where the user
//! chooses (a save dialog; `RUSTOMIUM_PRINT_TO=<file>` saves there without
//! one, for tests).

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use rustomium_gfx::{Affine, Color, CpuRenderer, DisplayList};
use rustomium_renderer::print::PrintSettings;

use super::WindowState;
use crate::tab::Printed;

/// CSS px per point (96 px per inch).
const PX_PER_PT: f64 = 96.0 / 72.0;
/// Device pixels per CSS px of the page images (144 dpi).
const RASTER_SCALE: f32 = 1.5;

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
            let result = print_job(&pages, pending.dialog);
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

fn print_job(pages: &[crate::tab::PrintPage], dialog: rfd::FileDialog) -> Result<PathBuf, String> {
    if pages.is_empty() {
        return Err("nothing to print".into());
    }
    let images = render_pages(pages)?;
    let pdf = pdf_from_jpegs(&images);
    let path = match std::env::var_os("RUSTOMIUM_PRINT_TO") {
        Some(p) => PathBuf::from(p),
        None => dialog.save_file().ok_or("canceled")?,
    };
    std::fs::write(&path, pdf).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path)
}

/// One printed page: JPEG data, its pixel size and the page size in points.
struct PageImage {
    jpeg: Vec<u8>,
    width: u32,
    height: u32,
    page_pt: (f64, f64),
}

/// Renders the pages into images.
fn render_pages(pages: &[crate::tab::PrintPage]) -> Result<Vec<PageImage>, String> {
    let mut cpu = CpuRenderer::new();
    let mut out = Vec::with_capacity(pages.len());
    for page in pages {
        let w = ((page.size.0 * RASTER_SCALE).round() as u32).max(1);
        let h = ((page.size.1 * RASTER_SCALE).round() as u32).max(1);
        let mut list = DisplayList::new();
        list.push_transform(Affine::IDENTITY);
        list.push_list(Arc::clone(&page.list));
        list.pop();
        // Videos print their current frame.
        let image = cpu.render_with_videos(
            &list,
            w,
            h,
            RASTER_SCALE,
            Color::WHITE,
            &crate::video::Frames,
        );
        let jpeg = rustomium_canvas::jpeg::encode_jpeg(w, h, &image.data, 0.88)
            .ok_or("cannot encode a page")?;
        out.push(PageImage {
            jpeg,
            width: w,
            height: h,
            page_pt: (
                f64::from(page.size.0) / PX_PER_PT,
                f64::from(page.size.1) / PX_PER_PT,
            ),
        });
    }
    Ok(out)
}

/// A PDF (1.4) of pages, each showing one JPEG image.
fn pdf_from_jpegs(pages: &[PageImage]) -> Vec<u8> {
    let mut out: Vec<u8> = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets: Vec<usize> = Vec::new();
    // Objects: 1 catalog, 2 pages, then per page: page, content, image.
    let n = pages.len();
    let page_id = |i: usize| 3 + i * 3;
    let obj = |out: &mut Vec<u8>, offsets: &mut Vec<usize>, body: &[u8]| {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", offsets.len()).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    };
    obj(&mut out, &mut offsets, b"<< /Type /Catalog /Pages 2 0 R >>");
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", page_id(i))).collect();
    obj(
        &mut out,
        &mut offsets,
        format!("<< /Type /Pages /Kids [{}] /Count {n} >>", kids.join(" ")).as_bytes(),
    );
    for (i, p) in pages.iter().enumerate() {
        let id = page_id(i);
        let (pw, ph) = p.page_pt;
        obj(
            &mut out,
            &mut offsets,
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {pw:.2} {ph:.2}] \
                 /Resources << /XObject << /Im{i} {} 0 R >> >> /Contents {} 0 R >>",
                id + 2,
                id + 1
            )
            .as_bytes(),
        );
        let content = format!("q {pw:.2} 0 0 {ph:.2} 0 0 cm /Im{i} Do Q");
        obj(
            &mut out,
            &mut offsets,
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            )
            .as_bytes(),
        );
        let mut image = format!(
            "<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB \
             /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>\nstream\n",
            p.width,
            p.height,
            p.jpeg.len()
        )
        .into_bytes();
        image.extend_from_slice(&p.jpeg);
        image.extend_from_slice(b"\nendstream");
        obj(&mut out, &mut offsets, &image);
    }
    let xref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes(),
    );
    for o in &offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            offsets.len() + 1
        )
        .as_bytes(),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_structure_and_offsets() {
        let pages = vec![
            PageImage {
                jpeg: vec![0xFF, 0xD8, 1, 2, 3, 0xFF, 0xD9],
                width: 10,
                height: 20,
                page_pt: (595.28, 841.89),
            },
            PageImage {
                jpeg: vec![0xFF, 0xD8, 0xFF, 0xD9],
                width: 10,
                height: 20,
                page_pt: (595.28, 841.89),
            },
        ];
        let pdf = pdf_from_jpegs(&pages);
        // (The JPEG bytes are ASCII-safe here, so offsets match.)
        let text = String::from_utf8(
            pdf.iter()
                .map(|&b| if b < 128 { b } else { b'?' })
                .collect(),
        )
        .unwrap();
        assert_eq!(text.len(), pdf.len());
        assert!(text.starts_with("%PDF-1.4"));
        assert!(text.contains("/Count 2"));
        assert!(text.contains("/Kids [3 0 R 6 0 R]"));
        assert!(text.trim_end().ends_with("%%EOF"));
        // Every xref offset points at its object.
        let xref_at: usize = text
            .rsplit("startxref\n")
            .next()
            .and_then(|s| s.lines().next())
            .and_then(|s| s.parse().ok())
            .expect("startxref");
        let table = &text[xref_at..];
        let entries: Vec<usize> = table
            .lines()
            .skip(3)
            .take_while(|l| l.ends_with(" n "))
            .map(|l| l[..10].parse().expect("offset"))
            .collect();
        assert_eq!(entries.len(), 8);
        for (i, off) in entries.iter().enumerate() {
            assert!(
                text[*off..].starts_with(&format!("{} 0 obj", i + 1)),
                "object {} at {off}",
                i + 1
            );
        }
    }

    #[test]
    fn file_names_are_safe() {
        assert_eq!(file_name("A/B: c?", "https://x.test/"), "A_B_ c_.pdf");
        assert_eq!(file_name("", "https://x.test/a"), "x.test.pdf");
    }
}
