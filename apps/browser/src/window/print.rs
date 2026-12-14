//! Printing: the print preview `rustomium://print` (Ctrl+P, the menu,
//! `window.print()`), Save as PDF and system printers
//! (docs/design-printing.md §5).
//!
//! The preview is an internal page shown in place of the tab's page (a
//! panel over the tab, as in Chrome): while it is open its tab is a
//! second [`Tab`] showing `rustomium://print`, and the page's tab is
//! parked here, still running. The page's own renderer lays the live
//! document out for print (`rustomium_renderer::print`) without loading
//! it again, so form input, script changes and pages from a form
//! submission print as they are. Every change of a setting lays it out
//! again; the browser renders small previews of the pages (on a worker
//! thread) and puts them into the preview page. Print saves a vector PDF
//! (`rustomium_pdf`; `RUSTOMIUM_PRINT_TO=<file>` saves there without a
//! dialog, for tests) or sends the pages to a printer (`crate::printers`).

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use rustomium_features::print_preview::{
    self as ui, Capabilities, Destination, Margins, PAPERS, Preview as Thumb, Settings,
};
use rustomium_gfx::{Affine, Color, CpuRenderer, DisplayList, Rect, Shape};
use rustomium_pdf::{Link, LinkTarget, Metadata, PdfOptions, PdfWriter};
use rustomium_renderer::Waker;
use rustomium_renderer::print::{PrintInfo, PrintLinkTarget, PrintMargins, PrintSettings};
use rustomium_renderer::protocol::PageReply;

use super::WindowState;
use crate::printers;
use crate::tab::{PrintPage, Printed, Tab, TabUpdate};

/// The preview page's URL.
pub(crate) const PREVIEW_URL: &str = "rustomium://print/";
/// CSS px per millimetre.
const PX_PER_MM: f32 = 96.0 / 25.4;
/// Most sheets with a preview image.
const MAX_THUMBS: usize = 40;
/// Width of a preview image in CSS px.
const THUMB_WIDTH: f32 = 520.0;
/// Device pixels per CSS px of preview images.
const THUMB_SCALE: f32 = 1.25;

/// Print job ids.
static JOBS: AtomicU64 = AtomicU64::new(1);
/// How a print job ended: (title, line) for the notification, or the
/// error.
type JobResult = Result<(String, String), String>;
/// A destination's paper: (id, label, size in mm).
type PaperSize = (String, String, (f32, f32));

/// Finished jobs: the tab and how the job ended.
static RESULTS: Mutex<Vec<(u64, JobResult)>> = Mutex::new(Vec::new());
/// Preview images made by workers: (tab, generation, images).
static THUMBS: Mutex<Vec<(u64, u64, Vec<Thumb>)>> = Mutex::new(Vec::new());

thread_local! {
    /// Previews asked for: (tab, `window.print()` request to answer).
    static REQUESTS: RefCell<Vec<(u64, Option<u64>)>> = const { RefCell::new(Vec::new()) };
    /// The preview page being opened (see [`page_html`]).
    static PAGE: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// The print preview of a window.
pub(super) struct Preview {
    /// The tab (shell id).
    tab: u64,
    /// The page's tab, parked while the preview shows.
    real: Tab,
    /// The `window.print()` request to answer when the preview closes.
    reply: Option<u64>,
    settings: Settings,
    destinations: Vec<Destination>,
    capabilities: Capabilities,
    /// Papers of the destination: (id, label, mm).
    papers: Vec<PaperSize>,
    /// The print layout asked last.
    job: u64,
    /// The last print layout.
    printed: Option<(Vec<PrintPage>, PrintInfo)>,
    /// What prints with the settings: the pages chosen, laid out on
    /// sheets.
    sheets: Vec<PrintPage>,
    /// Bumped for each new set of sheets (older preview images are
    /// dropped).
    generation: u64,
    /// Print was pressed while a layout was in flight.
    print_when_ready: bool,
    /// The page range is not valid.
    range_error: Option<String>,
    /// The settings offer "Selection only".
    selection_shown: bool,
    /// What the preview page shows (element, markup), sent again once
    /// the page has loaded.
    shown: Vec<(&'static str, String)>,
    /// The preview page has loaded.
    ready: bool,
    /// The page tab's title, URL, icon and scroll offset in the shell
    /// (restored when the preview closes).
    shell_tab: (
        String,
        String,
        Option<rustomium_ui::Favicon>,
        rustomium_gfx::Vec2,
    ),
    /// The window's parent handle for the save dialog.
    dialog_parent: Option<rfd::FileDialog>,
}

impl std::fmt::Debug for Preview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Preview")
            .field("tab", &self.tab)
            .field("job", &self.job)
            .finish_non_exhaustive()
    }
}

/// Asks for the print preview of `tab` (`reply`: the `window.print()`
/// request to answer when it closes). The window opens it in its next
/// poll (it needs a new tab, see `App::open_print_previews`).
pub(super) fn request(tab: u64, reply: Option<u64>) {
    REQUESTS.with_borrow_mut(|r| {
        if !r.iter().any(|(t, _)| *t == tab) {
            r.push((tab, reply));
        }
    });
}

/// Previews asked for since the last call.
pub(super) fn take_requests() -> Vec<(u64, Option<u64>)> {
    REQUESTS.with_borrow_mut(std::mem::take)
}

/// The HTML of `rustomium://print` while a preview opens (`None`
/// otherwise: the URL typed elsewhere shows nothing).
pub(crate) fn page_html() -> Option<String> {
    PAGE.with_borrow_mut(Option::take)
}

/// Whether `tab` shows a print preview.
pub(super) fn is_preview(state: &WindowState, tab: u64) -> bool {
    state.preview.as_ref().is_some_and(|p| p.tab == tab)
}

fn destinations(printers: &[printers::Printer]) -> Vec<Destination> {
    let mut out = vec![Destination {
        id: ui::PDF.into(),
        label: "Save as PDF".into(),
    }];
    for p in printers {
        out.push(Destination {
            id: p.name.clone(),
            label: p.label.clone(),
        });
    }
    out
}

/// The capabilities and papers of destination `dest`.
fn destination_caps(dest: &str) -> (Capabilities, Vec<PaperSize>) {
    let standard = || {
        PAPERS
            .iter()
            .map(|(id, label, w, h)| ((*id).to_owned(), (*label).to_owned(), (*w, *h)))
            .collect::<Vec<_>>()
    };
    if dest == ui::PDF {
        return (Capabilities::default(), standard());
    }
    match printers::capabilities(dest) {
        Some(c) => {
            let papers: Vec<PaperSize> = c
                .papers
                .iter()
                .map(|p| (p.id.clone(), p.label.clone(), p.size_mm))
                .collect();
            let caps = Capabilities {
                papers: papers.iter().map(|p| (p.0.clone(), p.1.clone())).collect(),
                duplex: c.duplex,
                color: c.color,
                copies: c.copies,
            };
            let papers = if papers.is_empty() {
                standard()
            } else {
                papers
            };
            (caps, papers)
        }
        None => (Capabilities::default(), standard()),
    }
}

/// The default paper of the user's locale: Letter in the US and Canada,
/// A4 elsewhere.
fn default_paper() -> &'static str {
    let locale = std::env::var("LC_PAPER")
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_default();
    if locale.contains("_US") || locale.contains("_CA") {
        "letter"
    } else {
        "a4"
    }
}

impl Preview {
    fn view<'a>(&'a self, title: &'a str, has_selection: bool) -> ui::View<'a> {
        ui::View {
            title,
            destinations: &self.destinations,
            capabilities: &self.capabilities,
            settings: &self.settings,
            has_selection,
        }
    }

    /// The renderer's print settings for the preview's settings.
    fn print_settings(&self) -> PrintSettings {
        let s = &self.settings;
        let paper = self
            .papers
            .iter()
            .find(|p| p.0 == s.paper)
            .or(self.papers.first())
            .map(|p| (p.2.0 * PX_PER_MM, p.2.1 * PX_PER_MM))
            .unwrap_or(rustomium_renderer::print::A4);
        let asked = self.printed.as_ref().and_then(|p| p.1.page_size);
        let margins = match s.margins {
            Margins::Default => PrintMargins::Default,
            Margins::None => PrintMargins::Custom([0.0; 4]),
            Margins::Minimum => PrintMargins::Custom([6.35 * PX_PER_MM; 4]),
            Margins::Custom(mm) => PrintMargins::Custom(mm.map(|v| v * PX_PER_MM)),
        };
        PrintSettings {
            // (A size the document asks for wins, as in other browsers.)
            paper: None,
            default_paper: paper,
            landscape: if asked.is_some() {
                None
            } else {
                Some(s.landscape)
            },
            margins,
            scale: s.scale.map_or(1.0, |p| p as f32 / 100.0),
            backgrounds: s.backgrounds,
            header_footer: s.headers.then(today),
        }
    }

    /// Asks the page's renderer for a new print layout.
    fn layout(&mut self) {
        self.job = JOBS.fetch_add(1, Ordering::Relaxed);
        let settings = self.print_settings();
        if !self.real.print_layout(self.job, settings) {
            self.printed = Some((Vec::new(), PrintInfo::default()));
        }
    }

    /// Lays the pages chosen out on sheets.
    fn compose(&mut self) {
        self.range_error = None;
        let Some((pages, _)) = &self.printed else {
            self.sheets.clear();
            return;
        };
        let chosen: Vec<&PrintPage> = match &self.settings.pages {
            None => pages.iter().collect(),
            Some(range) => match ui::page_range(range, pages.len()) {
                Ok(idx) => idx.iter().filter_map(|&i| pages.get(i)).collect(),
                Err(e) => {
                    self.range_error = Some(e);
                    pages.iter().collect()
                }
            },
        };
        self.sheets = sheets(&chosen, self.settings.per_sheet);
        self.generation += 1;
    }
}

/// Today's date for page headers (UTC, `YYYY-MM-DD`).
fn today() -> String {
    let days = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// `pages` laid out `per_sheet` to a sheet (the sheet is the first
/// page's size, turned for 2 and 6 pages per sheet; links are dropped
/// when pages share a sheet).
fn sheets(pages: &[&PrintPage], per_sheet: u32) -> Vec<PrintPage> {
    if per_sheet <= 1 {
        return pages.iter().map(|p| (*p).clone()).collect();
    }
    let Some(first) = pages.first() else {
        return Vec::new();
    };
    let (cols, rows, turn) = match per_sheet {
        2 => (2, 1, true),
        4 => (2, 2, false),
        6 => (3, 2, true),
        9 => (3, 3, false),
        _ => (4, 4, false),
    };
    let (pw, ph) = first.size;
    let sheet = if turn && pw < ph { (ph, pw) } else { (pw, ph) };
    let (cw, ch) = (sheet.0 / cols as f32, sheet.1 / rows as f32);
    let mut out = Vec::new();
    for group in pages.chunks(cols * rows) {
        let mut list = DisplayList::new();
        for (k, page) in group.iter().enumerate() {
            let (c, r) = ((k % cols) as f32, (k / cols) as f32);
            let s = (cw / page.size.0).min(ch / page.size.1) * 0.96;
            let (w, h) = (page.size.0 * s, page.size.1 * s);
            let x = c * cw + (cw - w) / 2.0;
            let y = r * ch + (ch - h) / 2.0;
            list.push_transform(Affine::translate(x, y) * Affine::scale(s));
            list.push_clip(Shape::Rect(Rect::new(0.0, 0.0, page.size.0, page.size.1)));
            list.push_list(Arc::clone(&page.list));
            list.pop();
            list.pop();
            // A thin frame shows each page's edges.
            list.stroke(
                Shape::Rect(Rect::new(x, y, x + w, y + h)),
                Color::rgba(0, 0, 0, 60),
                rustomium_gfx::StrokeStyle::new(0.5),
            );
        }
        out.push(PrintPage {
            size: sheet,
            list: Arc::new(list),
            links: Vec::new(),
        });
    }
    out
}

/// Opens the print preview of `tab` in `state`, with `preview_tab` (a new
/// tab with the same id; see `App::open_print_previews`).
pub(super) fn open(state: &mut WindowState, tab: u64, reply: Option<u64>, mut preview_tab: Tab) {
    if state.preview.is_some() {
        close(state);
    }
    let Some(i) = state.tabs.iter().position(|t| t.id == tab) else {
        if let Some(id) = reply {
            preview_tab.page_reply(id, PageReply::Done);
        }
        return;
    };
    let printers = printers::list();
    let destinations = destinations(&printers);
    let settings = Settings {
        paper: default_paper().into(),
        ..Settings::default()
    };
    let (capabilities, papers) = destination_caps(&settings.destination);
    let parent = rfd::FileDialog::new().set_parent(&*state.window);
    let title = state.tabs[i].title.clone();
    let shell_tab = {
        let scroll = state.shell.page_scroll(tab);
        let info = state.shell.tabs().iter().find(|t| t.id == tab);
        (
            info.map(|t| t.title.clone()).unwrap_or_default(),
            info.map(|t| t.url.clone()).unwrap_or_default(),
            info.and_then(|t| t.favicon.clone()),
            scroll,
        )
    };
    preview_tab.set_partition(state.tabs[i].partition());
    let mut real = std::mem::replace(&mut state.tabs[i], preview_tab);
    real.print_begin();
    real.set_hidden(true);
    let mut preview = Preview {
        tab,
        real,
        reply,
        settings,
        destinations,
        capabilities,
        papers,
        job: 0,
        printed: None,
        sheets: Vec::new(),
        generation: 0,
        print_when_ready: false,
        range_error: None,
        selection_shown: false,
        shown: Vec::new(),
        ready: false,
        shell_tab,
        dialog_parent: Some(parent),
    };
    PAGE.with_borrow_mut(|p| *p = Some(ui::page(&preview.view(&title, false))));
    state.tabs[i].navigate(PREVIEW_URL, crate::tab::NavAction::Push, 0.0);
    PAGE.with_borrow_mut(|p| *p = None);
    preview.layout();
    state.preview = Some(Box::new(preview));
}

/// Closes the preview: the page's tab comes back, `afterprint` fires and
/// `window.print()` returns.
pub(super) fn close(state: &mut WindowState) {
    let Some(preview) = state.preview.take() else {
        return;
    };
    let Preview {
        tab,
        mut real,
        reply,
        shell_tab: (title, url, favicon, scroll),
        ..
    } = *preview;
    real.print_end();
    // The shell shows the page again.
    let shell = &mut state.shell;
    shell.set_tab_title(
        tab,
        if real.title.is_empty() {
            &title
        } else {
            &real.title
        },
    );
    shell.set_tab_url(tab, if real.url.is_empty() { &url } else { &real.url });
    shell.set_tab_favicon(tab, favicon);
    shell.set_tab_loading(tab, real.loading);
    if let Some(frame) = real.last_frame() {
        shell.set_page(
            tab,
            Some(rustomium_ui::PageView {
                list: frame.list.clone(),
                document_size: rustomium_gfx::Size::new(
                    frame.document_width,
                    frame.document_height,
                ),
                background: frame.background,
                scroll_regions: frame.scroll_regions.clone(),
                scrollers: frame.scrollers.clone(),
                scroll_seq: frame.scroll_seq,
            }),
        );
    }
    shell.scroll_page_to(tab, scroll, false);
    if let Some(id) = reply {
        real.page_reply(id, PageReply::Done);
    }
    let active = state
        .shell
        .tabs()
        .get(state.shell.active_tab())
        .map(|t| t.id);
    real.set_hidden(active != Some(tab));
    match state.tabs.iter().position(|t| t.id == tab) {
        Some(i) => std::mem::replace(&mut state.tabs[i], real).discard(),
        // The tab was closed meanwhile.
        None => real.close(),
    }
    THUMBS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|t| t.0 != tab);
}

/// Polls the parked tab and the preview workers.
pub(super) fn poll(state: &mut WindowState, waker: &Option<Waker>) {
    let Some(preview) = state.preview.as_mut() else {
        return;
    };
    let tab = preview.tab;
    let shown = state
        .tabs
        .iter()
        .find(|t| t.id == tab)
        .is_some_and(|t| t.url.is_empty() || t.url.starts_with("rustomium://print"));
    if !shown {
        // The tab was closed or went elsewhere (typed URL, back button).
        close(state);
        return;
    }
    let mut crashed = false;
    let mut printed = None;
    for update in preview.real.poll() {
        match update {
            TabUpdate::Printed(p) if p.job == preview.job => printed = Some(p),
            TabUpdate::Crashed { .. } => crashed = true,
            _ => {}
        }
    }
    if crashed {
        close(state);
        return;
    }
    if let Some(p) = printed {
        laid_out(state, *p, waker);
    }
    let Some(preview) = state.preview.as_mut() else {
        return;
    };
    let ready: Vec<(u64, u64, Vec<Thumb>)> = {
        let mut t = THUMBS.lock().unwrap_or_else(PoisonError::into_inner);
        let (mine, rest): (Vec<_>, Vec<_>) = t.drain(..).partition(|x| x.0 == tab);
        *t = rest;
        mine
    };
    if let Some((_, _, thumbs)) = ready.into_iter().rfind(|r| r.1 == preview.generation) {
        let html = ui::previews_html(&thumbs, preview.sheets.len());
        show(state, "preview", html);
    }
    // Updates sent before the page loaded are sent again.
    let Some(preview) = state.preview.as_mut() else {
        return;
    };
    let loaded = state
        .tabs
        .iter()
        .find(|t| t.id == tab)
        .is_some_and(|t| !t.loading && t.url.starts_with("rustomium://print"));
    if loaded && !preview.ready {
        preview.ready = true;
        let shown = preview.shown.clone();
        if let Some(t) = state.tabs.iter_mut().find(|t| t.id == tab) {
            for (element, html) in shown {
                t.update_internal_page(PREVIEW_URL, element, html);
            }
        }
    }
}

/// Puts `html` into element `element` of the preview page (now, and
/// again once the page has loaded).
fn show(state: &mut WindowState, element: &'static str, html: String) {
    let Some(preview) = state.preview.as_mut() else {
        return;
    };
    let tab = preview.tab;
    preview.shown.retain(|(e, _)| *e != element);
    preview.shown.push((element, html.clone()));
    if let Some(t) = state.tabs.iter_mut().find(|t| t.id == tab) {
        t.update_internal_page(PREVIEW_URL, element, html);
    }
}

/// A print layout arrived.
fn laid_out(state: &mut WindowState, printed: Printed, waker: &Option<Waker>) {
    let Some(preview) = state.preview.as_mut() else {
        return;
    };
    let Printed { pages, info, .. } = printed;
    // ("Selection only" is not offered yet: printing a selection needs a
    // document of its own.)
    let has_selection = false;
    let title = info.title.clone();
    preview.printed = Some((pages, info));
    preview.compose();
    let selection_changed = preview.selection_shown != has_selection;
    preview.selection_shown = has_selection;
    let count = ui::count_html(preview.sheets.len(), preview.range_error.as_deref());
    let options = ui::options_html(&preview.view(&title, has_selection));
    let tab = preview.tab;
    show(state, "count", count);
    if selection_changed {
        show(state, "options", options);
    }
    let Some(preview) = state.preview.as_mut() else {
        return;
    };
    spawn_thumbs(
        tab,
        preview.generation,
        preview.sheets.clone(),
        waker.clone(),
    );
    if preview.print_when_ready {
        preview.print_when_ready = false;
        start_printing(state);
    }
}

/// Renders preview images of `sheets` on a worker thread.
fn spawn_thumbs(tab: u64, generation: u64, sheets: Vec<PrintPage>, waker: Option<Waker>) {
    let _ = std::thread::Builder::new()
        .name("rustomium-print-preview".into())
        .spawn(move || {
            let mut cpu = CpuRenderer::new();
            let mut thumbs = Vec::new();
            for sheet in sheets.iter().take(MAX_THUMBS) {
                let s = THUMB_WIDTH / sheet.size.0.max(1.0);
                let size = (THUMB_WIDTH, sheet.size.1 * s);
                let scale = s * THUMB_SCALE;
                let (w, h) = (
                    (sheet.size.0 * scale).round().max(1.0) as u32,
                    (sheet.size.1 * scale).round().clamp(1.0, 4096.0) as u32,
                );
                let image = cpu.render_with_videos(
                    &sheet.list,
                    w,
                    h,
                    scale,
                    Color::WHITE,
                    &crate::video::Frames,
                );
                let Ok(png) = image.to_png() else { continue };
                thumbs.push(Thumb {
                    data_url: format!("data:image/png;base64,{}", base64(&png)),
                    size,
                });
                // A newer layout makes these useless.
                if THUMBS
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .any(|t| t.0 == tab && t.1 > generation)
                {
                    return;
                }
            }
            THUMBS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((tab, generation, thumbs));
            if let Some(w) = waker {
                w();
            }
        });
}

fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(char::from(A[(n >> (18 - 6 * i)) as usize & 63]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// An action of the preview page (`rustomium://print/<action>?…`).
pub(super) fn action(state: &mut WindowState, url: &str) {
    let Some(preview) = state.preview.as_mut() else {
        return;
    };
    let path = url
        .strip_prefix(PREVIEW_URL)
        .unwrap_or("")
        .split(['?', '#'])
        .next()
        .unwrap_or("");
    match path {
        "cancel" => close(state),
        "set" | "print" => {
            let new = Settings::from_url(url);
            let dest_changed = new.destination != preview.settings.destination;
            let needs_layout = new.paper != preview.settings.paper
                || new.landscape != preview.settings.landscape
                || new.margins != preview.settings.margins
                || new.scale != preview.settings.scale
                || new.headers != preview.settings.headers
                || new.backgrounds != preview.settings.backgrounds
                || new.selection != preview.settings.selection;
            let recompose =
                new.pages != preview.settings.pages || new.per_sheet != preview.settings.per_sheet;
            preview.settings = new;
            if dest_changed {
                let (caps, papers) = destination_caps(&preview.settings.destination);
                preview.capabilities = caps;
                if !papers.iter().any(|p| p.0 == preview.settings.paper)
                    && let Some(first) = papers.first()
                {
                    preview.settings.paper = first.0.clone();
                }
                preview.papers = papers;
                let (title, sel) = preview
                    .printed
                    .as_ref()
                    .map(|p| (p.1.title.clone(), false))
                    .unwrap_or_default();
                let options = ui::options_html(&preview.view(&title, sel));
                let go = go_label(&preview.settings.destination);
                show(state, "options", options);
                show(state, "go", go);
            }
            let Some(preview) = state.preview.as_mut() else {
                return;
            };
            if needs_layout || dest_changed {
                preview.layout();
            } else if recompose && preview.printed.is_some() {
                preview.compose();
                let count = ui::count_html(preview.sheets.len(), preview.range_error.as_deref());
                let tab = preview.tab;
                spawn_thumbs(tab, preview.generation, preview.sheets.clone(), None);
                show(state, "count", count);
            }
            if path == "print" {
                let Some(preview) = state.preview.as_mut() else {
                    return;
                };
                if preview.printed.is_some() && !(needs_layout || dest_changed) {
                    start_printing(state);
                } else {
                    preview.print_when_ready = true;
                }
            }
        }
        _ => {}
    }
}

fn go_label(dest: &str) -> String {
    if dest == ui::PDF { "Save" } else { "Print" }.into()
}

/// Prints the sheets (in the background) and closes the preview.
fn start_printing(state: &mut WindowState) {
    let Some(preview) = state.preview.as_mut() else {
        return;
    };
    if preview.range_error.is_some() || preview.sheets.is_empty() {
        return;
    }
    let tab = preview.tab;
    let sheets = std::mem::take(&mut preview.sheets);
    let info = preview
        .printed
        .as_ref()
        .map(|p| p.1.clone())
        .unwrap_or_default();
    let s = preview.settings.clone();
    let dialog = preview.dialog_parent.take().map(|d| {
        d.set_file_name(file_name(&info.title, &info.url))
            .add_filter("PDF", &["pdf"])
    });
    let paper = preview
        .papers
        .iter()
        .find(|p| p.0 == s.paper)
        .map(|p| printers::Paper {
            id: p.0.clone(),
            label: p.1.clone(),
            size_mm: p.2,
        });
    close(state);
    let _ = std::thread::Builder::new()
        .name("rustomium-print".into())
        .spawn(move || {
            let result = if s.destination == ui::PDF {
                save_pdf(&sheets, &info, dialog)
                    .map(|p| ("Saved as PDF".to_owned(), p.display().to_string()))
            } else {
                let job = printers::Job {
                    printer: s.destination.clone(),
                    title: if info.title.is_empty() {
                        info.url.clone()
                    } else {
                        info.title.clone()
                    },
                    copies: s.copies,
                    duplex: s.duplex,
                    color: s.color,
                    paper,
                    landscape: sheets.first().is_some_and(|p| p.size.0 > p.size.1),
                };
                printers::print(&job, &sheets, &|| write_pdf(&sheets, &info))
                    .map(|()| ("Sent to the printer".to_owned(), s.destination.clone()))
            };
            match &result {
                Ok((t, l)) => eprintln!("rustomium: {t}: {l}"),
                Err(e) => eprintln!("rustomium: printing failed: {e}"),
            }
            RESULTS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((tab, result));
        });
}

/// Print jobs that finished since the last call.
pub(super) fn finished() -> Vec<(u64, JobResult)> {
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

fn save_pdf(
    pages: &[PrintPage],
    info: &PrintInfo,
    dialog: Option<rfd::FileDialog>,
) -> Result<PathBuf, String> {
    let path = match std::env::var_os("RUSTOMIUM_PRINT_TO") {
        Some(p) => PathBuf::from(p),
        None => dialog.ok_or("canceled")?.save_file().ok_or("canceled")?,
    };
    let pdf = write_pdf(pages, info);
    std::fs::write(&path, pdf).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path)
}

/// A vector PDF of the printed pages (`rustomium_pdf`).
pub(super) fn write_pdf(pages: &[PrintPage], info: &PrintInfo) -> Vec<u8> {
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

    #[test]
    fn base64_encoding() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn pages_per_sheet() {
        let page = |w, h| PrintPage {
            size: (w, h),
            list: Arc::new(DisplayList::new()),
            links: Vec::new(),
        };
        let pages: Vec<PrintPage> = (0..5).map(|_| page(100.0, 200.0)).collect();
        let refs: Vec<&PrintPage> = pages.iter().collect();
        assert_eq!(sheets(&refs, 1).len(), 5);
        let two = sheets(&refs, 2);
        assert_eq!(two.len(), 3);
        // Two pages side by side on a turned sheet.
        assert_eq!(two[0].size, (200.0, 100.0));
        assert_eq!(sheets(&refs, 4).len(), 2);
        assert_eq!(sheets(&refs, 4)[0].size, (100.0, 200.0));
    }
}
