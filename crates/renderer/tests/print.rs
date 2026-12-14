//! Printing the live document (docs/design-printing.md §3): print layout
//! with `@media print` and `@page`, page breaks, links, `beforeprint` /
//! `afterprint`, and the return to screen layout.

use std::time::{Duration, Instant};

use rustomium_gfx::DisplayItem;
use rustomium_gfx::transfer::ListDecoder;
use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::print::{
    PrintInfo, PrintLinkTarget, PrintMargins, PrintSettings, PrintedPage,
};
use rustomium_renderer::{
    FromRenderer, LoadState, NavigationId, RendererHandle, RendererOptions, ToRenderer, Viewport,
    spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
    scale: 1.0,
    dark: false,
};

fn renderer() -> RendererHandle {
    spawn_renderer(
        &ThreadLauncher {
            transport: Transport::InProcessSerialized,
        },
        NetClient::launch_in_process(NetConfig::default()).expect("net"),
        RendererOptions {
            system_fonts: false,
            javascript: true,
            logging: false,
        },
        None,
    )
    .expect("renderer")
}

fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(A[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Collects messages until `stop` holds.
fn wait_for(r: &RendererHandle, mut stop: impl FnMut(&FromRenderer) -> bool) -> Vec<FromRenderer> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut msgs = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "timed out; got {msgs:?}");
        let Ok(Some(m)) = r.recv_timeout(left) else {
            continue;
        };
        if matches!(m, FromRenderer::FrameReady { .. }) {
            let _ = r.frames().take();
        }
        let done = stop(&m);
        msgs.push(m);
        if done {
            return msgs;
        }
    }
}

fn load(r: &RendererHandle, html: &str) {
    r.send(ToRenderer::Resize(VIEWPORT));
    r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: format!("data:text/html;base64,{}", base64(html.as_bytes())),
    });
    wait_for(r, |m| {
        matches!(
            m,
            FromRenderer::LoadState {
                state: LoadState::Complete,
                ..
            }
        )
    });
}

fn title_starting(r: &RendererHandle, prefix: &str) -> String {
    let msgs = wait_for(
        r,
        |m| matches!(m, FromRenderer::Title(t) if t.starts_with(prefix)),
    );
    match msgs.last() {
        Some(FromRenderer::Title(t)) => t.clone(),
        _ => unreachable!(),
    }
}

struct Printed {
    pages: Vec<(PrintedPage, std::sync::Arc<rustomium_gfx::DisplayList>)>,
    info: PrintInfo,
}

fn print(r: &RendererHandle, job: u64, settings: PrintSettings) -> Printed {
    r.send(ToRenderer::PrintLayout { job, settings });
    let msgs = wait_for(
        r,
        |m| matches!(m, FromRenderer::PrintDone { job: j, .. } if *j == job),
    );
    let mut decoder = ListDecoder::new();
    let mut pages = Vec::new();
    let mut info = None;
    for m in msgs {
        match m {
            FromRenderer::PrintPage { job: j, page, .. } if j == job => {
                let list = decoder.decode(page.list.clone()).expect("decodes");
                if page.last_part {
                    pages.push((*page, list));
                }
            }
            FromRenderer::PrintDone { info: i, .. } => info = Some(i),
            _ => {}
        }
    }
    let info = info.expect("done");
    assert_eq!(info.pages as usize, pages.len());
    Printed { pages, info }
}

/// The glyph runs of a list (nested lists included).
fn glyph_runs(list: &rustomium_gfx::DisplayList) -> usize {
    list.items()
        .iter()
        .map(|i| match i {
            DisplayItem::Glyphs(_) => 1,
            DisplayItem::List(l) => glyph_runs(l),
            _ => 0,
        })
        .sum()
}

#[test]
fn pages_follow_breaks_media_and_page_rules() {
    let r = renderer();
    load(
        &r,
        "<!doctype html><title>Doc</title><style>body{margin:0;font:16px/20px sans-serif}\
         @media print { .screen { display: none } }\
         @page { size: 500px 400px; margin: 50px }\
         .b { break-before: page }</style>\
         <p>one</p><p class=b>two</p><p class=b>three</p><p class='b screen'>hidden</p>",
    );
    let printed = print(&r, 1, PrintSettings::default());
    assert_eq!(printed.pages.len(), 3);
    for (page, list) in &printed.pages {
        assert_eq!(page.size, (500.0, 400.0));
        assert!(glyph_runs(list) >= 1);
    }
    assert_eq!(printed.info.title, "Doc");
    assert_eq!(printed.info.page_size, Some((500.0, 400.0)));
    // The user's paper and landscape win over `@page size`.
    let printed = print(
        &r,
        2,
        PrintSettings {
            paper: Some((600.0, 800.0)),
            landscape: Some(true),
            margins: PrintMargins::Custom([0.0; 4]),
            ..PrintSettings::default()
        },
    );
    assert_eq!(printed.pages[0].0.size, (800.0, 600.0));
    r.shutdown();
}

#[test]
fn long_documents_and_tables_fill_pages() {
    let r = renderer();
    let rows = "<tr><td>row</td></tr>".repeat(120);
    load(
        &r,
        &format!(
            "<!doctype html><style>body{{margin:0;font:16px/20px sans-serif}} td{{padding:0}}</style>\
             <table><thead><tr><th>Head</th></tr></thead><tbody>{rows}</tbody></table>"
        ),
    );
    // 121 rows of about 20px on pages of 1123 - 2 * 37.8 px.
    let printed = print(&r, 1, PrintSettings::default());
    assert!(
        (2..=4).contains(&printed.pages.len()),
        "{} pages",
        printed.pages.len()
    );
    r.shutdown();
}

#[test]
fn links_become_page_links() {
    let r = renderer();
    load(
        &r,
        "<!doctype html><style>body{margin:0;font:16px/20px sans-serif}</style>\
         <a href=https://example.com/x>out</a> <a href=#end>in</a>\
         <div style=break-before:page id=end>end</div>",
    );
    let printed = print(&r, 1, PrintSettings::default());
    assert_eq!(printed.pages.len(), 2);
    let links = &printed.pages[0].0.links;
    assert!(
        links
            .iter()
            .any(|l| l.target == PrintLinkTarget::Url("https://example.com/x".into())),
        "{links:?}"
    );
    assert!(
        links
            .iter()
            .any(|l| matches!(l.target, PrintLinkTarget::Page(1, _))),
        "{links:?}"
    );
    r.shutdown();
}

#[test]
fn print_events_and_the_live_document() {
    let r = renderer();
    load(
        &r,
        "<!doctype html><title>t</title><style>body{margin:0} .p{break-before:page}</style>\
         <div>first</div><script>\
         const log = [];\
         addEventListener('beforeprint', () => {\
           log.push('before');\
           for (let i = 0; i < 3; i++) { const d = document.createElement('div');\
             d.className = 'p'; d.textContent = 'added'; document.body.append(d); }\
         });\
         addEventListener('afterprint', () => {\
           log.push('after');\
           document.title = 'done:' + log.join(',') + ':' + innerWidth + ':' + matchMedia('print').matches;\
         });\
         </script>",
    );
    r.send(ToRenderer::PrintBegin);
    // The pages `beforeprint` added print.
    let printed = print(&r, 7, PrintSettings::default());
    assert_eq!(printed.pages.len(), 4);
    r.send(ToRenderer::PrintEnd);
    assert_eq!(title_starting(&r, "done:"), "done:before,after:800:false");
    r.shutdown();
}

#[test]
fn headers_and_footers_and_backgrounds() {
    let r = renderer();
    load(
        &r,
        "<!doctype html><title>Title</title><style>body{margin:0;background:red}</style><p>x</p>",
    );
    let plain = print(&r, 1, PrintSettings::default());
    let decorated = print(
        &r,
        2,
        PrintSettings {
            header_footer: Some("1/2/2026".into()),
            backgrounds: true,
            ..PrintSettings::default()
        },
    );
    let runs = |p: &Printed| glyph_runs(&p.pages[0].1);
    // Date, title, URL, page number.
    assert!(
        runs(&decorated) >= runs(&plain) + 4,
        "{} {}",
        runs(&decorated),
        runs(&plain)
    );
    let fills = |p: &Printed| {
        p.pages[0]
            .1
            .items()
            .iter()
            .filter(|i| matches!(i, DisplayItem::Fill { .. }))
            .count()
    };
    assert!(fills(&decorated) > fills(&plain));
    r.shutdown();
}
