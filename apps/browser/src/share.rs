//! Web Share (`navigator.share()`, <https://w3c.github.io/web-share/>):
//! Windows shows its share sheet (the `DataTransferManager` of the
//! browser window) with the page's title, text and link; the promise
//! settles when the user picks a target or dismisses the sheet. Elsewhere,
//! and where the sheet is unavailable, the link (or the text) is copied
//! to the clipboard and the page is told it was shared.

use std::sync::{Mutex, PoisonError};

/// A finished share: (tab, request id, shared).
pub(crate) type Done = (u64, u64, bool);

static DONE: Mutex<Vec<Done>> = Mutex::new(Vec::new());

/// Shares that finished since the last call.
pub(crate) fn finished() -> Vec<Done> {
    std::mem::take(&mut *DONE.lock().unwrap_or_else(PoisonError::into_inner))
}

#[cfg_attr(not(windows), allow(dead_code))]
fn done(entry: Done, waker: &rustomium_renderer::Waker) {
    DONE.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(entry);
    waker();
}

/// What the clipboard fallback copies: the link, else the text, else the
/// title.
pub(crate) fn clipboard_text<'a>(title: &'a str, text: &'a str, url: &'a str) -> &'a str {
    [url, text, title]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or("")
}

/// Shows the OS share sheet of window `hwnd` for request `id` of `tab`;
/// returns `false` if there is none (the caller falls back).
#[cfg(windows)]
pub(crate) fn show_sheet(
    hwnd: isize,
    tab: u64,
    id: u64,
    data: (String, String, String),
    waker: rustomium_renderer::Waker,
) -> bool {
    sheet::show(hwnd, tab, id, data, waker).is_ok()
}

#[cfg(windows)]
mod sheet {
    #![allow(unsafe_code)]

    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};

    use windows::ApplicationModel::DataTransfer::{
        DataPackage, DataRequestedEventArgs, DataTransferManager, ShareCompletedEventArgs,
    };
    use windows::Foundation::{TypedEventHandler, Uri};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::IDataTransferManagerInterop;
    use windows::core::{HSTRING, IInspectable};

    /// The share handler registered on each window's manager (one share
    /// at a time per window: a new one replaces it).
    static HANDLERS: Mutex<Vec<(isize, i64)>> = Mutex::new(Vec::new());

    pub(super) fn show(
        hwnd: isize,
        tab: u64,
        id: u64,
        (title, text, url): (String, String, String),
        waker: rustomium_renderer::Waker,
    ) -> windows::core::Result<()> {
        let interop = windows::core::factory::<DataTransferManager, IDataTransferManagerInterop>()?;
        let window = HWND(hwnd as *mut core::ffi::c_void);
        // SAFETY: `window` is the live top-level window of the browser
        // (the caller's), on its UI thread.
        let manager: DataTransferManager = unsafe { interop.GetForWindow(window)? };
        let mut handlers = HANDLERS.lock().unwrap_or_else(PoisonError::into_inner);
        let mut tokens: HashMap<isize, i64> = handlers.drain(..).collect();
        if let Some(old) = tokens.remove(&hwnd) {
            let _ = manager.RemoveDataRequested(old);
        }
        // Settles the page's promise once.
        let settled = Arc::new(AtomicBool::new(false));
        let finish = {
            let settled = settled.clone();
            move |shared: bool| {
                if !settled.swap(true, Ordering::AcqRel) {
                    super::done((tab, id, shared), &waker);
                }
            }
        };
        let on_request = finish.clone();
        let token = manager.DataRequested(&TypedEventHandler::<
            DataTransferManager,
            DataRequestedEventArgs,
        >::new(move |_, args| {
            let package: DataPackage = args.ok()?.Request()?.Data()?;
            // The sheet needs a title.
            let shown = [title.as_str(), url.as_str(), text.as_str()]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or("rustOmium");
            package.Properties()?.SetTitle(&HSTRING::from(shown))?;
            if !text.is_empty() {
                package.SetText(&HSTRING::from(text.as_str()))?;
            }
            if !url.is_empty() {
                package.SetWebLink(&Uri::CreateUri(&HSTRING::from(url.as_str()))?)?;
            }
            let completed = on_request.clone();
            package.ShareCompleted(
                &TypedEventHandler::<DataPackage, ShareCompletedEventArgs>::new(move |_, _| {
                    completed(true);
                    Ok(())
                }),
            )?;
            let canceled = on_request.clone();
            let cancel = package.ShareCanceled(
                &TypedEventHandler::<DataPackage, IInspectable>::new(move |_, _| {
                    canceled(false);
                    Ok(())
                }),
            );
            // Windows versions without the cancel notice: the share counts
            // as done once the sheet has the data.
            if cancel.is_err() {
                on_request(true);
            }
            Ok(())
        }))?;
        tokens.insert(hwnd, token);
        handlers.extend(tokens);
        drop(handlers);
        // SAFETY: as above.
        unsafe { interop.ShowShareUIForWindow(window) }
    }
}
