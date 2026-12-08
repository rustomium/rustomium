//! Golden-image tests of the headless shell render (CPU renderer, bundled font).
//!
//! Re-bless after an intentional visual change with:
//!
//! ```sh
//! RUSTOMIUM_BLESS=1 cargo test -p rustomium-ui --test golden
//! ```
//!
//! On mismatch the actual image is written next to the target directory
//! (`target/golden-failures/<name>.png`) for inspection.

use std::path::PathBuf;

use rustomium_gfx::{Point, RgbaImage};
use rustomium_text::FontContext;
use rustomium_ui::{
    BrowserShell, InputEvent, KeyEvent, Modifiers, ScreenshotOptions, ShellOptions, Theme,
    render_screenshot, render_shell,
};

/// Per-channel difference below which pixels count as equal (absorbs
/// anti-aliasing differences between SIMD implementations).
const CHANNEL_TOLERANCE: u8 = 24;
/// Fraction of pixels allowed to exceed the channel tolerance.
const MAX_DIFFERING_FRACTION: f64 = 0.002;

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn failure_dir() -> PathBuf {
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    target.join("golden-failures")
}

fn check(name: &str, actual: &RgbaImage) {
    let path = golden_dir().join(format!("{name}.png"));
    if std::env::var_os("RUSTOMIUM_BLESS").is_some() {
        std::fs::create_dir_all(golden_dir()).expect("create golden dir");
        actual.save_png(&path).expect("write golden");
        return;
    }
    let expected = RgbaImage::load_png(&path).unwrap_or_else(|e| {
        panic!(
            "missing golden {}: {e}; run with RUSTOMIUM_BLESS=1",
            path.display()
        )
    });
    let diff = actual.compare(&expected, CHANNEL_TOLERANCE);
    let ok = diff.is_some_and(|d| d.differing_fraction() <= MAX_DIFFERING_FRACTION);
    if !ok {
        let dir = failure_dir();
        std::fs::create_dir_all(&dir).expect("create failure dir");
        let out = dir.join(format!("{name}.png"));
        actual.save_png(&out).expect("write actual");
        panic!(
            "{name}: render differs from {} ({diff:?}); actual written to {}",
            path.display(),
            out.display()
        );
    }
}

#[test]
fn shell_light() {
    check(
        "shell-light",
        &render_screenshot(&ScreenshotOptions::default()),
    );
}

#[test]
fn shell_dark() {
    check(
        "shell-dark",
        &render_screenshot(&ScreenshotOptions {
            theme: Theme::dark(),
            ..ScreenshotOptions::default()
        }),
    );
}

#[test]
fn shell_hidpi() {
    let image = render_screenshot(&ScreenshotOptions {
        width: 720,
        height: 200,
        scale: 2.0,
        ..ScreenshotOptions::default()
    });
    assert_eq!((image.width, image.height), (1440, 400));
    check("shell-hidpi-2x", &image);
}

#[test]
fn shell_native_frame() {
    check(
        "shell-native-frame",
        &render_screenshot(&ScreenshotOptions {
            width: 720,
            height: 160,
            custom_frame: false,
            ..ScreenshotOptions::default()
        }),
    );
}

#[test]
fn shell_interactive_states() {
    // Three tabs, a hovered tab, and a focused omnibox with a selection.
    let mut shell = BrowserShell::new(ShellOptions {
        theme: Theme::light(),
        custom_frame: true,
        fonts: FontContext::bundled_only(),
    });
    let options = ScreenshotOptions {
        width: 900,
        height: 160,
        ..ScreenshotOptions::default()
    };
    shell.set_size(rustomium_gfx::Size::new(900.0, 160.0));
    shell.add_tab();
    for c in "example.org/a long path".chars() {
        shell.handle_input(&InputEvent::Key(KeyEvent::character(
            &c.to_string(),
            Modifiers::default(),
        )));
    }
    let shift = Modifiers {
        shift: true,
        ..Modifiers::default()
    };
    for _ in 0..4 {
        shell.handle_input(&InputEvent::Key(KeyEvent::named(
            rustomium_ui::NamedKey::ArrowLeft,
            shift,
        )));
    }
    let (tab1, _) = shell.tab_widgets(1).expect("second tab");
    let r = shell.ui().rect(tab1);
    shell.handle_input(&InputEvent::PointerMove(Point::new(
        r.x0 + 30.0,
        r.center().y,
    )));
    check("shell-states", &render_shell(&mut shell, &options));
}

#[test]
fn shell_find_bar() {
    // The find bar open with a query and its match count.
    let mut shell = BrowserShell::new(ShellOptions {
        theme: Theme::light(),
        custom_frame: true,
        fonts: FontContext::bundled_only(),
    });
    let options = ScreenshotOptions {
        width: 900,
        height: 200,
        ..ScreenshotOptions::default()
    };
    shell.set_size(rustomium_gfx::Size::new(900.0, 200.0));
    shell.open_find();
    for c in "needle".chars() {
        shell.handle_input(&InputEvent::Key(KeyEvent::character(
            &c.to_string(),
            Modifiers::default(),
        )));
    }
    let tab = shell.tabs()[0].id;
    shell.set_find_result(tab, 12, 3);
    check("shell-find-bar", &render_shell(&mut shell, &options));
}

#[test]
fn shell_pdf_bar() {
    // A tab showing a PDF: the viewer's toolbar under the main toolbar.
    let mut shell = plain_shell(900.0, 200.0);
    let options = ScreenshotOptions {
        width: 900,
        height: 200,
        ..ScreenshotOptions::default()
    };
    let tab = shell.tabs()[0].id;
    shell.set_pdf_state(
        tab,
        Some(rustomium_ui::PdfState {
            title: "Quarterly report.pdf".into(),
            page: 3,
            pages: 12,
            zoom: 1.25,
        }),
    );
    check("shell-pdf-bar", &render_shell(&mut shell, &options));
}

fn plain_shell(width: f32, height: f32) -> BrowserShell {
    let mut shell = BrowserShell::new(ShellOptions {
        theme: Theme::light(),
        custom_frame: true,
        fonts: FontContext::bundled_only(),
    });
    shell.set_size(rustomium_gfx::Size::new(width, height));
    shell
}

#[test]
fn shell_downloads_bubble() {
    use rustomium_ui::{DownloadItemState, DownloadItemView};
    // The toolbar button with its progress ring and the bubble listing a
    // running, a finished and a dangerous download.
    let mut shell = plain_shell(900.0, 420.0);
    shell.set_downloads(vec![
        DownloadItemView {
            id: 3,
            name: "rustomium-setup.exe".into(),
            status: "This type of file can harm your computer".into(),
            progress: None,
            state: DownloadItemState::Dangerous,
        },
        DownloadItemView {
            id: 2,
            name: "dataset.zip".into(),
            status: "12 MB of 30 MB".into(),
            progress: Some(0.4),
            state: DownloadItemState::InProgress,
        },
        DownloadItemView {
            id: 1,
            name: "report.pdf".into(),
            status: "Done, 1.2 MB".into(),
            progress: Some(1.0),
            state: DownloadItemState::Complete,
        },
    ]);
    assert!(
        shell.downloads_bubble_open(),
        "a new download opens the bubble"
    );
    let options = ScreenshotOptions {
        width: 900,
        height: 420,
        ..ScreenshotOptions::default()
    };
    check(
        "shell-downloads-bubble",
        &render_shell(&mut shell, &options),
    );
}

#[test]
fn shell_password_bubble() {
    use rustomium_ui::PasswordPromptView;
    // "Save password?" anchored under the omnibox.
    let mut shell = plain_shell(900.0, 320.0);
    shell.show_password_prompt(Some(PasswordPromptView {
        username: "ann@example.com".into(),
        update: false,
        origin: "https://accounts.example.com".into(),
    }));
    let options = ScreenshotOptions {
        width: 900,
        height: 320,
        ..ScreenshotOptions::default()
    };
    check("shell-password-bubble", &render_shell(&mut shell, &options));
}

fn field_menu_golden(theme: Theme, name: &str) {
    // The omnibox's context menu: some entries disabled, one highlighted.
    let mut shell = BrowserShell::new(ShellOptions {
        theme,
        custom_frame: true,
        fonts: FontContext::bundled_only(),
    });
    shell.set_size(rustomium_gfx::Size::new(900.0, 360.0));
    shell.paint();
    shell.ui().clipboard().write_text("https://example.org/");
    let omnibox = shell.omnibox();
    let r = shell.ui().rect(omnibox);
    let at = Point::new(r.x0 + 140.0, r.center().y);
    shell.handle_input(&InputEvent::PointerMove(at));
    shell.handle_input(&InputEvent::PointerDown {
        pos: at,
        button: rustomium_ui::PointerButton::Secondary,
    });
    for _ in 0..3 {
        shell.handle_input(&InputEvent::Key(KeyEvent::named(
            rustomium_ui::NamedKey::ArrowDown,
            Modifiers::default(),
        )));
    }
    assert!(shell.field_menu().is_open());
    let options = ScreenshotOptions {
        width: 900,
        height: 360,
        ..ScreenshotOptions::default()
    };
    check(name, &render_shell(&mut shell, &options));
}

#[test]
fn shell_field_menu_light() {
    field_menu_golden(Theme::light(), "shell-field-menu-light");
}

#[test]
fn shell_field_menu_dark() {
    field_menu_golden(Theme::dark(), "shell-field-menu-dark");
}

fn dropdown_golden(theme: Theme, name: &str) {
    use rustomium_ui::{OMNIBOX_DEBOUNCE, OmniboxSuggestion, SuggestionKind};
    // The omnibox dropdown: "ex" completed inline to example.com, the
    // search row and history rows, matches in bold.
    let mut shell = BrowserShell::new(ShellOptions {
        theme,
        custom_frame: true,
        fonts: FontContext::bundled_only(),
    });
    shell.set_size(rustomium_gfx::Size::new(900.0, 360.0));
    shell.paint();
    shell.focus_omnibox();
    for c in "ex".chars() {
        shell.handle_input(&InputEvent::Key(KeyEvent::character(
            &c.to_string(),
            Modifiers::default(),
        )));
    }
    shell.set_time(1.0 + OMNIBOX_DEBOUNCE);
    let q = shell.take_omnibox_query().expect("query");
    let history = |title: &str, shown: &str| OmniboxSuggestion {
        kind: SuggestionKind::History,
        title: title.into(),
        detail: shown.into(),
        url: format!("https://{shown}"),
        fill: shown.into(),
    };
    shell.set_omnibox_suggestions(
        q.id,
        vec![
            history("Example Domain", "example.com"),
            OmniboxSuggestion {
                kind: SuggestionKind::Search,
                title: "ex".into(),
                detail: "Search with DuckDuckGo".into(),
                url: "https://duckduckgo.com/?q=ex".into(),
                fill: "ex".into(),
            },
            history("Expressions guide", "docs.example.org/guide/expressions"),
            history("Next steps", "blog.rust.example/next"),
        ],
        Some("ample.com".into()),
    );
    assert!(shell.omnibox_dropdown_open());
    let options = ScreenshotOptions {
        width: 900,
        height: 360,
        ..ScreenshotOptions::default()
    };
    check(name, &render_shell(&mut shell, &options));
}

#[test]
fn shell_omnibox_dropdown_light() {
    dropdown_golden(Theme::light(), "shell-omnibox-dropdown-light");
}

#[test]
fn shell_omnibox_dropdown_dark() {
    dropdown_golden(Theme::dark(), "shell-omnibox-dropdown-dark");
}

#[test]
fn shell_private_window() {
    // A private window: dark violet frame and toolbar, "Private" label in
    // place of the profile button, even with the light theme.
    let mut shell = BrowserShell::new(ShellOptions {
        theme: Theme::light(),
        custom_frame: true,
        fonts: FontContext::bundled_only(),
    });
    let options = ScreenshotOptions {
        width: 720,
        height: 160,
        ..ScreenshotOptions::default()
    };
    shell.set_size(rustomium_gfx::Size::new(720.0, 160.0));
    shell.set_private();
    check("shell-private", &render_shell(&mut shell, &options));
}

fn bookmark(id: i64, title: &str, folder: bool) -> rustomium_ui::BookmarkItem {
    rustomium_ui::BookmarkItem {
        id,
        title: title.into(),
        url: (!folder).then(|| format!("https://{}.example/", id)),
        children: Vec::new(),
    }
}

#[test]
fn shell_bookmarks_bar_and_dialog() {
    use rustomium_ui::{BookmarkEditorView, BookmarkFolder};
    // The bar with a folder and more bookmarks than fit (» at the end),
    // and the star's dialog under the (active) star.
    let mut shell = plain_shell(900.0, 340.0);
    let mut items = vec![
        bookmark(1, "Rust language", false),
        bookmark(2, "Work", true),
        bookmark(3, "News & weather", false),
    ];
    for i in 0..8 {
        items.push(bookmark(10 + i, &format!("Bookmark {i}"), false));
    }
    shell.set_bookmarks_bar(true, 2, items);
    shell.set_bookmarked(true);
    shell.show_bookmark_editor(Some(BookmarkEditorView {
        id: 1,
        title: "Rust language".into(),
        folder: 2,
        folders: vec![BookmarkFolder {
            id: 2,
            title: "Bookmarks bar".into(),
            depth: 0,
        }],
        added: true,
    }));
    let options = ScreenshotOptions {
        width: 900,
        height: 340,
        ..ScreenshotOptions::default()
    };
    check("shell-bookmarks", &render_shell(&mut shell, &options));
}
