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
