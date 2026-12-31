//! macOS printers through Print Core (`PMPrinter`, ApplicationServices)
//! with CoreFoundation types from `objc2-core-foundation`: printers and
//! their papers come from Print Core, jobs send our PDF to the printer
//! (`PMPrinterPrintWithFile`, which hands it to CUPS). Two-sided and
//! colour support come from CUPS over IPP ([`super::ipp`]), which macOS
//! runs, when its scheduler answers.

// Print Core is a C API: every call is FFI (each `unsafe` block says why
// it is sound).
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::ptr::NonNull;

use objc2_core_foundation::{CFIndex, CFRetained, CFString, CFURL};

use super::{Capabilities, Job, Paper, Printer};
use crate::tab::PrintPage;

type OSStatus = i32;
/// A Print Core object (`PMPrinter`, `PMPaper`, `PMPrintSession`, ...).
type PMObject = *mut c_void;
/// A CFArrayRef (only read here).
type CFArrayRef = *const c_void;

const NO_ERR: OSStatus = 0;
const PM_DUPLEX_NONE: u32 = 1;
const PM_DUPLEX_NO_TUMBLE: u32 = 2;
const PM_DUPLEX_TUMBLE: u32 = 3;
const PM_PORTRAIT: u16 = 1;
const PM_LANDSCAPE: u16 = 2;
/// Points per millimetre.
const PT_PER_MM: f64 = 72.0 / 25.4;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn PMServerCreatePrinterList(server: PMObject, list: *mut CFArrayRef) -> OSStatus;
    fn PMPrinterGetID(printer: PMObject) -> *const CFString;
    fn PMPrinterGetName(printer: PMObject) -> *const CFString;
    fn PMPrinterIsDefault(printer: PMObject) -> u8;
    fn PMPrinterCreateFromPrinterID(id: &CFString) -> PMObject;
    fn PMPrinterGetPaperList(printer: PMObject, list: *mut CFArrayRef) -> OSStatus;
    fn PMPaperGetID(paper: PMObject, id: *mut *const CFString) -> OSStatus;
    fn PMPaperGetWidth(paper: PMObject, width: *mut f64) -> OSStatus;
    fn PMPaperGetHeight(paper: PMObject, height: *mut f64) -> OSStatus;
    fn PMPaperCreateLocalizedName(
        paper: PMObject,
        printer: PMObject,
        name: *mut *const CFString,
    ) -> OSStatus;
    fn PMCreateSession(session: *mut PMObject) -> OSStatus;
    fn PMCreatePrintSettings(settings: *mut PMObject) -> OSStatus;
    fn PMCreatePageFormatWithPMPaper(format: *mut PMObject, paper: PMObject) -> OSStatus;
    fn PMCreatePageFormat(format: *mut PMObject) -> OSStatus;
    fn PMSessionSetCurrentPMPrinter(session: PMObject, printer: PMObject) -> OSStatus;
    fn PMSessionDefaultPrintSettings(session: PMObject, settings: PMObject) -> OSStatus;
    fn PMSessionDefaultPageFormat(session: PMObject, format: PMObject) -> OSStatus;
    fn PMSetCopies(settings: PMObject, copies: u32, lock: u8) -> OSStatus;
    fn PMSetDuplex(settings: PMObject, mode: u32) -> OSStatus;
    fn PMSetOrientation(format: PMObject, orientation: u16, lock: u8) -> OSStatus;
    fn PMPrintSettingsSetValue(
        settings: PMObject,
        key: &CFString,
        value: *const c_void,
        locked: u8,
    ) -> OSStatus;
    fn PMPrintSettingsSetJobName(settings: PMObject, name: &CFString) -> OSStatus;
    fn PMPrinterPrintWithFile(
        printer: PMObject,
        settings: PMObject,
        format: PMObject,
        mime: &CFString,
        file: &CFURL,
    ) -> OSStatus;
    fn PMRelease(object: PMObject) -> OSStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFArrayGetCount(array: CFArrayRef) -> CFIndex;
    fn CFArrayGetValueAtIndex(array: CFArrayRef, index: CFIndex) -> *const c_void;
    fn CFRelease(object: *const c_void);
}

/// A Print Core object released on drop.
struct Owned(PMObject);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the object came from a Print Core Create call and is
            // released once.
            unsafe { PMRelease(self.0) };
        }
    }
}

/// A CFArray from a Create call, released on drop.
struct OwnedArray(CFArrayRef);

impl Drop for OwnedArray {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the array came from a Create call; released once.
            unsafe { CFRelease(self.0) };
        }
    }
}

/// The objects of `array`.
///
/// # Safety
/// `array` is a live CFArray, not mutated while the pointers are used.
unsafe fn items(array: CFArrayRef) -> Vec<PMObject> {
    if array.is_null() {
        return Vec::new();
    }
    // SAFETY: the caller promises a live array; indices are in bounds.
    let n = unsafe { CFArrayGetCount(array) }.clamp(0, 1024);
    (0..n)
        // SAFETY: as above.
        .map(|i| unsafe { CFArrayGetValueAtIndex(array, i) }.cast_mut())
        .collect()
}

/// The text of a CFString got by a Get call (not owned).
///
/// # Safety
/// `s` is null or a live CFString.
unsafe fn text(s: *const CFString) -> String {
    // SAFETY: the caller promises a live CFString (or null).
    unsafe { s.as_ref() }
        .map(ToString::to_string)
        .unwrap_or_default()
}

pub(super) fn list() -> Vec<Printer> {
    let mut array: CFArrayRef = std::ptr::null();
    // SAFETY: a null server is the local one; the list is a Create result.
    if unsafe { PMServerCreatePrinterList(std::ptr::null_mut(), &mut array) } != NO_ERR {
        return Vec::new();
    }
    let array = OwnedArray(array);
    // SAFETY: the list lives (and is not changed) while it is read.
    unsafe { items(array.0) }
        .into_iter()
        .filter_map(|p| {
            // SAFETY: `p` is a PMPrinter of the live list; Get results
            // are not owned.
            let (id, name, default) = unsafe {
                (
                    text(PMPrinterGetID(p)),
                    text(PMPrinterGetName(p)),
                    PMPrinterIsDefault(p) != 0,
                )
            };
            (!id.is_empty()).then(|| Printer {
                label: if name.is_empty() { id.clone() } else { name },
                name: id,
                default,
            })
        })
        .collect()
}

/// The printer with id `id` (a CUPS queue name).
fn printer(id: &str) -> Option<Owned> {
    let id = CFString::from_str(id);
    // SAFETY: `id` is a live CFString; the printer is a Create result.
    let p = unsafe { PMPrinterCreateFromPrinterID(&id) };
    (!p.is_null()).then_some(Owned(p))
}

/// The printer's papers: (paper object, id, label, size in mm).
fn papers(printer: &Owned) -> Vec<(PMObject, Paper)> {
    let mut array: CFArrayRef = std::ptr::null();
    // SAFETY: a live printer; the list is a Get result owned by it.
    if unsafe { PMPrinterGetPaperList(printer.0, &mut array) } != NO_ERR {
        return Vec::new();
    }
    let mut out = Vec::new();
    // SAFETY: the printer (and so its list) lives while it is read.
    for paper in unsafe { items(array) }.into_iter().take(256) {
        let (mut w, mut h) = (0.0f64, 0.0f64);
        let mut id: *const CFString = std::ptr::null();
        let mut label: *const CFString = std::ptr::null();
        // SAFETY: `paper` is a PMPaper of the live list; the out
        // pointers are valid; the localized name is a Create result,
        // released below.
        let (id, label) = unsafe {
            if PMPaperGetWidth(paper, &mut w) != NO_ERR
                || PMPaperGetHeight(paper, &mut h) != NO_ERR
                || PMPaperGetID(paper, &mut id) != NO_ERR
            {
                continue;
            }
            let id_text = text(id);
            let label_text = if PMPaperCreateLocalizedName(paper, printer.0, &mut label) == NO_ERR
                && let Some(l) = NonNull::new(label.cast_mut())
            {
                CFRetained::from_raw(l).to_string()
            } else {
                id_text.clone()
            };
            (id_text, label_text)
        };
        let (w, h) = ((w / PT_PER_MM) as f32, (h / PT_PER_MM) as f32);
        if id.is_empty() || !(w > 1.0 && h > 1.0 && w < 10_000.0 && h < 10_000.0) {
            continue;
        }
        out.push((
            paper,
            Paper {
                id,
                label,
                size_mm: (w.min(h), w.max(h)),
            },
        ));
    }
    out
}

pub(super) fn capabilities(id: &str) -> Option<Capabilities> {
    let p = printer(id)?;
    let papers = papers(&p).into_iter().map(|(_, paper)| paper).collect();
    // Duplex and colour from CUPS when it answers.
    let cups = super::ipp::capabilities_at(&super::ipp::Server::find(), id).ok();
    Some(Capabilities {
        papers,
        duplex: cups.as_ref().is_some_and(|c| c.duplex),
        color: cups.as_ref().is_none_or(|c| c.color),
        copies: true,
    })
}

pub(super) fn print(
    job: &Job,
    _pages: &[PrintPage],
    pdf: &dyn Fn() -> Vec<u8>,
) -> Result<(), String> {
    let p = printer(&job.printer).ok_or("no such printer")?;
    let file = std::env::temp_dir().join(format!(
        "rustomium-print-{}-{}.pdf",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&file, pdf()).map_err(|e| format!("cannot write the job: {e}"))?;
    let result = submit(job, &p, &file);
    let _ = std::fs::remove_file(&file);
    result
}

fn submit(job: &Job, p: &Owned, file: &std::path::Path) -> Result<(), String> {
    let check = |status: OSStatus, what: &str| {
        if status == NO_ERR {
            Ok(())
        } else {
            Err(format!("Print Core: {what} failed ({status})"))
        }
    };
    let (mut session, mut settings, mut format) = (
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        std::ptr::null_mut(),
    );
    // SAFETY: the out pointers are valid; the objects are owned below.
    check(unsafe { PMCreateSession(&mut session) }, "session")?;
    let session = Owned(session);
    // SAFETY: as above.
    check(unsafe { PMCreatePrintSettings(&mut settings) }, "settings")?;
    let settings = Owned(settings);
    check(
        // SAFETY: live session and printer.
        unsafe { PMSessionSetCurrentPMPrinter(session.0, p.0) },
        "choosing the printer",
    )?;
    check(
        // SAFETY: live session and settings.
        unsafe { PMSessionDefaultPrintSettings(session.0, settings.0) },
        "default settings",
    )?;
    let papers = papers(p);
    let paper = job
        .paper
        .as_ref()
        .and_then(|want| papers.iter().find(|(_, paper)| paper.id == want.id));
    // SAFETY: the out pointer is valid; `paper` is a PMPaper of the
    // printer's list, alive while `p` is.
    let made = unsafe {
        match paper {
            Some((obj, _)) => PMCreatePageFormatWithPMPaper(&mut format, *obj),
            None => PMCreatePageFormat(&mut format),
        }
    };
    check(made, "page format")?;
    let format = Owned(format);
    if paper.is_none() {
        check(
            // SAFETY: live session and page format.
            unsafe { PMSessionDefaultPageFormat(session.0, format.0) },
            "default page format",
        )?;
    }
    let name = CFString::from_str(&job.title.chars().take(200).collect::<String>());
    let mime = CFString::from_str("application/pdf");
    let url = CFURL::from_file_path(file).ok_or("bad job file path")?;
    // SAFETY: live settings, page format and printer; the CFStrings and
    // the URL outlive the calls.
    unsafe {
        check(
            PMSetCopies(settings.0, job.copies.clamp(1, 999), 0),
            "copies",
        )?;
        let duplex = match (job.duplex, job.landscape) {
            (false, _) => PM_DUPLEX_NONE,
            (true, false) => PM_DUPLEX_NO_TUMBLE,
            (true, true) => PM_DUPLEX_TUMBLE,
        };
        check(PMSetDuplex(settings.0, duplex), "two-sided")?;
        let orientation = if job.landscape {
            PM_LANDSCAPE
        } else {
            PM_PORTRAIT
        };
        check(PMSetOrientation(format.0, orientation, 0), "orientation")?;
        check(PMPrintSettingsSetJobName(settings.0, &name), "job name")?;
        if !job.color {
            // (Passed to CUPS as the IPP job attribute.)
            let key = CFString::from_str("print-color-mode");
            let value = CFString::from_str("monochrome");
            let value_ptr: *const CFString = &*value;
            check(
                PMPrintSettingsSetValue(settings.0, &key, value_ptr.cast(), 0),
                "colour",
            )?;
        }
        check(
            PMPrinterPrintWithFile(p.0, settings.0, format.0, &mime, &url),
            "printing",
        )
    }
}
