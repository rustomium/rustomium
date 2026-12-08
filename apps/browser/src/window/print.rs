//! Printing to PDF (`window.print()`, Ctrl+P, the menu's "Print to PDF").
//!
//! The browser loads the tab's URL in a renderer of its own, styled for
//! print (`@media print` applies, `screen` does not) at the width of an A4
//! page, renders the whole document on the CPU, cuts it into pages and
//! writes them as images into a PDF, saved where the user chooses (a save
//! dialog; `RUSTOMIUM_PRINT_TO=<file>` saves there without one, for tests).
//! The page is loaded again: what scripts changed after the load and
//! form input are not printed, and pages from a form submission (POST) are
//! not printed.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rustomium_gfx::{Affine, Color, CpuRenderer, DisplayList};
use rustomium_net::SiteLock;
use rustomium_renderer::{NavigationId, RendererOptions, ToRenderer, Viewport};

use super::WindowState;

/// A4 in PDF points (1/72 in).
const PAGE_PT: (f64, f64) = (595.28, 841.89);
/// Page margins in points (1 cm).
const MARGIN_PT: f64 = 28.35;
/// CSS px per point (96 px per inch).
const PX_PER_PT: f64 = 96.0 / 72.0;
/// Device pixels per CSS px of the page images (144 dpi).
const RASTER_SCALE: f32 = 1.5;
/// Most pages printed.
const MAX_PAGES: usize = 200;

/// One print job at a time.
static PRINTING: AtomicBool = AtomicBool::new(false);
/// Finished jobs: the tab, and the file written or the error.
static RESULTS: Mutex<Vec<(u64, Result<PathBuf, String>)>> = Mutex::new(Vec::new());

/// Prints the page of `tab` to a PDF file (in the background).
pub(super) fn print_tab(state: &mut WindowState, tab: u64) {
    let Some(t) = state.tabs.iter().find(|t| t.id == tab) else {
        return;
    };
    let url = t.url.clone();
    let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "file" | "data") {
        return;
    }
    // The tab's own partition: a private tab prints with its cookies and
    // storage, never the profile's.
    let net = t.net().clone();
    let partition = t.partition();
    if PRINTING.swap(true, Ordering::AcqRel) {
        return;
    }
    let name = file_name(&t.title, &url);
    let dialog = rfd::FileDialog::new()
        .set_parent(&*state.window)
        .set_file_name(&name)
        .add_filter("PDF", &["pdf"]);
    let _ = std::thread::Builder::new()
        .name("rustomium-print".into())
        .spawn(move || {
            let result = print_job(&net, partition, &url, dialog);
            match &result {
                Ok(p) => eprintln!("rustomium: printed {url} to {}", p.display()),
                Err(e) => eprintln!("rustomium: printing {url} failed: {e}"),
            }
            RESULTS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((tab, result));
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
    net: &rustomium_net::NetClient,
    partition: crate::partition::Partition,
    url: &str,
    dialog: rfd::FileDialog,
) -> Result<PathBuf, String> {
    let pages = render_pages(net, partition, url)?;
    let pdf = pdf_from_jpegs(&pages);
    let path = match std::env::var_os("RUSTOMIUM_PRINT_TO") {
        Some(p) => PathBuf::from(p),
        None => dialog.save_file().ok_or("canceled")?,
    };
    std::fs::write(&path, pdf).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path)
}

/// One printed page: JPEG data and its pixel size.
struct PageImage {
    jpeg: Vec<u8>,
    width: u32,
    height: u32,
}

/// Loads `url` styled for print and renders it into page images.
fn render_pages(
    net: &rustomium_net::NetClient,
    partition: crate::partition::Partition,
    url: &str,
) -> Result<Vec<PageImage>, String> {
    let page_w = ((PAGE_PT.0 - 2.0 * MARGIN_PT) * PX_PER_PT) as f32;
    let page_h = ((PAGE_PT.1 - 2.0 * MARGIN_PT) * PX_PER_PT) as f32;
    let renderer = crate::process::spawn_tab_renderer(
        net,
        SiteLock::for_url_str(url),
        RendererOptions::default(),
        None,
        0,
        partition,
    )
    .map_err(|e| format!("cannot start a renderer: {e}"))?;
    renderer.send(ToRenderer::PrintMedia(true));
    let viewport = Viewport {
        width: page_w,
        height: page_h,
        scale: 1.0,
        dark: false,
    };
    let outcome = rustomium_renderer::load_blocking(
        &renderer,
        NavigationId(1),
        url,
        viewport,
        Duration::from_secs(30),
    );
    let _ = renderer.shutdown();
    let frame = outcome.frame.ok_or("the page rendered nothing")?;
    let doc_h = frame.document_height.max(page_h);
    let count = ((doc_h / page_h).ceil() as usize).clamp(1, MAX_PAGES);
    let background = if frame.background.a == 0 {
        Color::WHITE
    } else {
        frame.background
    };
    let w = (page_w * RASTER_SCALE).round() as u32;
    let h = (page_h * RASTER_SCALE).round() as u32;
    let mut cpu = CpuRenderer::new();
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let mut list = DisplayList::new();
        list.push_transform(Affine::translate(0.0, -(i as f32) * page_h));
        list.push_list(Arc::clone(&frame.list));
        list.pop();
        // Videos print their current frame.
        let image =
            cpu.render_with_videos(&list, w, h, RASTER_SCALE, background, &crate::video::Frames);
        let jpeg = rustomium_canvas::jpeg::encode_jpeg(w, h, &image.data, 0.88)
            .ok_or("cannot encode a page")?;
        out.push(PageImage {
            jpeg,
            width: w,
            height: h,
        });
    }
    Ok(out)
}

/// A PDF (1.4) of A4 pages, each showing one JPEG image inside the margins.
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
    let (pw, ph) = PAGE_PT;
    for (i, p) in pages.iter().enumerate() {
        let id = page_id(i);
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
        let (w, h) = (pw - 2.0 * MARGIN_PT, ph - 2.0 * MARGIN_PT);
        let content = format!("q {w:.2} 0 0 {h:.2} {MARGIN_PT:.2} {MARGIN_PT:.2} cm /Im{i} Do Q");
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
            },
            PageImage {
                jpeg: vec![0xFF, 0xD8, 0xFF, 0xD9],
                width: 10,
                height: 20,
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
