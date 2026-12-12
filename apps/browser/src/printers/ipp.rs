//! Printers (not yet available on this platform).

use super::{Capabilities, Job, Printer};
use crate::tab::PrintPage;

pub(super) fn list() -> Vec<Printer> {
    Vec::new()
}

pub(super) fn capabilities(_printer: &str) -> Option<Capabilities> {
    None
}

pub(super) fn print(_job: &Job, _pages: &[PrintPage], _pdf: &dyn Fn() -> Vec<u8>) -> Result<(), String> {
    Err("printing on printers is not available".into())
}
