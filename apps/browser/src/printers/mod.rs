//! The OS's printers (docs/design-printing.md §6): listing them, what
//! they can do, and printing on them.
//!
//! - Windows: the spooler (`EnumPrintersW`, `DeviceCapabilitiesW`), pages
//!   drawn on the printer's device context ([`windows`]).
//! - Linux and other Unix systems: CUPS over IPP, sending the PDF
//!   ([`ipp`]).
//! - macOS: the Print Core API, sending the PDF ([`macos`]).
//!
//! Everything platform specific (and every `unsafe` block) is in those
//! modules; this one is the interface the print preview uses.

use crate::tab::PrintPage;

/// A printer.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Printer {
    /// Its name (what the OS calls it; also its id).
    pub(crate) name: String,
    /// Whether it is the default printer.
    pub(crate) default: bool,
}

/// A paper size a printer takes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Paper {
    /// An id for the preview's list.
    pub(crate) id: String,
    /// What the list shows.
    pub(crate) label: String,
    /// Width and height in millimetres (portrait).
    pub(crate) size_mm: (f32, f32),
}

/// What a printer can do.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Capabilities {
    /// Paper sizes (the default first).
    pub(crate) papers: Vec<Paper>,
    /// Two-sided printing.
    pub(crate) duplex: bool,
    /// Colour.
    pub(crate) color: bool,
    /// Several copies.
    pub(crate) copies: bool,
}

/// A print job.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Job {
    /// The printer.
    pub(crate) printer: String,
    /// The document's name in the queue.
    pub(crate) title: String,
    /// Copies.
    pub(crate) copies: u32,
    /// Two-sided (long edge).
    pub(crate) duplex: bool,
    /// Colour (`false`: monochrome).
    pub(crate) color: bool,
    /// The paper.
    pub(crate) paper: Option<Paper>,
    /// Landscape sheets.
    pub(crate) landscape: bool,
}

#[cfg(target_os = "macos")]
mod macos;
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) mod ipp;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
use windows as backend;
#[cfg(all(unix, not(target_os = "macos")))]
use ipp as backend;
#[cfg(target_os = "macos")]
use macos as backend;

/// The printers (the default first).
pub(crate) fn list() -> Vec<Printer> {
    let mut list = backend::list();
    list.sort_by_key(|p| !p.default);
    list.truncate(64);
    list
}

/// What `printer` can do (`None`: unknown printer).
pub(crate) fn capabilities(printer: &str) -> Option<Capabilities> {
    backend::capabilities(printer)
}

/// Prints `pages` (the PDF made by `pdf`, for backends that send PDF).
pub(crate) fn print(job: &Job, pages: &[PrintPage], pdf: &dyn Fn() -> Vec<u8>) -> Result<(), String> {
    backend::print(job, pages, pdf)
}

/// A paper of standard size `name` (as printers call them), if known
/// (IPP and Print Core name papers; Windows numbers them).
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn standard_paper(name: &str) -> Option<(f32, f32)> {
    let n = name.to_ascii_lowercase().replace([' ', '_', '-'], "");
    let size = match n.as_str() {
        "a3" | "isoa3" | "isoa3297x420mm" => (297.0, 420.0),
        "a4" | "isoa4" | "isoa4210x297mm" => (210.0, 297.0),
        "a5" | "isoa5" | "isoa5148x210mm" => (148.0, 210.0),
        "b5" | "jisb5" => (182.0, 257.0),
        "letter" | "naletter" | "naletter8.5x11in" => (215.9, 279.4),
        "legal" | "nalegal" | "nalegal8.5x14in" => (215.9, 355.6),
        "tabloid" | "ledger" | "na11x17" | "na11x17in" => (279.4, 431.8),
        "executive" | "naexecutive" => (184.15, 266.7),
        _ => return None,
    };
    Some(size)
}
