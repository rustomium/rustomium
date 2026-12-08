//! `rustomium --screenshot out.png [options] <url>`: loads a page headlessly
//! and renders it with the CPU rasterizer.

use std::io::Write as _;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustomium_gfx::{CpuRenderer, DisplayList, Size};
use rustomium_net::{NetConfig, SiteLock};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererHandle, RendererOptions, ToRenderer, Viewport,
    load_blocking_with, settle_after_load_with,
};
use rustomium_text::FontContext;
use rustomium_ui::{
    BrowserShell, PageView, ScreenshotOptions, ShellOptions, TabInfo, Theme,
    render_shell_with_videos,
};

/// Options for [`screenshot_url`].
#[derive(Debug)]
pub(crate) struct UrlScreenshot {
    pub(crate) url: String,
    pub(crate) output: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) scale: f32,
    pub(crate) dark: bool,
    pub(crate) content_only: bool,
    pub(crate) full_page: bool,
    pub(crate) custom_frame: bool,
    pub(crate) timeout: Duration,
    pub(crate) renderer: RendererOptions,
    pub(crate) bench: BenchHooks,
    /// `--disk-cache-dir`: use (and fill) an HTTP disk cache there.
    pub(crate) disk_cache: Option<std::path::PathBuf>,
}

/// Opt-in hooks for `cargo xtask bench` (`--bench-json`, `--bench-tab`,
/// `--bench-hold`). They only add output and waiting; rendering is unchanged.
#[derive(Debug, Default)]
pub(crate) struct BenchHooks {
    /// Print timings as one JSON line on stdout.
    pub(crate) json: bool,
    /// More URLs to load, each in its own renderer, after the main one.
    pub(crate) tabs: Vec<String>,
    /// Keep every process alive this long after loading (memory snapshots).
    pub(crate) hold: Option<Duration>,
}

/// Microseconds since the Unix epoch (comparable across processes).
fn unix_us(t: SystemTime) -> u128 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_micros())
}

/// Tallest full-page screenshot, in CSS px.
const MAX_FULL_PAGE_HEIGHT: f32 = 16_000.0;

/// A screenshot is taken once the page produced no frame for this long
/// after `load`...
const SETTLE_QUIET: Duration = Duration::from_millis(1500);
/// ...or at most this long after `load` (pages that animate forever).
const SETTLE_MAX: Duration = Duration::from_secs(5);

/// The browser services of a screenshot's renderers: media players
/// through the media broker (as tab 1) and the GL service.
fn services(renderer: &RendererHandle, net: &rustomium_net::NetClient, msg: FromRenderer) {
    match msg {
        FromRenderer::Media(request) => {
            if let Err(reason) = crate::media::from_renderer(renderer, net, 1, request) {
                eprintln!("rustomium: terminating the renderer: {reason}");
                renderer.terminate();
            }
        }
        FromRenderer::WebGlConnect => crate::webgl::connect(renderer),
        // getUserMedia(): a screenshot has no prompt; with the fake UI
        // answering "allow" (tests, `RUSTOMIUM_FAKE_MEDIA_UI=allow`) a
        // secure page gets its devices (the fake ones with
        // `RUSTOMIUM_FAKE_MEDIA`), else it is denied at once.
        FromRenderer::PageRequest {
            id,
            request: rustomium_renderer::protocol::PageRequest::Media { origin, request },
            url,
        } if id != 0 => {
            let secure = rustomium_url::Url::parse(&url).is_ok_and(|u| {
                u.scheme() == "https"
                    || (u.scheme() == "http"
                        && matches!(u.hostname().as_str(), "localhost" | "127.0.0.1" | "[::1]"))
            });
            if secure
                && crate::capture::fake_ui() == Some(true)
                && crate::media::ensure_host(renderer, net, 1)
            {
                let sender = renderer.sender();
                crate::capture::open_then(1, renderer.id(), origin, *request, move |reply| {
                    let _ = sender.send(ToRenderer::PageReply { id, reply });
                });
            } else {
                let reply = rustomium_renderer::protocol::PageReply::Media(Err(
                    rustomium_media::capture::request::CaptureError::denied(),
                ));
                renderer.send(ToRenderer::PageReply { id, reply });
            }
        }
        other => rustomium_renderer::refuse_services(renderer, other),
    }
}

pub(crate) fn screenshot_url(o: &UrlScreenshot) -> ExitCode {
    let start = Instant::now();
    let net = match crate::process::launch_network(NetConfig::default()) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("rustomium: cannot start the network service: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(dir) = &o.disk_cache {
        match rustomium_storage::http_cache_store::SharedHttpCache::open_default(dir) {
            Ok(cache) => net.enable_http_cache(
                Some(Arc::new(cache)),
                rustomium_net::http_cache::DEFAULT_MEMORY_CACHE_BYTES,
            ),
            Err(e) => eprintln!("rustomium: no disk cache in {}: {e}", dir.display()),
        }
    }
    // The page gets what a browser tab has: storage (in memory: a
    // screenshot keeps nothing), media players (silent) and WebGL (on a
    // device of its own).
    let storage =
        rustomium_storage::StorageHandle::launch_in_process(rustomium_storage::Config::new(None))
            .map_err(|e| eprintln!("rustomium: no storage service: {e}"))
            .ok();
    crate::media::use_silent_audio();
    crate::webgl::use_headless_device();
    let lock = SiteLock::for_url_str(&o.url);
    let renderer =
        match crate::process::spawn_renderer(&net, lock, o.renderer, None, storage.as_ref()) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("rustomium: cannot start a renderer: {e}");
                return ExitCode::FAILURE;
            }
        };
    let theme = if o.dark {
        Theme::dark()
    } else {
        Theme::light()
    };
    let mut shell = (!o.content_only).then(|| {
        let mut shell = BrowserShell::new(ShellOptions {
            theme: theme.clone(),
            custom_frame: o.custom_frame,
            fonts: FontContext::bundled_only(),
        });
        shell.set_size(Size::new(o.width as f32, o.height as f32));
        shell.set_tabs(vec![TabInfo::with_url(&o.url, &o.url)], 0);
        shell
    });
    let viewport = match shell.as_mut() {
        Some(s) => {
            let r = s.content_rect();
            Viewport {
                width: r.width(),
                height: r.height(),
                scale: o.scale,
                dark: o.dark,
            }
        }
        None => Viewport {
            width: o.width as f32,
            height: o.height as f32,
            scale: o.scale,
            dark: o.dark,
        },
    }
    .sanitized();
    let nav_start = SystemTime::now();
    // The document scroll offset the page scrolled itself to (scripts,
    // fragment navigation): the screenshot shows the page there.
    let scrolled = std::cell::Cell::new((0.0f32, 0.0f32));
    let mut services = |r: &RendererHandle, msg: FromRenderer| match msg {
        FromRenderer::ScrollTo { x, y } => scrolled.set((x, y)),
        msg => services(r, &net, msg),
    };
    let mut outcome = load_blocking_with(
        &renderer,
        NavigationId(1),
        &o.url,
        viewport,
        o.timeout,
        &mut services,
    );
    // (time waited, whether the frames went quiet before the limit)
    let mut settle = (Duration::ZERO, false);
    if outcome.complete {
        // Pages keep rendering after `load` (data fetched by scripts, such
        // as GitHub's file list): wait until the frames stop changing.
        let left = o.timeout.saturating_sub(start.elapsed());
        let limit = left.min(SETTLE_MAX);
        let waited = settle_after_load_with(
            &renderer,
            NavigationId(1),
            &mut outcome,
            SETTLE_QUIET,
            limit,
            &mut services,
        );
        settle = (waited, waited < limit);
    }
    eprintln!(
        "rustomium: {} {:?} — first frame {}, load {}{}",
        if outcome.url.is_empty() {
            &o.url
        } else {
            &outcome.url
        },
        outcome.title,
        outcome
            .first_frame
            .map_or("-".into(), |d| format!("{} ms", d.as_millis())),
        outcome
            .load_time
            .map_or("-".into(), |d| format!("{} ms", d.as_millis())),
        if outcome.complete {
            ""
        } else {
            " (timed out, rendering what arrived)"
        }
    );
    if renderer.is_out_of_process() {
        eprintln!(
            "rustomium: renderer process {} — frame transfer: {}",
            renderer.pid().unwrap_or(0),
            renderer.frame_stats()
        );
    }
    let mut tabs_complete = 0usize;
    let mut extra = Vec::new();
    for url in &o.bench.tabs {
        let lock = SiteLock::for_url_str(url);
        match crate::process::spawn_renderer(&net, lock, o.renderer, None, storage.as_ref()) {
            Ok(r) => {
                tabs_complete += usize::from(
                    load_blocking_with(
                        &r,
                        NavigationId(1),
                        url,
                        viewport,
                        o.timeout,
                        &mut services,
                    )
                    .complete,
                );
                extra.push(r);
            }
            Err(e) => eprintln!("rustomium: cannot start a renderer for {url}: {e}"),
        }
    }
    if let Some(hold) = o.bench.hold {
        println!(
            "{{\"bench_hold\":true,\"tabs\":{},\"tabs_complete\":{tabs_complete}}}",
            extra.len()
        );
        let _ = std::io::stdout().flush();
        // The page keeps running meanwhile: its requests (media players,
        // WebGL contexts, getUserMedia) are still answered. The screenshot
        // shows the frame of the settled load, as without the hold.
        let mut held = outcome.clone();
        settle_after_load_with(
            &renderer,
            NavigationId(1),
            &mut held,
            hold,
            hold,
            &mut services,
        );
    }
    // WebGL canvases: their surfaces live on the GPU, which the CPU
    // renderer below cannot sample; read them back while the renderer
    // (and with it its GL service and surfaces) still runs.
    let gl_images = outcome
        .frame
        .as_ref()
        .map(|f| crate::webgl::read_back(&f.list))
        .unwrap_or_default();
    // `RUSTOMIUM_TRACE`: collected while the renderers still run.
    crate::tracing::before_exit();
    for r in extra {
        let _ = r.shutdown();
    }
    let _ = renderer.shutdown();
    // Cached responses received so far reach the disk before the exit.
    net.flush_http_cache(Duration::from_secs(5));
    let Some(frame) = outcome.frame else {
        eprintln!("rustomium: no frame was rendered for {}", o.url);
        return ExitCode::FAILURE;
    };
    let image = match shell.as_mut() {
        None => {
            let height = if o.full_page {
                frame
                    .document_height
                    .clamp(viewport.height, MAX_FULL_PAGE_HEIGHT)
            } else {
                viewport.height
            };
            // At the offset the page scrolled to (clamped as the browser
            // does), drawn as the browser's compositor draws it there.
            let (sx, sy) = scrolled.get();
            let (sx, sy) = if o.full_page {
                (0.0, 0.0)
            } else {
                (
                    sx.clamp(0.0, (frame.document_width - viewport.width).max(0.0)),
                    sy.clamp(0.0, (frame.document_height - viewport.height).max(0.0)),
                )
            };
            let mut list = DisplayList::new();
            list.push_transform(rustomium_gfx::Affine::translate(-sx, -sy));
            list.push_scroll_offset(rustomium_gfx::Vec2::new(sx, sy));
            list.push_list(Arc::clone(&frame.list));
            list.pop();
            list.pop();
            let w = (viewport.width * o.scale).round() as u32;
            let h = (height * o.scale).round() as u32;
            CpuRenderer::new().render_with_videos(
                &list,
                w,
                h,
                o.scale,
                frame.background,
                &gl_images,
            )
        }
        Some(shell) => {
            let id = shell.tabs()[0].id;
            let title = if outcome.title.is_empty() {
                outcome.url.clone()
            } else {
                outcome.title.clone()
            };
            shell.set_tab_title(id, &title);
            shell.set_tab_url(id, &outcome.url);
            shell.set_page(
                id,
                Some(PageView {
                    list: frame.list.clone(),
                    document_size: Size::new(frame.document_width, frame.document_height),
                    background: frame.background,
                    scroll_regions: frame.scroll_regions.clone(),
                    scrollers: frame.scrollers.clone(),
                    scroll_seq: frame.scroll_seq,
                }),
            );
            render_shell_with_videos(
                shell,
                &ScreenshotOptions {
                    width: o.width,
                    height: o.height,
                    scale: o.scale,
                    theme,
                    custom_frame: o.custom_frame,
                },
                &gl_images,
            )
        }
    };
    if o.bench.json {
        let nav = unix_us(nav_start);
        let ms = |d: Option<Duration>| {
            d.map_or("null".into(), |d| format!("{:.3}", d.as_secs_f64() * 1e3))
        };
        let at =
            |d: Option<Duration>| d.map_or("null".into(), |d| (nav + d.as_micros()).to_string());
        println!(
            "{{\"bench\":1,\"nav_start_unix_us\":{nav},\"first_frame_ms\":{},\"load_ms\":{},\"first_frame_unix_us\":{},\"load_unix_us\":{},\"pixels_unix_us\":{},\"complete\":{},\"error_page\":{},\"width\":{},\"height\":{},\"settle_wait_ms\":{:.3},\"settle_quiet_ms\":{},\"settled\":{}}}",
            ms(outcome.first_frame),
            ms(outcome.load_time),
            at(outcome.first_frame),
            at(outcome.load_time),
            unix_us(SystemTime::now()),
            outcome.complete,
            outcome.error,
            image.width,
            image.height,
            settle.0.as_secs_f64() * 1e3,
            SETTLE_QUIET.as_millis(),
            settle.1
        );
    }
    match image.save_png(&o.output) {
        Ok(()) => {
            println!(
                "rustomium: wrote {}x{} screenshot of {} to {} in {} ms",
                image.width,
                image.height,
                if outcome.url.is_empty() {
                    &o.url
                } else {
                    &outcome.url
                },
                o.output,
                start.elapsed().as_millis()
            );
            if outcome.complete {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            }
        }
        Err(e) => {
            eprintln!("rustomium: cannot write {}: {e}", o.output);
            ExitCode::FAILURE
        }
    }
}
