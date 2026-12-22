//! End-to-end tests of page text selection, copying, contentEditable
//! editing, the top layer (popover light dismiss, modal dialog
//! inertness) and find in page, through the renderer's IPC protocol.
//!
//! Re-bless the find-in-page golden with:
//!
//! ```sh
//! RUSTOMIUM_BLESS=1 cargo test -p rustomium-renderer --test selection
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustomium_gfx::{CpuRenderer, DisplayList, RgbaImage};
use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::protocol::EditCommand;
use rustomium_renderer::{
    ClickModifiers, Frame, FromRenderer, MouseButton, NavigationId, RendererHandle,
    RendererOptions, ToRenderer, Viewport, load_blocking, spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 600.0,
    height: 400.0,
    scale: 1.0,
    dark: false,
};

fn page_url(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/pages")
        .join(name);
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

fn load(r: &RendererHandle, name: &str) {
    let url = page_url(name);
    let out = load_blocking(r, NavigationId(1), &url, VIEWPORT, Duration::from_secs(60));
    assert!(out.complete, "{url} did not finish loading");
}

fn wait_for(
    r: &RendererHandle,
    timeout: Duration,
    mut stop: impl FnMut(&FromRenderer) -> bool,
) -> (Vec<FromRenderer>, Option<Arc<Frame>>) {
    let deadline = Instant::now() + timeout;
    let mut msgs = Vec::new();
    let mut frame = None;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let Ok(Some(m)) = r.recv_timeout(left) else {
            break;
        };
        if matches!(m, FromRenderer::FrameReady { .. })
            && let Some(f) = r.frames().take()
        {
            frame = Some(f);
        }
        let done = stop(&m);
        msgs.push(m);
        if done {
            break;
        }
    }
    (msgs, frame)
}

fn wait_title(r: &RendererHandle, want: &str) -> String {
    let (msgs, _) = wait_for(
        r,
        Duration::from_secs(10),
        |m| matches!(m, FromRenderer::Title(t) if t == want),
    );
    msgs.iter()
        .rev()
        .find_map(|m| match m {
            FromRenderer::Title(t) => Some(t.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no title {want:?} in {msgs:?}"))
}

fn press(r: &RendererHandle, down: bool, x: f32, y: f32, modifiers: ClickModifiers) {
    r.send(ToRenderer::PointerMove(Some((x, y))));
    r.send(ToRenderer::MouseButton {
        down,
        x,
        y,
        button: MouseButton::Primary,
        modifiers,
    });
}

fn click(r: &RendererHandle, x: f32, y: f32) {
    press(r, true, x, y, ClickModifiers::default());
    press(r, false, x, y, ClickModifiers::default());
    r.send(ToRenderer::Click {
        x,
        y,
        button: MouseButton::Primary,
        modifiers: ClickModifiers::default(),
    });
}

fn key_with(r: &RendererHandle, key: &str, text: Option<&str>, modifiers: ClickModifiers) {
    for down in [true, false] {
        r.send(ToRenderer::Key {
            down,
            key: key.into(),
            code: String::new(),
            text: if down { text.map(str::to_owned) } else { None },
            modifiers,
            repeat: false,
        });
    }
}

fn key(r: &RendererHandle, k: &str, text: Option<&str>) {
    key_with(r, k, text, ClickModifiers::default());
}

fn ctrl() -> ClickModifiers {
    ClickModifiers {
        command: true,
        ctrl: true,
        ..ClickModifiers::default()
    }
}

fn clipboard(msgs: &[FromRenderer]) -> Option<(String, Option<String>)> {
    msgs.iter().rev().find_map(|m| match m {
        FromRenderer::SetClipboard { text, html } => Some((text.clone(), html.clone())),
        _ => None,
    })
}

#[test]
fn drag_select_copy_and_word_selection() {
    let r = renderer();
    load(&r, "selection.html");
    // Drag across the first line.
    press(&r, true, 1.0, 15.0, ClickModifiers::default());
    r.send(ToRenderer::PointerMove(Some((300.0, 15.0))));
    press(&r, false, 300.0, 15.0, ClickModifiers::default());
    assert_eq!(wait_title(&r, "sel:Hello world"), "sel:Hello world");
    // Copy: a `copy` event, then the clipboard (text and HTML).
    key_with(&r, "c", None, ctrl());
    let (msgs, _) = wait_for(&r, Duration::from_secs(10), |m| {
        matches!(m, FromRenderer::SetClipboard { .. })
    });
    let (text, html) = clipboard(&msgs).expect("clipboard write");
    assert_eq!(text, "Hello world");
    assert!(html.is_some_and(|h| h.contains("Hello world")));
    // Shift+click extends into the second line, across the <b>.
    press(
        &r,
        true,
        120.0,
        55.0,
        ClickModifiers {
            shift: true,
            ..ClickModifiers::default()
        },
    );
    press(&r, false, 120.0, 55.0, ClickModifiers::default());
    // (`document.title` collapses the line break to a space.)
    let t = wait_for(
        &r,
        Duration::from_secs(10),
        |m| matches!(m, FromRenderer::Title(t) if t.starts_with("sel:Hello world Second")),
    )
    .0;
    assert!(
        t.iter().any(
            |m| matches!(m, FromRenderer::Title(t) if t.starts_with("sel:Hello world Second"))
        ),
        "{t:?}"
    );
    // Double-click selects a word.
    click(&r, 70.0, 15.0);
    press(&r, true, 70.0, 15.0, ClickModifiers::default());
    press(&r, false, 70.0, 15.0, ClickModifiers::default());
    assert_eq!(wait_title(&r, "sel:world"), "sel:world");
    // user-select: none text cannot be selected.
    press(&r, true, 1.0, 95.0, ClickModifiers::default());
    r.send(ToRenderer::PointerMove(Some((200.0, 95.0))));
    press(&r, false, 200.0, 95.0, ClickModifiers::default());
    // Ctrl+A selects the whole body.
    key_with(&r, "a", None, ctrl());
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(10),
        |m| matches!(m, FromRenderer::Title(t) if t.contains("Not selectable")),
    );
    assert!(
        !msgs
            .iter()
            .any(|m| matches!(m, FromRenderer::Title(t) if t == "sel:Not selectable")),
        "{msgs:?}"
    );
    r.shutdown();
}

#[test]
fn content_editable_typing() {
    let r = renderer();
    load(&r, "editable.html");
    // Click at the end of "ab": focus + caret.
    click(&r, 250.0, 12.0);
    key(&r, "c", Some("c"));
    assert_eq!(wait_title(&r, "v:insertText:abc"), "v:insertText:abc");
    key(&r, "Enter", None);
    key(&r, "d", Some("d"));
    assert_eq!(
        wait_title(&r, "v:insertText:<div>abc</div><div>d</div>"),
        "v:insertText:<div>abc</div><div>d</div>"
    );
    key(&r, "Backspace", None);
    key(&r, "Backspace", None);
    assert_eq!(
        wait_title(&r, "v:deleteContentBackward:<div>abc</div>"),
        "v:deleteContentBackward:<div>abc</div>"
    );
    key_with(
        &r,
        "Enter",
        None,
        ClickModifiers {
            shift: true,
            ..ClickModifiers::default()
        },
    );
    assert_eq!(
        wait_title(&r, "v:insertLineBreak:<div>abc<br><br></div>"),
        "v:insertLineBreak:<div>abc<br><br></div>"
    );
    key_with(&r, "z", None, ctrl());
    assert_eq!(
        wait_title(&r, "v:historyUndo:<div>abc</div>"),
        "v:historyUndo:<div>abc</div>"
    );
    // Paste from the browser (system clipboard contents).
    r.send(ToRenderer::Edit(EditCommand::Paste {
        text: "XY".into(),
        html: None,
        png: None,
    }));
    assert_eq!(
        wait_title(&r, "v:insertFromPaste:<div>abcXY</div>"),
        "v:insertFromPaste:<div>abcXY</div>"
    );
    // Arrow keys move the caret.
    key(&r, "ArrowLeft", None);
    key(&r, "ArrowLeft", None);
    key(&r, "-", Some("-"));
    assert_eq!(
        wait_title(&r, "v:insertText:<div>abc-XY</div>"),
        "v:insertText:<div>abc-XY</div>"
    );
    r.shutdown();
}

/// Enter in a list item adds an item, Enter in an empty item leaves the
/// list, Backspace at the start of a block joins it with the previous one,
/// and execCommand list / block commands from the keyboard shortcuts' path.
#[test]
fn content_editable_lists_and_blocks() {
    let r = renderer();
    load(&r, "editable-list.html");
    // Click right of "one": caret at the end of the item.
    click(&r, 250.0, 12.0);
    key(&r, "Enter", None);
    key(&r, "t", Some("t"));
    assert_eq!(
        wait_title(&r, "v:insertText:<ul><li>one</li><li>t</li></ul>"),
        "v:insertText:<ul><li>one</li><li>t</li></ul>"
    );
    key(&r, "Enter", None);
    // Enter in the empty item: the list ends, a paragraph follows.
    key(&r, "Enter", None);
    key(&r, "x", Some("x"));
    assert_eq!(
        wait_title(
            &r,
            "v:insertText:<ul><li>one</li><li>t</li></ul><div>x</div>"
        ),
        "v:insertText:<ul><li>one</li><li>t</li></ul><div>x</div>"
    );
    // Backspace at the start of the paragraph joins it with the last item.
    key(&r, "ArrowLeft", None);
    key(&r, "Backspace", None);
    assert_eq!(
        wait_title(
            &r,
            "v:deleteContentBackward:<ul><li>one</li><li>tx</li></ul>"
        ),
        "v:deleteContentBackward:<ul><li>one</li><li>tx</li></ul>"
    );
    key_with(&r, "z", None, ctrl());
    assert_eq!(
        wait_title(
            &r,
            "v:historyUndo:<ul><li>one</li><li>t</li></ul><div>x</div>"
        ),
        "v:historyUndo:<ul><li>one</li><li>t</li></ul><div>x</div>"
    );
    r.shutdown();
}

/// execCommand list, indent, block, alignment and inline style commands
/// (the Editing APIs engine) with their states, values and input types,
/// on a page with real style (computed `display`, `font-weight`, ...).
#[test]
fn rich_text_exec_commands() {
    let r = renderer();
    load(&r, "editing-commands.html");
    key(&r, "F2", None);
    let (msgs, _) = wait_for(
        &r,
        Duration::from_secs(10),
        |m| matches!(m, FromRenderer::Title(t) if t.starts_with("r:")),
    );
    let title = msgs
        .iter()
        .find_map(|m| match m {
            FromRenderer::Title(t) if t.starts_with("r:") => Some(t.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no result in {msgs:?}"));
    let parts: Vec<&str> = title["r:".len()..].split('|').collect();
    assert_eq!(parts, EXPECTED_COMMANDS);
    r.shutdown();
}

const EXPECTED_COMMANDS: &[&str] = &[
    "<ol><li>one</li><li>two</li></ol>",
    "true",
    // indent nests the item in a sublist; outdent twice leaves the list.
    "<ol><li>one</li><ol><li>two</li></ol></ol>",
    "<ol><li>one</li></ol><div>two</div>",
    "<ol><li>one</li></ol><h2>two</h2>",
    "h2",
    "<div style=\"text-align: center\"><h2>two</h2></div>",
    "true",
    // The heading is already bold: bold turns it off.
    "<h2><font color=\"#ff0000\"><span style=\"font-weight: normal;\">two</span></font></h2>",
    "false",
    "rgb(255, 0, 0)",
    "<h2><s>two</s></h2>",
    "true",
    "<h2><a href=\"https://example.com/\"><s>two</s></a></h2>",
    "<h2><s>two</s></h2>",
    "insertOrderedList,formatIndent,formatOutdent,formatOutdent,,formatJustifyCenter,formatBold,formatFontColor,formatRemove,formatStrikeThrough,insertLink,",
];

#[test]
fn popover_light_dismiss() {
    let r = renderer();
    // The page opens its popover while loading (title "log:pop-open").
    load(&r, "toplayer.html");
    // A press outside the popover closes it (and still clicks the button).
    click(&r, 20.0, 20.0);
    assert_eq!(
        wait_title(&r, "log:pop-open,outside-click,pop-closed"),
        "log:pop-open,outside-click,pop-closed"
    );
    r.shutdown();
}

#[test]
fn modal_dialog_inertness_and_escape() {
    let r = renderer();
    // The page opens its modal dialog while loading ("log:open:true").
    load(&r, "modal.html");
    // The button outside is inert: the click lands on the backdrop, which
    // belongs to the dialog.
    click(&r, 20.0, 20.0);
    key(&r, "Escape", None);
    assert_eq!(
        wait_title(&r, "log:open:true,dialog-click,cancel,close"),
        "log:open:true,dialog-click,cancel,close"
    );
    r.shutdown();
}

#[test]
fn find_in_page_counts_and_highlights() {
    let r = renderer();
    load(&r, "find.html");
    r.send(ToRenderer::Find {
        query: "fox".into(),
        forward: true,
        next: false,
    });
    let (msgs, _) = wait_for(&r, Duration::from_secs(10), |m| {
        matches!(m, FromRenderer::FindResult { .. })
    });
    let result = msgs.iter().find_map(|m| match m {
        FromRenderer::FindResult { matches, active } => Some((*matches, *active)),
        _ => None,
    });
    // "fox", "Fo|x" across <b>, "FOX"; the display:none one is skipped.
    assert_eq!(result, Some((3, 1)));
    r.send(ToRenderer::Find {
        query: "fox".into(),
        forward: true,
        next: true,
    });
    // (The frame of the first search may come before the second result.)
    let (msgs, _) = wait_for(&r, Duration::from_secs(10), |m| {
        matches!(m, FromRenderer::FindResult { .. })
    });
    let (_, frame) = wait_for(&r, Duration::from_secs(10), |m| {
        matches!(m, FromRenderer::FrameReady { .. })
    });
    let result = msgs.iter().find_map(|m| match m {
        FromRenderer::FindResult { matches, active } => Some((*matches, *active)),
        _ => None,
    });
    assert_eq!(result, Some((3, 2)));
    let frame = frame.expect("a frame with highlights");
    check_golden("find-in-page", &raster(&frame));
    r.send(ToRenderer::Find {
        query: "zebra".into(),
        forward: true,
        next: false,
    });
    let (msgs, _) = wait_for(&r, Duration::from_secs(10), |m| {
        matches!(m, FromRenderer::FindResult { .. })
    });
    assert!(msgs.iter().any(|m| matches!(
        m,
        FromRenderer::FindResult {
            matches: 0,
            active: 0
        }
    )));
    r.send(ToRenderer::StopFind);
    r.shutdown();
}

fn raster(frame: &Frame) -> RgbaImage {
    let mut list = DisplayList::new();
    list.push_list(Arc::clone(&frame.list));
    CpuRenderer::deterministic().render(
        &list,
        VIEWPORT.width as u32,
        VIEWPORT.height as u32,
        1.0,
        frame.background,
    )
}

fn check_golden(name: &str, actual: &RgbaImage) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let path: &Path = &dir.join(format!("{name}.png"));
    if std::env::var_os("RUSTOMIUM_BLESS").is_some() {
        std::fs::create_dir_all(&dir).expect("golden dir");
        actual.save_png(path).expect("write golden");
        return;
    }
    let expected = RgbaImage::load_png(path).unwrap_or_else(|e| {
        panic!(
            "missing golden {}: {e}; run with RUSTOMIUM_BLESS=1",
            path.display()
        )
    });
    let diff = actual.compare(&expected, 24);
    if !diff.is_some_and(|d| d.differing_fraction() <= 0.002) {
        let failures =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/golden-failures");
        std::fs::create_dir_all(&failures).expect("failure dir");
        let out = failures.join(format!("renderer-{name}.png"));
        actual.save_png(&out).expect("write actual");
        panic!(
            "{name}: differs from golden ({diff:?}); actual at {}",
            out.display()
        );
    }
}
