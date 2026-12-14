//! Windows printers through the spooler: `EnumPrintersW` lists them,
//! `DeviceCapabilitiesW` says what they can do, and a job draws each
//! page on the printer's device context (`CreateDCW`, `StartDocW`), as
//! bands of pixels at the printer's resolution (`StretchDIBits`): GDI
//! has no gradients, blend modes or soft masks, so drawing the display
//! list as pixels is what keeps print output identical to the preview.
//!
//! `RUSTOMIUM_PRINT_OUTPUT=<file>` sends a job to that file instead of
//! the printer's port (tests with "Microsoft Print to PDF").

// The spooler and GDI are C APIs: every call is FFI (each `unsafe` block
// says why it is sound).
#![allow(unsafe_code)]

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::sync::Arc;

use rustomium_gfx::{Affine, Color, CpuRenderer, DisplayList, Rect, Shape};
use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDCW, DEVMODEW, DIB_RGB_COLORS, DM_COLOR, DM_COPIES,
    DM_DUPLEX, DM_IN_BUFFER, DM_ORIENTATION, DM_OUT_BUFFER, DM_PAPERSIZE, DMCOLOR_COLOR,
    DMCOLOR_MONOCHROME, DMDUP_SIMPLEX, DMDUP_VERTICAL, DeleteDC, GetDeviceCaps, HALFTONE, HDC,
    LOGPIXELSX, LOGPIXELSY, PHYSICALHEIGHT, PHYSICALOFFSETX, PHYSICALOFFSETY, PHYSICALWIDTH,
    SRCCOPY, SetStretchBltMode, StretchDIBits,
};
use windows_sys::Win32::Graphics::Printing::{
    ClosePrinter, DocumentPropertiesW, EnumPrintersW, GetDefaultPrinterW, OpenPrinterW,
    PRINTER_ENUM_CONNECTIONS, PRINTER_ENUM_LOCAL, PRINTER_HANDLE, PRINTER_INFO_4W,
};
use windows_sys::Win32::Storage::Xps::{
    AbortDoc, DC_COLORDEVICE, DC_COPIES, DC_DUPLEX, DC_PAPERNAMES, DC_PAPERS, DC_PAPERSIZE,
    DOCINFOW, DeviceCapabilitiesW, EndDoc, EndPage, StartDocW, StartPage,
};

use super::{Capabilities, Job, Paper, Printer};
use crate::tab::PrintPage;

/// Most printers listed.
const MAX_PRINTERS: usize = 64;
/// Most papers listed per printer.
const MAX_PAPERS: usize = 256;
/// Highest resolution pages are drawn at (dots per inch); a printer
/// with more gets pixels stretched by GDI.
const MAX_DPI: i32 = 600;
/// Rows drawn at a time.
const BAND_ROWS: u32 = 512;

/// `s` as a NUL-terminated UTF-16 string.
fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .filter(|c| *c != 0)
        .chain(Some(0))
        .collect()
}

/// The string at `p` (NUL-terminated UTF-16; empty for null).
///
/// # Safety
/// `p` is null or points at a NUL-terminated UTF-16 string.
unsafe fn from_wide_ptr(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0;
    // SAFETY: the caller promises a NUL-terminated string at `p`; this
    // reads up to (not past) the NUL.
    while unsafe { *p.add(len) } != 0 && len < 32_768 {
        len += 1;
    }
    // SAFETY: `len` units at `p` were just read.
    let units = unsafe { std::slice::from_raw_parts(p, len) };
    OsString::from_wide(units).to_string_lossy().into_owned()
}

/// A fixed-size UTF-16 field up to its first NUL.
fn from_wide_field(units: &[u16]) -> String {
    let end = units.iter().position(|c| *c == 0).unwrap_or(units.len());
    OsString::from_wide(&units[..end])
        .to_string_lossy()
        .into_owned()
}

fn default_printer() -> Option<String> {
    let mut len = 0u32;
    // SAFETY: a null buffer with length 0 asks for the length needed.
    unsafe { GetDefaultPrinterW(std::ptr::null_mut(), &mut len) };
    if len == 0 || len > 32_768 {
        return None;
    }
    let mut buf = vec![0u16; len as usize];
    // SAFETY: `buf` holds `len` units, as passed.
    let ok = unsafe { GetDefaultPrinterW(buf.as_mut_ptr(), &mut len) };
    (ok != 0).then(|| from_wide_field(&buf))
}

pub(super) fn list() -> Vec<Printer> {
    let flags = PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS;
    let (mut needed, mut count) = (0u32, 0u32);
    // SAFETY: a null buffer of size 0 asks for the size needed.
    unsafe {
        EnumPrintersW(
            flags,
            std::ptr::null(),
            4,
            std::ptr::null_mut(),
            0,
            &mut needed,
            &mut count,
        )
    };
    if needed == 0 || needed > 16 << 20 {
        return Vec::new();
    }
    // (u64 units: the buffer is aligned for PRINTER_INFO_4W.)
    let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
    // SAFETY: `buf` has at least `needed` bytes, as passed.
    let ok = unsafe {
        EnumPrintersW(
            flags,
            std::ptr::null(),
            4,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
            &mut count,
        )
    };
    if ok == 0 {
        return Vec::new();
    }
    let default = default_printer();
    let infos = buf.as_ptr().cast::<PRINTER_INFO_4W>();
    let fits = (buf.len() * 8) / std::mem::size_of::<PRINTER_INFO_4W>();
    (0..(count as usize).min(fits).min(MAX_PRINTERS))
        .filter_map(|i| {
            // SAFETY: the spooler wrote `count` PRINTER_INFO_4W records
            // at the start of `buf` (checked to fit), whose strings point
            // into `buf`, alive here.
            let name = unsafe { from_wide_ptr((*infos.add(i)).pPrinterName) };
            (!name.is_empty()).then(|| Printer {
                default: default.as_deref() == Some(name.as_str()),
                label: name.clone(),
                name,
            })
        })
        .collect()
}

/// `DeviceCapabilitiesW` for a capability without output (its value).
fn device_capability(printer: &[u16], what: u16) -> i32 {
    // SAFETY: `printer` is NUL-terminated; no output buffer is passed.
    unsafe {
        DeviceCapabilitiesW(
            printer.as_ptr(),
            std::ptr::null(),
            what,
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    }
}

pub(super) fn capabilities(printer: &str) -> Option<Capabilities> {
    let name = wide(printer);
    let count = device_capability(&name, DC_PAPERS);
    if count < 0 {
        return None;
    }
    let count = (count as usize).min(MAX_PAPERS);
    // Room for what the driver says (some write more than they count:
    // the buffers get the driver's full count).
    let full = device_capability(&name, DC_PAPERS).max(0) as usize;
    let mut ids = vec![0u16; full.max(1)];
    let mut names = vec![0u16; full.max(1) * 64];
    let mut sizes = vec![POINT { x: 0, y: 0 }; full.max(1)];
    // SAFETY: each buffer has room for `full` entries of its kind (WORD,
    // 64 WCHARs, POINT), as DeviceCapabilitiesW documents.
    let (a, b, c) = unsafe {
        (
            DeviceCapabilitiesW(
                name.as_ptr(),
                std::ptr::null(),
                DC_PAPERS,
                ids.as_mut_ptr(),
                std::ptr::null(),
            ),
            DeviceCapabilitiesW(
                name.as_ptr(),
                std::ptr::null(),
                DC_PAPERNAMES,
                names.as_mut_ptr(),
                std::ptr::null(),
            ),
            DeviceCapabilitiesW(
                name.as_ptr(),
                std::ptr::null(),
                DC_PAPERSIZE,
                sizes.as_mut_ptr().cast(),
                std::ptr::null(),
            ),
        )
    };
    let mut papers = Vec::new();
    if a >= 0 && b >= 0 && c >= 0 {
        for i in 0..count.min(a as usize).min(b as usize).min(c as usize) {
            // Tenths of a millimetre.
            let (w, h) = (sizes[i].x as f32 / 10.0, sizes[i].y as f32 / 10.0);
            if !(w > 1.0 && h > 1.0 && w < 10_000.0 && h < 10_000.0) {
                continue;
            }
            let label = from_wide_field(&names[i * 64..i * 64 + 64]);
            papers.push(Paper {
                id: ids[i].to_string(),
                label: if label.is_empty() {
                    format!("{w} x {h} mm")
                } else {
                    label
                },
                size_mm: (w.min(h), w.max(h)),
            });
        }
    }
    // The printer's default paper first.
    // SAFETY: DevMode holds a DEVMODEW the driver filled in; the paper
    // is a plain field of its printer variant.
    let default =
        DevMode::new(printer).map(|dm| unsafe { dm.get().Anonymous1.Anonymous1.dmPaperSize });
    if let Some(paper) = default
        && let Some(i) = papers.iter().position(|p| p.id == paper.to_string())
    {
        let p = papers.remove(i);
        papers.insert(0, p);
    }
    Some(Capabilities {
        papers,
        duplex: device_capability(&name, DC_DUPLEX) == 1,
        color: device_capability(&name, DC_COLORDEVICE) == 1,
        copies: device_capability(&name, DC_COPIES) > 1,
    })
}

/// A printer's DEVMODEW with its driver data.
struct DevMode {
    /// (u64 units: aligned for DEVMODEW.)
    buf: Vec<u64>,
    name: Vec<u16>,
}

/// An open printer (closed on drop).
struct OpenPrinter(PRINTER_HANDLE);

impl Drop for OpenPrinter {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenPrinterW and is closed once.
        unsafe { ClosePrinter(self.0) };
    }
}

impl DevMode {
    /// The printer's default settings.
    fn new(printer: &str) -> Option<DevMode> {
        let name = wide(printer);
        let mut handle = PRINTER_HANDLE::default();
        // SAFETY: `name` is NUL-terminated; `handle` receives the printer.
        if unsafe { OpenPrinterW(name.as_ptr(), &mut handle, std::ptr::null()) } == 0 {
            return None;
        }
        let open = OpenPrinter(handle);
        // SAFETY: with fmode 0 DocumentPropertiesW returns the size needed.
        let size = unsafe {
            DocumentPropertiesW(
                std::ptr::null_mut(),
                open.0,
                name.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null(),
                0,
            )
        };
        if size < std::mem::size_of::<DEVMODEW>() as i32 || size > 1 << 20 {
            return None;
        }
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        // SAFETY: `buf` has room for the `size` bytes asked for.
        let got = unsafe {
            DocumentPropertiesW(
                std::ptr::null_mut(),
                open.0,
                name.as_ptr(),
                buf.as_mut_ptr().cast(),
                std::ptr::null(),
                DM_OUT_BUFFER,
            )
        };
        (got >= 0).then_some(DevMode { buf, name })
    }

    /// The DEVMODEW.
    ///
    /// # Safety
    /// Only for a DevMode made by [`DevMode::new`] (the buffer holds a
    /// DEVMODEW).
    unsafe fn get(&self) -> &DEVMODEW {
        // SAFETY: the buffer is at least DEVMODEW large and 8-aligned, and
        // the driver initialized it.
        unsafe { &*self.buf.as_ptr().cast::<DEVMODEW>() }
    }

    /// Applies the job's settings and lets the driver merge them.
    fn apply(&mut self, job: &Job) -> bool {
        {
            // SAFETY: as in `get`; no other reference to the buffer lives.
            let dm = unsafe { &mut *self.buf.as_mut_ptr().cast::<DEVMODEW>() };
            let mut fields = DM_ORIENTATION | DM_COPIES | DM_COLOR;
            // SAFETY: plain integer fields of the printer variant of the
            // DEVMODEW union (the one printer drivers use).
            unsafe {
                let p = &mut dm.Anonymous1.Anonymous1;
                p.dmOrientation = if job.landscape { 2 } else { 1 };
                p.dmCopies = job.copies.clamp(1, 999) as i16;
                if let Some(id) = job.paper.as_ref().and_then(|p| p.id.parse::<i16>().ok()) {
                    p.dmPaperSize = id;
                    fields |= DM_PAPERSIZE;
                }
            }
            dm.dmColor = if job.color {
                DMCOLOR_COLOR
            } else {
                DMCOLOR_MONOCHROME
            };
            dm.dmDuplex = if job.duplex {
                DMDUP_VERTICAL
            } else {
                DMDUP_SIMPLEX
            };
            fields |= DM_DUPLEX;
            dm.dmFields |= fields;
        }
        let mut handle = PRINTER_HANDLE::default();
        // SAFETY: `name` is NUL-terminated; `handle` receives the printer.
        if unsafe { OpenPrinterW(self.name.as_ptr(), &mut handle, std::ptr::null()) } == 0 {
            return false;
        }
        let open = OpenPrinter(handle);
        let input = self.buf.clone();
        // SAFETY: both buffers hold the driver's full DEVMODEW (same size).
        let got = unsafe {
            DocumentPropertiesW(
                std::ptr::null_mut(),
                open.0,
                self.name.as_ptr(),
                self.buf.as_mut_ptr().cast(),
                input.as_ptr().cast(),
                DM_IN_BUFFER | DM_OUT_BUFFER,
            )
        };
        got >= 0
    }
}

/// A printer device context (deleted on drop; a document still open is
/// aborted).
struct PrinterDc {
    dc: HDC,
    in_doc: bool,
}

impl Drop for PrinterDc {
    fn drop(&mut self) {
        // SAFETY: `dc` came from CreateDCW and is deleted once; AbortDoc
        // only while a document started on it is open.
        unsafe {
            if self.in_doc {
                AbortDoc(self.dc);
            }
            DeleteDC(self.dc);
        }
    }
}

pub(super) fn print(
    job: &Job,
    pages: &[PrintPage],
    _pdf: &dyn Fn() -> Vec<u8>,
) -> Result<(), String> {
    let mut devmode = DevMode::new(&job.printer).ok_or("cannot open the printer")?;
    if !devmode.apply(job) {
        return Err("the printer refused the settings".into());
    }
    let name = wide(&job.printer);
    // SAFETY: `name` is NUL-terminated and the DEVMODEW is the driver's.
    let dc = unsafe {
        CreateDCW(
            std::ptr::null(),
            name.as_ptr(),
            std::ptr::null(),
            devmode.buf.as_ptr().cast(),
        )
    };
    if dc.is_null() {
        return Err("cannot draw on the printer".into());
    }
    let mut printer = PrinterDc { dc, in_doc: false };
    let title = wide(&job.title.chars().take(200).collect::<String>());
    let output = std::env::var("RUSTOMIUM_PRINT_OUTPUT")
        .ok()
        .map(|p| wide(&p));
    let info = DOCINFOW {
        cbSize: std::mem::size_of::<DOCINFOW>() as i32,
        lpszDocName: title.as_ptr(),
        lpszOutput: output.as_ref().map_or(std::ptr::null(), |o| o.as_ptr()),
        lpszDatatype: std::ptr::null(),
        fwType: 0,
    };
    // SAFETY: `info` and its strings outlive the call.
    if unsafe { StartDocW(printer.dc, &info) } <= 0 {
        return Err("the printer did not start the job".into());
    }
    printer.in_doc = true;
    let caps = |i| {
        // SAFETY: `printer.dc` is a live DC; any index is allowed.
        unsafe { GetDeviceCaps(printer.dc, i as i32) }
    };
    let (dpi_x, dpi_y) = (caps(LOGPIXELSX).max(72), caps(LOGPIXELSY).max(72));
    let (paper_w, paper_h) = (caps(PHYSICALWIDTH), caps(PHYSICALHEIGHT));
    let (off_x, off_y) = (caps(PHYSICALOFFSETX), caps(PHYSICALOFFSETY));
    let mut cpu = CpuRenderer::new();
    for page in pages {
        // SAFETY: a document is open on the DC.
        if unsafe { StartPage(printer.dc) } <= 0 {
            return Err("the printer did not start a page".into());
        }
        draw_page(
            &mut cpu,
            printer.dc,
            page,
            (dpi_x, dpi_y),
            (paper_w, paper_h),
            (off_x, off_y),
        );
        // SAFETY: a page is open on the DC.
        if unsafe { EndPage(printer.dc) } <= 0 {
            return Err("the printer did not take a page".into());
        }
    }
    // SAFETY: the document started above is open.
    let ended = unsafe { EndDoc(printer.dc) };
    printer.in_doc = false;
    if ended <= 0 {
        return Err("the printer did not finish the job".into());
    }
    Ok(())
}

/// Where `page` (CSS px) goes on the paper (device pixels): scaled to
/// fit, centred; and the render scale (device pixels per CSS px).
fn placement(page: (f32, f32), dpi: (i32, i32), paper: (i32, i32)) -> (f32, f32, f32, f32) {
    let (sx, sy) = (dpi.0 as f32 / 96.0, dpi.1 as f32 / 96.0);
    let (w, h) = (page.0 * sx, page.1 * sy);
    let fit = (paper.0 as f32 / w.max(1.0))
        .min(paper.1 as f32 / h.max(1.0))
        .min(1.0);
    let (w, h) = (w * fit, h * fit);
    ((paper.0 as f32 - w) / 2.0, (paper.1 as f32 - h) / 2.0, w, h)
}

fn draw_page(
    cpu: &mut CpuRenderer,
    dc: HDC,
    page: &PrintPage,
    dpi: (i32, i32),
    paper: (i32, i32),
    offset: (i32, i32),
) {
    let (x, y, w, h) = placement(page.size, dpi, paper);
    // Drawn at most at MAX_DPI, stretched to the printer's.
    let draw_dpi = dpi.0.min(MAX_DPI) as f32;
    let scale = draw_dpi / 96.0;
    let px_w = (page.size.0 * scale).round().max(1.0) as u32;
    let px_h = (page.size.1 * scale).round().max(1.0) as u32;
    let (to_w, to_h) = (w / px_w as f32, h / px_h as f32);
    // SAFETY: `dc` is a live DC.
    unsafe { SetStretchBltMode(dc, HALFTONE) };
    let mut top = 0;
    while top < px_h {
        let rows = BAND_ROWS.min(px_h - top);
        // The band: the page moved up by `top` device pixels.
        let mut band = DisplayList::new();
        band.push_transform(Affine::translate(0.0, -(top as f32) / scale));
        band.push_clip(Shape::Rect(Rect::new(0.0, 0.0, page.size.0, page.size.1)));
        band.push_list(Arc::clone(&page.list));
        band.pop();
        band.pop();
        let image = cpu.render_with_videos(
            &band,
            px_w,
            rows,
            scale,
            Color::WHITE,
            &crate::video::Frames,
        );
        // RGBA to the DIB's BGRX.
        let mut bgr = image.data;
        for p in bgr.as_chunks_mut::<4>().0 {
            p.swap(0, 2);
        }
        let header = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: px_w as i32,
            // Top-down rows.
            biHeight: -(rows as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        };
        let bmi = BITMAPINFO {
            bmiHeader: header,
            ..Default::default()
        };
        let dest_y = y + top as f32 * to_h - offset.1 as f32;
        let dest_x = x - offset.0 as f32;
        // SAFETY: `bgr` holds `px_w * rows` 32-bit pixels as `bmi` says.
        unsafe {
            StretchDIBits(
                dc,
                dest_x.round() as i32,
                dest_y.round() as i32,
                (px_w as f32 * to_w).round() as i32,
                (rows as f32 * to_h).round().max(1.0) as i32,
                0,
                0,
                px_w as i32,
                rows as i32,
                bgr.as_ptr().cast(),
                &bmi,
                DIB_RGB_COLORS,
                SRCCOPY,
            )
        };
        top += rows;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_fit_the_paper() {
        // A4 at 600 dpi on A4 paper: the whole sheet.
        let a4 = (793.7, 1122.5);
        let (x, y, w, h) = placement(a4, (600, 600), (4960, 7016));
        assert!(x.abs() < 1.0 && y.abs() < 1.0);
        assert!((w - 4960.0).abs() < 2.0 && (h - 7016.0).abs() < 2.0);
        // Letter on A4: centred, not larger than the paper.
        let (x, _, w, h) = placement((816.0, 1056.0), (600, 600), (4960, 7016));
        assert!(w <= 4960.0 && h <= 7016.0 && x >= 0.0);
    }

    #[test]
    fn strings() {
        assert_eq!(wide("ab"), vec![97, 98, 0]);
        assert_eq!(from_wide_field(&[104, 105, 0, 120]), "hi");
    }

    /// Prints a page on "Microsoft Print to PDF" into a file (a real
    /// spooler job; run by hand: `cargo test -p rustomium --bin rustomium
    /// printers -- --ignored`).
    #[test]
    #[ignore = "uses the system's print spooler"]
    fn prints_on_microsoft_print_to_pdf() {
        let printers = list();
        eprintln!("printers: {printers:?}");
        let name = "Microsoft Print to PDF";
        if !printers.iter().any(|p| p.name == name) {
            return;
        }
        let caps = capabilities(name).expect("capabilities");
        eprintln!(
            "papers: {}, duplex {}, colour {}, copies {}",
            caps.papers.len(),
            caps.duplex,
            caps.color,
            caps.copies
        );
        assert!(caps.papers.iter().any(|p| p.label.contains("A4")));
        let out = std::env::temp_dir().join("rustomium-print-test.pdf");
        let _ = std::fs::remove_file(&out);
        // SAFETY: tests of this module run on one thread here.
        unsafe { std::env::set_var("RUSTOMIUM_PRINT_OUTPUT", &out) };
        let mut list = DisplayList::new();
        list.fill(
            Shape::Rect(Rect::new(100.0, 100.0, 400.0, 300.0)),
            Color::rgba(200, 30, 30, 255),
        );
        let page = PrintPage {
            size: (793.7, 1122.5),
            list: Arc::new(list),
            links: Vec::new(),
        };
        let job = Job {
            printer: name.into(),
            title: "rustOmium test".into(),
            copies: 1,
            duplex: false,
            color: true,
            paper: caps.papers.iter().find(|p| p.label.contains("A4")).cloned(),
            landscape: false,
        };
        print(&job, &[page.clone(), page], &Vec::new).expect("printed");
        // The spooler writes the file in the background.
        for _ in 0..100 {
            if std::fs::metadata(&out).is_ok_and(|m| m.len() > 0) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let pdf = std::fs::read(&out).expect("output written");
        assert!(pdf.starts_with(b"%PDF"));
        eprintln!("wrote {} ({} bytes)", out.display(), pdf.len());
    }
}
