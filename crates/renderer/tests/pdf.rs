//! The PDF viewer through the renderer's IPC protocol (docs/design-pdf.md):
//! a `.pdf` navigation becomes the viewer, which reports its state and
//! follows the toolbar's commands; broken files get an error page.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    ClickModifiers, FromRenderer, MouseButton, NavigationId, PdfCommand, RendererHandle,
    RendererOptions, ToRenderer, Viewport, load_blocking, spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 600.0,
    height: 400.0,
    scale: 1.0,
    dark: false,
};

/// A PDF of `n` US Letter pages, each with its number as text.
fn write_pdf(n: usize) -> Vec<u8> {
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", 4 + 2 * i)).collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        format!("<< /Type /Pages /Kids [{}] /Count {n} >>", kids.join(" ")),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
    ];
    for i in 0..n {
        let content = format!("BT /F1 24 Tf 72 700 Td (Page number {}) Tj ET", i + 1);
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
            5 + 2 * i
        ));
        objects.push(format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ));
    }
    let mut out = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (i, o) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.push_str(&format!("{} 0 obj\n{o}\nendobj\n", i + 1));
    }
    let xref = out.len();
    out.push_str(&format!(
        "xref\n0 {}\n0000000000 65535 f \n",
        objects.len() + 1
    ));
    for o in offsets {
        out.push_str(&format!("{o:010} 00000 n \n"));
    }
    out.push_str(&format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
        objects.len() + 1
    ));
    out.into_bytes()
}

fn file_url(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

fn renderer() -> RendererHandle {
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    let launcher = ThreadLauncher {
        transport: Transport::InProcessSerialized,
    };
    spawn_renderer(
        &launcher,
        net,
        RendererOptions {
            system_fonts: false,
            javascript: true,
            logging: false,
        },
        None,
    )
    .expect("renderer")
}

fn dir() -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("renderer-pdf");
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Messages until `stop` holds (or `secs` seconds pass).
fn wait_for(
    r: &RendererHandle,
    secs: u64,
    mut stop: impl FnMut(&FromRenderer) -> bool,
) -> Vec<FromRenderer> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut msgs = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let Ok(Some(m)) = r.recv_timeout(left) else {
            break;
        };
        let done = stop(&m);
        msgs.push(m);
        if done {
            break;
        }
    }
    msgs
}

fn pdf_state(m: &FromRenderer) -> Option<(String, u32, u32, f32)> {
    match m {
        FromRenderer::PdfState {
            title,
            page,
            pages,
            zoom,
        } => Some((title.clone(), *page, *pages, *zoom)),
        _ => None,
    }
}

#[test]
fn viewer_reports_state_and_follows_commands() {
    let path = dir().join("three pages.pdf");
    std::fs::write(&path, write_pdf(3)).unwrap();
    let r = renderer();
    let url = file_url(&path);
    let out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete, "{url} did not finish loading");
    assert_eq!(out.title, "three pages.pdf");
    r.send(ToRenderer::Pdf(PdfCommand::GoToPage(3)));
    let msgs = wait_for(&r, 20, |m| pdf_state(m).is_some_and(|s| s.1 == 3));
    let scroll = msgs.iter().find_map(|m| match m {
        FromRenderer::ScrollTo { y, .. } => Some(*y),
        _ => None,
    });
    // Page 3 starts below two 1056 px pages and three 12 px gaps.
    let top = 2.0 * 1056.0 + 2.0 * 12.0;
    assert!(
        scroll.is_some_and(|y| (y - top).abs() < 2.0),
        "scroll {scroll:?}, messages {msgs:?}"
    );
    let state = msgs.iter().rev().find_map(pdf_state).unwrap();
    assert_eq!(state, ("three pages.pdf".to_owned(), 3, 3, 1.0));
    // Zoom in one step, then fit the width (600 px view).
    r.send(ToRenderer::Pdf(PdfCommand::ZoomIn));
    let msgs = wait_for(&r, 20, |m| pdf_state(m).is_some_and(|s| s.3 != 1.0));
    let zoom = msgs.iter().rev().find_map(pdf_state).map(|s| s.3);
    assert_eq!(zoom, Some(1.1), "{msgs:?}");
    r.send(ToRenderer::Pdf(PdfCommand::FitWidth));
    let msgs = wait_for(&r, 20, |m| pdf_state(m).is_some_and(|s| s.3 < 1.0));
    let zoom = msgs.iter().rev().find_map(pdf_state).map(|s| s.3).unwrap();
    assert!((zoom - (600.0 - 32.0) / 816.0).abs() < 0.01, "{zoom}");
    // Find in page searches the text layer.
    r.send(ToRenderer::Find {
        query: "page number".into(),
        forward: true,
        next: false,
    });
    let msgs = wait_for(&r, 20, |m| matches!(m, FromRenderer::FindResult { .. }));
    assert!(
        msgs.iter().any(|m| matches!(
            m,
            FromRenderer::FindResult {
                matches: 3,
                active: 1..=3
            }
        )),
        "{msgs:?}"
    );
    r.send(ToRenderer::StopFind);
    // Back to page 1.
    r.send(ToRenderer::Pdf(PdfCommand::GoToPage(1)));
    let msgs = wait_for(&r, 20, |m| pdf_state(m).is_some_and(|s| s.1 == 1));
    assert!(msgs.iter().any(|m| pdf_state(m).is_some_and(|s| s.1 == 1)));
}

#[test]
fn broken_pdf_gets_an_error_page() {
    let path = dir().join("broken.pdf");
    std::fs::write(&path, b"%PDF-1.4\nnot really\n%%EOF").unwrap();
    let r = renderer();
    let url = file_url(&path);
    let out = load_blocking(&r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete, "{url} did not finish loading");
    assert_eq!(out.title, url);
    // Commands to a document that is not a PDF are ignored.
    r.send(ToRenderer::Pdf(PdfCommand::ZoomIn));
    let msgs = wait_for(&r, 2, |m| matches!(m, FromRenderer::PdfState { .. }));
    assert!(!msgs.iter().any(|m| pdf_state(m).is_some()), "{msgs:?}");
}

/// The newest title once one starts with `prefix`.
fn wait_title(r: &RendererHandle, prefix: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut seen = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(
            !left.is_zero(),
            "no title starting with {prefix:?}: {seen:?}"
        );
        if let Ok(Some(FromRenderer::Title(t))) = r.recv_timeout(left) {
            if t.starts_with(prefix) {
                return t;
            }
            seen.push(t);
        }
    }
}

fn click(r: &RendererHandle, x: f32, y: f32) {
    let mods = ClickModifiers::default();
    r.send(ToRenderer::PointerMove(Some((x, y))));
    for down in [true, false] {
        r.send(ToRenderer::MouseButton {
            down,
            x,
            y,
            button: MouseButton::Primary,
            modifiers: mods,
        });
    }
    r.send(ToRenderer::Click {
        x,
        y,
        button: MouseButton::Primary,
        modifiers: mods,
    });
}

#[test]
fn framed_viewer_has_its_own_toolbar() {
    let d = dir();
    std::fs::write(d.join("framed three.pdf"), write_pdf(3)).unwrap();
    let page = d.join("framed.html");
    // The page reports the toolbar buttons' centres, then the labels.
    std::fs::write(
        &page,
        r#"<!doctype html><body style="margin:0">
<iframe id=f src="framed%20three.pdf" style="border:0;width:500px;height:300px"></iframe>
<script>
const at = (d, cmd) => {
  const r = d.querySelector(`[data-pdf-cmd=${cmd}]`).getBoundingClientRect();
  return `${r.x + r.width / 2} ${r.y + r.height / 2}`;
};
function wait() {
  const d = f.contentDocument;
  if (!d || !d.getElementById('pdf-page')) return setTimeout(wait, 20);
  const info = `${at(d, 'next')} ${at(d, 'zoom-in')} ${navigator.pdfViewerEnabled} ${navigator.plugins.length} ${navigator.mimeTypes.length}`;
  setInterval(() => {
    document.title = `state ${d.getElementById('pdf-page').textContent} ${d.getElementById('pdf-zoom').textContent}|${info}`;
  }, 30);
}
wait();
</script>"#,
    )
    .unwrap();
    let r = renderer();
    let out = load_blocking(
        &r,
        NavigationId(1),
        &file_url(&page),
        VIEWPORT,
        Duration::from_secs(60),
    );
    assert!(out.complete);
    let state = if out.title.starts_with("state") {
        out.title.clone()
    } else {
        wait_title(&r, "state")
    };
    let (label, info) = state.split_once('|').unwrap();
    assert_eq!(label, "state 1 100%");
    let v: Vec<&str> = info.split(' ').collect();
    let num = |i: usize| v[i].parse::<f32>().unwrap();
    let (next, zoom_in) = ((num(0), num(1)), (num(2), num(3)));
    // `navigator.pdfViewerEnabled`, and the spec's fixed plugin list.
    assert_eq!(&v[4..], ["true", "5", "2"], "{state}");
    click(&r, next.0, next.1);
    wait_title(&r, "state 2 100%");
    click(&r, zoom_in.0, zoom_in.1);
    wait_title(&r, "state 2 110%");
    // The wheel over the frame scrolls the viewer: the page label follows.
    r.send(ToRenderer::Wheel {
        x: 200.0,
        y: 200.0,
        dx: 0.0,
        dy: 5000.0,
        modifiers: ClickModifiers::default(),
        browser_scrolled: false,
    });
    wait_title(&r, "state 3 110%");
    let _ = r.shutdown();
}
