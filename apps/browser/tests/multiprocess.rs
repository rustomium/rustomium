//! Real multi-process mode: the network service and renderers run as
//! sandboxed child processes of the `rustomium` binary (P3, D-09).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use rustomium_gfx::{CpuRenderer, DisplayList};
use rustomium_ipc::{ChildExit, ThreadLauncher};
use rustomium_net::{NetClient, NetConfig, SiteLock};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererHandle, RendererOptions, Viewport, load_blocking,
    spawn_site_renderer,
};
use rustomium_sandbox::OsProcessLauncher;

mod support;

const PAGE: &str = "data:text/html,<!doctype html><title>t</title>\
<style>body{margin:8px;font:16px sans-serif}div{width:40px;height:30px;background:%23c33}</style>\
<h1>Hello from a sandboxed renderer</h1><p>Some <b>text</b>.</p><div></div>\
<img src='data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==' width=20 height=20>";

fn exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rustomium"))
}

fn options() -> RendererOptions {
    RendererOptions {
        system_fonts: false,
        javascript: true,
        logging: false,
    }
}

fn viewport() -> Viewport {
    Viewport {
        width: 400.0,
        height: 300.0,
        scale: 1.0,
        dark: false,
    }
}

/// Where failing comparisons leave their images (CI uploads it).
fn artifacts_dir() -> PathBuf {
    let target = std::env::var_os("CARGO_TARGET_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"),
        PathBuf::from,
    );
    target.join("test-artifacts").join("multiprocess")
}

/// Saves the images (and display lists, if given) of a failed comparison
/// under [`artifacts_dir`] and returns where they went.
fn save_diagnostics(
    test: &str,
    images: &[(&str, &rustomium_gfx::RgbaImage)],
    lists: &[(&str, &str)],
) -> String {
    let dir = artifacts_dir().join(test);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return format!("(cannot create {}: {e})", dir.display());
    }
    for (name, image) in images {
        if let Err(e) = image.save_png(dir.join(format!("{name}.png"))) {
            eprintln!("cannot save {name}.png: {e}");
        }
    }
    for (name, text) in lists {
        if let Err(e) = std::fs::write(dir.join(format!("{name}.txt")), text) {
            eprintln!("cannot save {name}.txt: {e}");
        }
    }
    dir.display().to_string()
}

fn render(renderer: &RendererHandle) -> rustomium_gfx::RgbaImage {
    render_with_list(renderer).0
}

/// The page's first complete frame, rendered, and its display list
/// (debug-printed, for diagnostics).
fn render_with_list(renderer: &RendererHandle) -> (rustomium_gfx::RgbaImage, String) {
    let outcome = load_blocking(
        renderer,
        NavigationId(1),
        PAGE,
        viewport(),
        Duration::from_secs(60),
    );
    assert!(outcome.complete, "load did not complete");
    let frame = outcome.frame.expect("a frame");
    assert!(!frame.list.is_empty());
    let mut list = DisplayList::new();
    list.push_list(frame.list.clone());
    let image = CpuRenderer::new().render(&list, 400, 300, 1.0, frame.background);
    (image, format!("{:#?}", frame.list))
}

#[test]
fn sandboxed_renderer_process_renders_like_a_thread() {
    // The children log the sandbox layers in force on this machine.
    let launcher = OsProcessLauncher::new(exe()).arg("--enable-logging");
    let net = NetClient::launch(&launcher, NetConfig::default()).expect("network process");
    assert!(net.is_out_of_process());

    let start = Instant::now();
    let renderer = spawn_site_renderer(&launcher, &net, SiteLock::Opaque, options(), None)
        .expect("renderer process");
    assert!(renderer.is_out_of_process());
    assert!(renderer.pid().is_some());
    let (remote, remote_list) = render_with_list(&renderer);
    eprintln!(
        "out-of-process render in {} ms; {}",
        start.elapsed().as_millis(),
        renderer.frame_stats()
    );
    let stats = renderer.frame_stats();
    assert!(stats.frames >= 1 && stats.shared >= 1, "{stats}");
    assert!(stats.resource_bytes > 0, "the font crossed: {stats}");
    assert_eq!(renderer.shutdown(), ChildExit::Normal);

    // The same page rendered by a renderer thread is pixel-identical.
    let local_net = NetClient::launch_in_process(NetConfig::default()).unwrap();
    let local = spawn_site_renderer(
        &ThreadLauncher::default(),
        &local_net,
        SiteLock::Opaque,
        options(),
        None,
    )
    .unwrap();
    assert!(!local.is_out_of_process());
    let (image, local_list) = render_with_list(&local);
    let diff = remote.compare(&image, 0).expect("same size");
    if diff.differing_pixels != 0 {
        let at = save_diagnostics(
            "sandboxed_renderer_process_renders_like_a_thread",
            &[("process", &remote), ("thread", &image)],
            &[("process-list", &remote_list), ("thread-list", &local_list)],
        );
        panic!("{diff:?}; images and display lists saved in {at}");
    }
    local.shutdown();
    assert_eq!(net.shutdown(), ChildExit::Normal);
}

/// Installed fonts, as a sandboxed renderer process gets them from the
/// browser's font service (D-31): Latin, CJK, Arabic and emoji text.
const FONTS_PAGE: &str = "data:text/html;charset=utf-8,<!doctype html><title>f</title><style>body{margin:8px;font:16px sans-serif}.s{font-family:serif}</style><p>Installed fonts: <b>bold</b> <i>italic</i> <span class=s>serif</span></p><p lang=zh-Hans>%E6%B5%8F%E8%A7%88%E5%99%A8%E6%B8%B2%E6%9F%93%E4%B8%AD%E6%96%87</p><p lang=ja>%E6%97%A5%E6%9C%AC%E8%AA%9E%E3%81%AE%E3%83%86%E3%82%AD%E3%82%B9%E3%83%88</p><p dir=rtl lang=ar>%D9%86%D8%B5 %D8%B9%D8%B1%D8%A8%D9%8A</p><p>%F0%9F%98%80 %E2%98%85</p>";

fn render_page(renderer: &RendererHandle, page: &str) -> rustomium_gfx::RgbaImage {
    let outcome = load_blocking(
        renderer,
        NavigationId(1),
        page,
        viewport(),
        Duration::from_secs(60),
    );
    assert!(outcome.complete, "load did not complete");
    let frame = outcome.frame.expect("a frame");
    let mut list = DisplayList::new();
    list.push_list(frame.list.clone());
    CpuRenderer::new().render(&list, 400, 300, 1.0, frame.background)
}

#[test]
fn sandboxed_renderer_gets_installed_fonts_from_the_browser() {
    let launcher = OsProcessLauncher::new(exe());
    let net = NetClient::launch(&launcher, NetConfig::default()).expect("network process");
    let system = RendererOptions {
        system_fonts: true,
        ..options()
    };
    let renderer = spawn_site_renderer(&launcher, &net, SiteLock::Opaque, system, None).unwrap();
    assert!(renderer.is_out_of_process());
    let remote = render_page(&renderer, FONTS_PAGE);
    let stats = renderer.frame_stats();
    assert_eq!(renderer.shutdown(), ChildExit::Normal);

    // Bundled font only: installed fonts must make a difference.
    let bundled = spawn_site_renderer(&launcher, &net, SiteLock::Opaque, options(), None).unwrap();
    let inter = render_page(&bundled, FONTS_PAGE);
    bundled.shutdown();

    // A renderer thread uses the platform's fonts directly.
    let local_net = NetClient::launch_in_process(NetConfig::default()).unwrap();
    let local = spawn_site_renderer(
        &ThreadLauncher::default(),
        &local_net,
        SiteLock::Opaque,
        system,
        None,
    )
    .unwrap();
    let image = render_page(&local, FONTS_PAGE);
    local.shutdown();
    let diff = remote.compare(&image, 0).expect("same size");
    if diff.differing_pixels != 0 {
        let at = save_diagnostics(
            "sandboxed_renderer_gets_installed_fonts_from_the_browser",
            &[("process", &remote), ("thread", &image)],
            &[],
        );
        panic!("{diff:?}; images saved in {at}");
    }
    let installed = inter
        .compare(&image, 0)
        .expect("same size")
        .differing_pixels
        > 0;
    if installed {
        // Installed font files are named, not sent (the browser maps
        // them; the CJK ones alone are megabytes). The bundled font (about
        // 880 KB) may cross for a character no installed font has.
        assert!(
            stats.resource_bytes < 1_000_000,
            "installed font data crossed: {stats}"
        );
    } else {
        eprintln!("no installed fonts on this machine: only the bundled font compared");
    }
    assert_eq!(net.shutdown(), ChildExit::Normal);
}

/// Waits until the handle reports the renderer gone.
fn wait_gone(renderer: &RendererHandle) -> bool {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if renderer.recv_timeout(Duration::from_millis(200)).is_err() {
            return true;
        }
    }
    false
}

/// A renderer that reaches the sandbox's memory limit is reported as out
/// of memory (the crash page says so), not as an anonymous crash.
#[cfg(windows)]
#[test]
fn out_of_memory_is_reported() {
    let launcher = OsProcessLauncher::new(exe()).env("RUSTOMIUM_TEST_RENDERER_OOM", "1");
    let net = NetClient::launch(&OsProcessLauncher::new(exe()), NetConfig::default())
        .expect("network process");
    let renderer = spawn_site_renderer(&launcher, &net, SiteLock::Opaque, options(), None).unwrap();
    assert!(wait_gone(&renderer));
    let reason = renderer
        .exit_reason(Duration::from_secs(10))
        .expect("exited");
    assert!(reason.starts_with(rustomium_ipc::OUT_OF_MEMORY), "{reason}");
    renderer.shutdown();
    net.shutdown();
}

#[test]
fn crashes_and_lock_violations_end_the_renderer() {
    let launcher = OsProcessLauncher::new(exe());
    let net = NetClient::launch(&launcher, NetConfig::default()).expect("network process");

    // A renderer that dies is reported (the tab shows its crash page).
    let renderer = spawn_site_renderer(&launcher, &net, SiteLock::Opaque, options(), None).unwrap();
    renderer.terminate();
    assert!(wait_gone(&renderer));
    assert!(matches!(renderer.shutdown(), ChildExit::Crashed(_)));

    // A renderer locked to a web site that asks the network service for a
    // local file broke its site lock: the service closes its connection and
    // the browser terminates it.
    let renderer = spawn_site_renderer(
        &launcher,
        &net,
        SiteLock::for_url_str("https://example.com/"),
        options(),
        None,
    )
    .unwrap();
    let file = rustomium_url::Url::parse("file:///").unwrap().href();
    assert!(renderer.send(rustomium_renderer::ToRenderer::Navigate {
        id: NavigationId(1),
        url: file,
    }));
    assert!(wait_gone(&renderer), "renderer still running");
    assert!(matches!(renderer.shutdown(), ChildExit::Crashed(_)));

    // The network service survives misbehaving renderers.
    let renderer = spawn_site_renderer(&launcher, &net, SiteLock::Opaque, options(), None).unwrap();
    render(&renderer);
    renderer.shutdown();
    assert!(net.is_alive());
    net.shutdown();
}

#[test]
fn renderer_process_accepts_messages_before_navigating() {
    // Messages before the first navigation are fine and answered with
    // nothing unexpected.
    let launcher = OsProcessLauncher::new(exe());
    let net = NetClient::launch(&launcher, NetConfig::default()).unwrap();
    let renderer = spawn_site_renderer(&launcher, &net, SiteLock::Opaque, options(), None).unwrap();
    renderer.send(rustomium_renderer::ToRenderer::Stop);
    renderer.send(rustomium_renderer::ToRenderer::Resize(viewport()));
    match renderer.recv_timeout(Duration::from_millis(300)) {
        Ok(None) | Ok(Some(FromRenderer::Cursor(_))) => {}
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(renderer.shutdown(), ChildExit::Normal);
}

/// Collects frames for `d` (keeps the renderer's messages flowing).
fn pump(renderer: &RendererHandle, d: Duration) -> u32 {
    let deadline = Instant::now() + d;
    let mut frames = 0;
    while Instant::now() < deadline {
        if let Ok(Some(FromRenderer::FrameReady { .. })) =
            renderer.recv_timeout(Duration::from_millis(20))
        {
            frames += 1;
            let _ = renderer.frames().take();
        }
    }
    frames
}

/// Frames after the first carry only their display list: fonts and images
/// cross the process boundary once, frames that show nothing new are not
/// sent, and a hidden page sends none.
#[test]
fn frames_do_not_resend_resources() {
    let launcher = OsProcessLauncher::new(exe());
    let net = NetClient::launch(&launcher, NetConfig::default()).expect("network process");
    let renderer = spawn_site_renderer(&launcher, &net, SiteLock::Opaque, options(), None)
        .expect("renderer process");
    // A counter repaints text every 100 ms; another timer changes an
    // attribute that shows nowhere.
    let page = format!(
        "{PAGE}<p id=n>0</p><script>var n = 0;\
         setInterval(function () {{ document.getElementById('n').textContent = ++n; }}, 100);\
         setInterval(function () {{ document.body.dataset.x = n; }}, 10);</script>"
    );
    let outcome = load_blocking(
        &renderer,
        NavigationId(1),
        &page,
        viewport(),
        Duration::from_secs(60),
    );
    assert!(outcome.complete, "load did not complete");
    pump(&renderer, Duration::from_millis(300));
    let before = renderer.frame_stats();
    assert!(
        before.resource_bytes > 0,
        "the font and image crossed: {before}"
    );
    let frames = pump(&renderer, Duration::from_millis(1500));
    let after = renderer.frame_stats();
    assert!(frames >= 5, "{frames} frames: {after}");
    assert_eq!(after.resource_bytes, before.resource_bytes, "{after}");
    assert_eq!(after.resent, 0, "{after}");
    // Each frame is a display list of a few KiB, sent only when the
    // picture changed (the 10 ms timer alone draws no frame).
    let per_frame = (after.bytes - before.bytes) / u64::from(frames.max(1));
    assert!(
        per_frame < 64 * 1024,
        "{per_frame} bytes per frame: {after}"
    );
    assert!(
        frames <= 25,
        "{frames} frames in 1.5 s: unchanged frames were sent"
    );

    // Hidden, the page sends no frames.
    assert!(renderer.send(rustomium_renderer::ToRenderer::SetHidden(true)));
    pump(&renderer, Duration::from_millis(200));
    let hidden = renderer.frame_stats().frames;
    assert_eq!(pump(&renderer, Duration::from_millis(1000)), 0);
    assert_eq!(renderer.frame_stats().frames, hidden);
    assert!(renderer.send(rustomium_renderer::ToRenderer::SetHidden(false)));
    assert!(pump(&renderer, Duration::from_millis(1000)) >= 1);
    assert_eq!(renderer.frame_stats().resource_bytes, before.resource_bytes);
    assert_eq!(renderer.shutdown(), ChildExit::Normal);
    net.shutdown();
}

fn screenshot(extra: &[&str], out: &PathBuf, page: &PathBuf) -> String {
    let output = support::run(
        support::browser()
            .args(extra)
            .args([
                "--content-only",
                "--width",
                "400",
                "--height",
                "300",
                "--screenshot",
            ])
            .arg(out)
            .arg(page),
        Duration::from_secs(120),
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "{stderr}");
    stderr
}

#[test]
fn screenshots_match_in_both_process_models() {
    let dir = std::env::temp_dir().join(format!("rustomium-mp-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (multi, single) = (dir.join("multi.png"), dir.join("single.png"));
    // A local page: loaded by the network service for a file: renderer.
    let page = dir.join("page.html");
    let html = PAGE
        .trim_start_matches("data:text/html,")
        .replace("%23", "#");
    std::fs::write(&page, html).unwrap();
    let log = screenshot(&[], &multi, &page);
    assert!(log.contains("renderer process"), "{log}");
    let log = screenshot(&["--single-process"], &single, &page);
    assert!(!log.contains("renderer process"), "{log}");
    let a = rustomium_gfx::RgbaImage::load_png(&multi).unwrap();
    let b = rustomium_gfx::RgbaImage::load_png(&single).unwrap();
    let diff = a.compare(&b, 0).expect("same size");
    if diff.differing_pixels != 0 {
        let at = save_diagnostics(
            "screenshots_match_in_both_process_models",
            &[("multi", &a), ("single", &b)],
            &[],
        );
        panic!("{diff:?}; images saved in {at}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The media plumbing (M0) with a real, sandboxed media process
/// (`--process-type=media`): brokered link, player keys as capabilities,
/// OS decoder probe inside the sandbox, exit with the renderer's link.
#[test]
fn sandboxed_media_process_serves_its_renderer() {
    use std::sync::{Arc, Mutex, mpsc};

    use rustomium_ipc::os::Transferer;
    use rustomium_ipc::{ProcessKind, ProcessLauncher};
    use rustomium_media::protocol::{CorsMode, MediaErrorCode, PlayerEvent, Preload};
    use rustomium_media::{
        HostConfig, LaunchMedia, MediaClient, MediaHost, MediaReply, MediaToRenderer, PlayerKey,
        RendererPort, RendererToMedia, media_process_main,
    };

    const WAIT: Duration = Duration::from_secs(30);
    let net = NetClient::launch(&ThreadLauncher::default(), NetConfig::default()).unwrap();
    let launcher =
        OsProcessLauncher::new(exe()).process_type(rustomium_sandbox::MEDIA_PROCESS_TYPE);
    let launch: LaunchMedia =
        Arc::new(move || launcher.launch(ProcessKind::Utility, media_process_main));
    let (reply_tx, replies) = mpsc::channel();
    let (violation_tx, violations) = mpsc::channel();
    let (reply_tx, violation_tx) = (Mutex::new(reply_tx), Mutex::new(violation_tx));
    // This test plays the renderer.
    let host = MediaHost::new(
        HostConfig {
            lock: SiteLock::Site("https://example.com".into()),
            group: 1,
            idle_exit: Duration::ZERO,
        },
        launch,
        Some(net.clone()),
        RendererPort {
            transferer: Transferer::local(),
            deliver: Box::new(move |r| {
                let _ = reply_tx.lock().unwrap().send(r);
            }),
            terminate: Box::new(move |reason| {
                let _ = violation_tx.lock().unwrap().send(reason);
            }),
        },
        None,
    );
    let mut client = MediaClient::new();
    let (request, msg) = client.create_player();
    host.handle(msg).unwrap();
    let key = loop {
        let reply = replies.recv_timeout(WAIT).expect("reply");
        client.reply(&reply);
        match reply {
            MediaReply::Connected { .. } => {}
            MediaReply::PlayerCreated { request: r, key } if r == request => break key,
            other => panic!("unexpected {other:?}"),
        }
    };
    assert!(host.media_pid().is_some(), "a separate OS process");
    assert!(client.send(RendererToMedia::Load {
        csp: None,
        key,
        load: 1,
        url: "data:text/plain,not%20audio".into(),
        cors: CorsMode::NoCors,
        origin: "https://example.com".into(),
        referrer: None,
        preload: Preload::Auto,
        video: false,
        play: false,
        mse: false,
    }));
    loop {
        match client.recv_timeout(WAIT) {
            Some(MediaToRenderer {
                event: PlayerEvent::Error { code, .. },
                ..
            }) => {
                assert_eq!(code, MediaErrorCode::SrcNotSupported);
                break;
            }
            Some(MediaToRenderer {
                event: PlayerEvent::Network(_) | PlayerEvent::Buffered(_),
                ..
            }) => {}
            other => panic!("expected an error, got {other:?}"),
        }
    }
    let decoders = host.probe_decoders(WAIT).expect("decoder probe");
    eprintln!("OS decoders in the sandboxed media process: {decoders:?}");
    // The renderer goes away: its media process ends (normally).
    let pid = host.media_pid();
    client.disconnect();
    assert_eq!(
        replies.recv_timeout(WAIT).expect("reply"),
        MediaReply::ProcessGone { crashed: false }
    );
    assert!(!host.is_running());
    // The next player starts a new process; a command naming a key the
    // browser did not create for this renderer is reported.
    let (request, msg) = client.create_player();
    host.handle(msg).unwrap();
    let key = loop {
        let reply = replies.recv_timeout(WAIT).expect("reply");
        client.reply(&reply);
        if let MediaReply::PlayerCreated { request: r, key } = reply
            && r == request
        {
            break key;
        }
    };
    assert_eq!(host.launches(), 2);
    assert_ne!(host.media_pid(), pid);
    assert!(client.send(RendererToMedia::Pause {
        key: PlayerKey(key.0 + 12_345)
    }));
    let reason = violations.recv_timeout(WAIT).expect("violation report");
    assert!(reason.contains("unknown player key"), "{reason}");
    host.shutdown();
    assert!(!host.is_running());
}

/// Media Foundation inside the real media sandbox (milestone M4): the
/// `rustomium` media process, sandboxed (`Level::Strict`: AppContainer +
/// job on Windows), decodes the H.264/AAC fixture to the end: frames of
/// the right size reach the frame ring and the AAC track reaches the audio
/// service. Without OS decoders (Windows N, other systems) the load is
/// "not supported".
#[test]
fn sandboxed_media_process_decodes_h264_and_aac() {
    use std::sync::{Arc, Mutex, mpsc};

    use rustomium_ipc::os::Transferer;
    use rustomium_ipc::{ProcessKind, ProcessLauncher};
    use rustomium_media::protocol::{CorsMode, MediaErrorCode, PlayerEvent, Preload};
    use rustomium_media::{
        AudioConfig, AudioProvider, AudioService, HostConfig, LaunchMedia, MediaClient, MediaHost,
        MediaReply, MediaToRenderer, RendererPort, RendererToMedia, SinkChoice, media_process_main,
    };

    const WAIT: Duration = Duration::from_secs(30);
    let os = rustomium_media::caps::os_codecs();
    let fixture = std::fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/engine/media/tests/fixtures/h264-aac.mp4"),
    )
    .expect("fixture");
    let url = format!("data:video/mp4;base64,{}", base64(&fixture));
    let net = NetClient::launch(&ThreadLauncher::default(), NetConfig::default()).unwrap();
    let launcher = OsProcessLauncher::new(exe())
        .process_type(rustomium_sandbox::MEDIA_PROCESS_TYPE)
        .arg(format!("{}{}", rustomium_media::caps::SWITCH, os.to_list()));
    let launch: LaunchMedia =
        Arc::new(move || launcher.launch(ProcessKind::Utility, media_process_main));
    let audio = AudioService::start(AudioConfig {
        sink: SinkChoice::Null,
        ..AudioConfig::default()
    });
    let a = audio.clone();
    let provider: AudioProvider = Arc::new(move || a.clone());
    let (reply_tx, replies) = mpsc::channel();
    let reply_tx = Mutex::new(reply_tx);
    let host = MediaHost::new(
        HostConfig {
            lock: SiteLock::Site("https://example.com".into()),
            group: 2,
            idle_exit: Duration::ZERO,
        },
        launch,
        Some(net.clone()),
        RendererPort {
            transferer: Transferer::local(),
            deliver: Box::new(move |r| {
                let _ = reply_tx.lock().unwrap().send(r);
            }),
            terminate: Box::new(|reason| panic!("renderer terminated: {reason}")),
        },
        Some(provider),
    );
    let mut client = MediaClient::new();
    let (request, msg) = client.create_player();
    host.handle(msg).unwrap();
    let key = loop {
        let reply = replies.recv_timeout(WAIT).expect("reply");
        client.reply(&reply);
        match reply {
            MediaReply::Connected { .. } => {}
            MediaReply::PlayerCreated { request: r, key } if r == request => break key,
            other => panic!("unexpected {other:?}"),
        }
    };
    assert!(host.media_pid().is_some(), "a separate OS process");
    assert!(client.send(RendererToMedia::Load {
        csp: None,
        key,
        load: 1,
        url,
        cors: CorsMode::NoCors,
        origin: "https://example.com".into(),
        referrer: None,
        preload: Preload::Auto,
        video: true,
        play: true,
        mse: false,
    }));
    let mut sizes = Vec::new();
    let deadline = Instant::now() + WAIT;
    let ended = loop {
        assert!(Instant::now() < deadline, "timed out; frames {sizes:?}");
        if let Some(f) = host.newest_frame(key)
            && sizes.last() != Some(&(f.info.pts_us, f.info.width, f.info.height))
        {
            sizes.push((f.info.pts_us, f.info.width, f.info.height));
        }
        match client.recv_timeout(Duration::from_millis(10)) {
            Some(MediaToRenderer {
                event: PlayerEvent::Ended,
                ..
            }) => break true,
            Some(MediaToRenderer {
                event: PlayerEvent::Error { code, message },
                ..
            }) => {
                assert!(!os.h264, "{message}");
                assert_eq!(code, MediaErrorCode::SrcNotSupported, "{message}");
                break false;
            }
            _ => {}
        }
    };
    if ended {
        assert!(sizes.len() >= 10, "{sizes:?}");
        assert!(
            sizes.iter().all(|&(_, w, h)| (w, h) == (176, 100)),
            "{sizes:?}"
        );
        if os.aac {
            assert!(audio.stats().frames_mixed > 0, "{:?}", audio.stats());
        }
    }
    host.shutdown();
    audio.shutdown();
}

/// Standard base64 (for a `data:` URL).
fn base64(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ABC[(n >> (18 - 6 * i)) as usize & 63]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The task manager (UI-051) with real processes: a row per renderer
/// with the OS's figures and its network bytes, and "End process" (as the
/// task manager does it: `terminate`) ends a renderer, which is reported
/// like any crash and leaves the table while the other one stays.
#[test]
fn task_manager_rows_and_end_process() {
    use rustomium_features::tasks::{
        Measured, NetBytes, NetSource, ProcessInfo, ProcessType, Sampler, TaskTab,
    };
    let launcher = OsProcessLauncher::new(exe());
    let net = NetClient::launch(&launcher, NetConfig::default()).expect("network process");
    let a = spawn_site_renderer(&launcher, &net, SiteLock::Opaque, options(), None).unwrap();
    let b = spawn_site_renderer(&launcher, &net, SiteLock::Opaque, options(), None).unwrap();
    render(&a);
    render(&b);
    let describe = |r: &RendererHandle, tab: u64| {
        let mut p = ProcessInfo::new(ProcessType::Renderer, r.pid());
        p.tabs = vec![TaskTab {
            id: tab,
            title: format!("tab {tab}"),
            url: "data:text/html,x".into(),
        }];
        p.net = NetSource::Connections(vec![r.net_connection().expect("a connection").0]);
        p.can_end = true;
        p
    };
    let processes = |renderers: &[(&RendererHandle, u64)]| {
        let mut list = vec![ProcessInfo::new(
            ProcessType::Browser,
            Some(std::process::id()),
        )];
        let mut service = ProcessInfo::new(ProcessType::Network, net.pid());
        service.net = NetSource::Total;
        list.push(service);
        list.extend(renderers.iter().map(|(r, tab)| describe(r, *tab)));
        list
    };
    let mut usage = |pid: u32| {
        rustomium_ipc::os::process_usage(pid).map(|u| Measured {
            cpu_time: u.cpu_time,
            private_bytes: u.private_bytes,
            working_set: u.working_set,
        })
    };
    let traffic = || {
        let r = net
            .traffic(Duration::from_secs(10))
            .expect("traffic report");
        NetBytes {
            total: r.received + r.sent,
            by_connection: r
                .connections
                .iter()
                .map(|c| (c.connection.0, c.received + c.sent))
                .collect(),
        }
    };
    let mut sampler = Sampler::new();
    let t0 = Instant::now();
    sampler.sample(
        t0,
        processes(&[(&a, 1), (&b, 2)]),
        &mut usage,
        Some(&traffic()),
    );
    std::thread::sleep(Duration::from_millis(500));
    let rows = sampler.sample(
        Instant::now(),
        processes(&[(&a, 1), (&b, 2)]),
        &mut usage,
        Some(&traffic()),
    );
    eprintln!("{}", rustomium_features::tasks::text_table(&rows));
    assert_eq!(rows.len(), 4, "{rows:?}");
    let supported = cfg!(any(windows, target_os = "linux"));
    for r in &rows {
        assert!(r.pid.is_some(), "{r:?}");
        if supported {
            assert!(r.cpu.is_some_and(|c| c >= 0.0), "{r:?}");
            assert!(r.private_bytes.is_some_and(|b| b > 0), "{r:?}");
            assert!(r.working_set.is_some_and(|b| b > 1024 * 1024), "{r:?}");
        }
    }
    let row_of =
        |rows: &[rustomium_features::tasks::Row], pid| rows.iter().find(|r| r.pid == pid).cloned();
    // Each renderer fetched its page through its own connection.
    let ra = row_of(&rows, a.pid()).expect("renderer a");
    assert_eq!(ra.task, "Tab: tab 1");
    assert!(ra.can_end);
    assert!(ra.net_total.is_some_and(|n| n > 100), "{ra:?}");
    let service = row_of(&rows, net.pid()).expect("network service");
    assert!(service.net_total >= ra.net_total);
    assert!(!rows[0].can_end, "never the browser");

    // End process.
    let pid_a = a.pid().unwrap();
    a.terminate();
    assert!(wait_gone(&a), "the renderer is reported gone");
    let reason = a.exit_reason(Duration::from_secs(10));
    assert_eq!(reason.as_deref(), Some("terminated by the browser"));
    let deadline = Instant::now() + Duration::from_secs(10);
    while rustomium_ipc::os::process_usage(pid_a).is_some() {
        assert!(Instant::now() < deadline, "process {pid_a} still runs");
        std::thread::sleep(Duration::from_millis(50));
    }
    let rows = sampler.sample(
        Instant::now(),
        processes(&[(&b, 2)]),
        &mut usage,
        Some(&traffic()),
    );
    assert!(row_of(&rows, Some(pid_a)).is_none());
    let rb = row_of(&rows, b.pid()).expect("renderer b keeps running");
    if supported {
        assert!(rb.private_bytes.is_some());
    }
    let peak = sampler
        .peaks()
        .into_iter()
        .find(|p| p.pid == Some(pid_a))
        .expect("a's peak");
    assert!(!peak.running);
    assert!(matches!(a.shutdown(), ChildExit::Crashed(_)));
    b.shutdown();
    net.shutdown();
}

/// Out-of-process iframes (D-26): a sandboxed frame renderer is locked to
/// the frame's own site and bound to the top-level site. Its requests carry
/// its own origin (not `null`), it gets no cookies (third party), and it
/// still cannot leave its lock.
#[test]
fn frame_renderer_processes_are_bound_to_their_site_and_the_top_level_site() {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let log = seen.clone();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { continue };
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut head = String::new();
            loop {
                let mut l = String::new();
                if r.read_line(&mut l).is_err() || l.trim().is_empty() {
                    break;
                }
                head.push_str(&l);
            }
            log.lock().unwrap().push(head.clone());
            let body = if head.starts_with("GET /f.html") {
                "<!doctype html><title>t</title><script>fetch('/x', {method: 'POST', body: 'b', credentials: 'include'})\
                 .then(r => r.text()).then(t => document.title = 'done ' + t)</script>"
            } else {
                "ok"
            };
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nSet-Cookie: c=1; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let launcher = OsProcessLauncher::new(exe());
    let net = NetClient::launch(&launcher, NetConfig::default()).unwrap();
    let renderer = rustomium_renderer::spawn_frame_renderer(
        &launcher,
        &net,
        None,
        SiteLock::for_url_str("http://localhost/"),
        Some(SiteLock::for_url_str("http://127.0.0.1/")),
        options(),
        None,
    )
    .unwrap();
    assert!(renderer.is_out_of_process());
    renderer.send(rustomium_renderer::ToRenderer::Navigate {
        id: NavigationId(1),
        url: format!("http://localhost:{port}/f.html"),
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut title = String::new();
    while Instant::now() < deadline && !title.starts_with("done") {
        if let Ok(Some(FromRenderer::Title(t))) = renderer.recv_timeout(Duration::from_millis(50)) {
            title = t;
        }
    }
    assert_eq!(title, "done ok");
    let heads = seen.lock().unwrap().clone();
    let x = heads
        .iter()
        .find(|h| h.starts_with("POST /x"))
        .expect("fetched /x");
    assert!(
        x.to_ascii_lowercase()
            .contains(&format!("origin: http://localhost:{port}")),
        "its own origin: {x}"
    );
    assert!(
        !heads
            .iter()
            .any(|h| h.to_ascii_lowercase().contains("\ncookie:")),
        "no third-party cookies: {heads:?}"
    );
    // Leaving the lock (a local file) still ends it.
    renderer.send(rustomium_renderer::ToRenderer::Navigate {
        id: NavigationId(2),
        url: "file:///".into(),
    });
    assert!(wait_gone(&renderer), "renderer still running");
    net.shutdown();
}
