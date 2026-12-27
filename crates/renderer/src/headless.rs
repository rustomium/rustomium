//! Loading a page synchronously, for headless screenshots and tests.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::protocol::{
    FromRenderer, LoadState, NavigationId, PageReply, PageRequest, PostBody, ToRenderer, Viewport,
};
use crate::{Frame, RendererHandle};

/// What [`load_blocking`] observed.
#[derive(Debug, Clone, Default)]
pub struct LoadOutcome {
    /// The last frame, if any was produced.
    pub frame: Option<Arc<Frame>>,
    /// The committed URL.
    pub url: String,
    /// The document title.
    pub title: String,
    /// Whether loading completed before the timeout.
    pub complete: bool,
    /// Whether an internal error page was committed.
    pub error: bool,
    /// Time from the request to the first frame.
    pub first_frame: Option<Duration>,
    /// Time from the request to completion.
    pub load_time: Option<Duration>,
    /// The navigation shown: the requested one, or the last same-site
    /// navigation the page started (form submissions, `location` changes)
    /// and that was followed. `None` until something was requested.
    pub navigation: Option<NavigationId>,
    /// How many page-initiated navigations were followed.
    pub followed: u32,
}

/// Most page-initiated navigations followed per load (redirect loops).
const MAX_FOLLOWED: u32 = 10;

/// Follows a navigation the page asked for (including `location.reload()`),
/// like a browser tab would: only
/// `http(s)` URLs of the same site as `start` (the renderer is site-locked;
/// a cross-site navigation would need another renderer process). Returns
/// whether it was followed (`outcome.navigation` is then the new id).
fn follow(
    renderer: &RendererHandle,
    start: &str,
    url: &str,
    post: Option<PostBody>,
    outcome: &mut LoadOutcome,
) -> bool {
    let site = |u: &str| {
        rustomium_url::Url::parse(u)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .and_then(|u| u.origin().site())
    };
    let same_site = site(url).is_some() && site(url) == site(start);
    if !same_site || outcome.followed >= MAX_FOLLOWED {
        return false;
    }
    let id = NavigationId(outcome.navigation.map_or(1, |n| n.0) + 1);
    let msg = match post {
        Some(PostBody { body, content_type }) => ToRenderer::NavigatePost {
            id,
            url: url.to_owned(),
            body,
            content_type,
        },
        None => ToRenderer::Navigate {
            id,
            url: url.to_owned(),
        },
    };
    if !renderer.send(msg) {
        return false;
    }
    outcome.followed += 1;
    outcome.navigation = Some(id);
    outcome.complete = false;
    true
}

/// The services of the browser a headless load stands in for: called
/// with every message [`load_blocking_with`] and [`settle_after_load_with`]
/// do not handle themselves (media players, WebGL, …).
pub type Services<'a> = &'a mut dyn FnMut(&RendererHandle, FromRenderer);

/// The answer of a browser without UI to page request `request`: no
/// files, permissions denied, no capture, no devices (`None`: nothing to
/// answer). Answering at once keeps promises such as `getUserMedia()`'s
/// from waiting forever.
pub fn refuse_page_request(request: &PageRequest) -> Option<PageReply> {
    use rustomium_media::capture::request::CaptureError;
    Some(match request {
        PageRequest::ChooseFiles { .. } => PageReply::Files(Vec::new()),
        PageRequest::Permission { .. } => PageReply::Permission("denied".into()),
        PageRequest::Fullscreen { .. } => PageReply::Fullscreen(false),
        PageRequest::EyeDropper => PageReply::EyeDropper(None),
        PageRequest::PictureInPicture(_) => {
            PageReply::PictureInPicture(rustomium_bindings::pip::PipEvent::Refused)
        }
        PageRequest::PointerLock { .. } => PageReply::PointerLock(false),
        PageRequest::Print | PageRequest::Notification { .. } => PageReply::Done,
        PageRequest::KeyboardLayout => {
            PageReply::KeyboardLayout(crate::system_info::keyboard_layout())
        }
        PageRequest::Battery => PageReply::Battery(crate::system_info::battery()),
        PageRequest::Share { .. } => PageReply::Shared(false),
        PageRequest::PickEntries(_) => PageReply::Entries(Err((
            "AbortError".into(),
            "The user aborted a request.".into(),
        ))),
        PageRequest::FsWrite { .. } => PageReply::Permission("denied".into()),
        PageRequest::WebAuthn { op, .. } => PageReply::no_authenticator(op),
        PageRequest::Media { .. } => PageReply::Media(Err(CaptureError::denied())),
        PageRequest::Devices { .. } => PageReply::Devices(Vec::new()),
        PageRequest::StopCapture { .. }
        | PageRequest::MediaSession(_)
        | PageRequest::WakeLock { .. }
        | PageRequest::Gamepads { .. }
        | PageRequest::Geolocation { .. }
        | PageRequest::PictureInPictureState(_)
        | PageRequest::Speech(_)
        | PageRequest::EyeDropperStop
        | PageRequest::IdleWatch { .. }
        | PageRequest::IdleStop { .. }
        | PageRequest::GamepadEffect(_)
        | PageRequest::WebAuthnCancel => return None,
    })
}

/// The services of a bare headless load: none. Media players, audio
/// outputs and the GL link are refused at once, so pages see unsupported
/// media (`MEDIA_ERR_SRC_NOT_SUPPORTED`) and `null` WebGL contexts instead
/// of waiting for an answer that never comes; page requests get
/// [`refuse_page_request`]'s answers.
pub fn refuse_services(renderer: &RendererHandle, msg: FromRenderer) {
    use rustomium_media::{MediaReply, MediaRequest};
    match msg {
        FromRenderer::PageRequest { id, request, .. } if id != 0 => {
            if let Some(reply) = refuse_page_request(&request) {
                renderer.send(ToRenderer::PageReply { id, reply });
            }
        }
        FromRenderer::Media(MediaRequest::CreatePlayer { request }) => {
            renderer.send(ToRenderer::Media(MediaReply::PlayerRefused { request }));
        }
        FromRenderer::Media(MediaRequest::CreateAudioOutput { request, .. }) => {
            renderer.send(ToRenderer::Media(MediaReply::AudioOutputRefused {
                request,
            }));
        }
        FromRenderer::WebGlConnect => {
            renderer.send(ToRenderer::WebGlLink(None));
        }
        _ => {}
    }
}

/// Loads `url` in `renderer` with `viewport` and waits until it completes
/// or `timeout` passes. Uses navigation id `id`. Services are refused
/// ([`refuse_services`]).
pub fn load_blocking(
    renderer: &RendererHandle,
    id: NavigationId,
    url: &str,
    viewport: Viewport,
    timeout: Duration,
) -> LoadOutcome {
    load_blocking_with(renderer, id, url, viewport, timeout, &mut refuse_services)
}

/// [`load_blocking`] with the embedder's `services`.
pub fn load_blocking_with(
    renderer: &RendererHandle,
    id: NavigationId,
    url: &str,
    viewport: Viewport,
    timeout: Duration,
    services: Services<'_>,
) -> LoadOutcome {
    let start = Instant::now();
    let deadline = start + timeout;
    let mut out = LoadOutcome {
        navigation: Some(id),
        ..LoadOutcome::default()
    };
    if !renderer.send(ToRenderer::Resize(viewport))
        || !renderer.send(ToRenderer::Navigate {
            id,
            url: url.to_owned(),
        })
    {
        return out;
    }
    let current = |out: &LoadOutcome| out.navigation.unwrap_or(id);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let msg = match renderer.recv_timeout(left) {
            Ok(Some(m)) => m,
            Ok(None) | Err(_) => break,
        };
        match msg {
            FromRenderer::Committed {
                id: nav,
                url,
                error,
                ..
            } if nav == current(&out) => {
                out.url = url;
                out.error = error;
            }
            FromRenderer::Title(t) => out.title = t,
            FromRenderer::FrameReady { .. } => {
                if let Some(f) = renderer.frames().take()
                    && f.navigation == current(&out)
                {
                    out.first_frame.get_or_insert(start.elapsed());
                    out.frame = Some(f);
                }
            }
            FromRenderer::Navigate { url: to, .. } => {
                let from = if out.url.is_empty() { url } else { &out.url };
                let from = from.to_owned();
                follow(renderer, &from, &to, None, &mut out);
            }
            FromRenderer::Submit {
                url: to,
                submission,
                new_tab: false,
                ..
            } => {
                let from = if out.url.is_empty() { url } else { &out.url };
                let from = from.to_owned();
                follow(renderer, &from, &to, submission.post, &mut out);
            }
            FromRenderer::Reload => {
                let from = if out.url.is_empty() { url } else { &out.url };
                let from = from.to_owned();
                follow(renderer, &from, &from, None, &mut out);
            }
            FromRenderer::LoadState {
                id: nav,
                state: LoadState::Settled,
            } if nav == current(&out) => {
                out.complete = true;
                out.load_time = Some(start.elapsed());
                break;
            }
            other => services(renderer, other),
        }
    }
    if let Some(f) = renderer.frames().take()
        && f.navigation == current(&out)
    {
        out.frame = Some(f);
    }
    out
}

/// After [`load_blocking`] completed, keeps taking frames until the page
/// has produced none for `quiet` (or `max` has passed): work that pages
/// start after the `load` event, such as `fetch()` requests whose results
/// React renders a moment later, is then in the frame. Frames that only
/// advance animations repeating forever do not count. Updates
/// `outcome.frame` and returns how long it waited.
pub fn settle_after_load(
    renderer: &RendererHandle,
    id: NavigationId,
    outcome: &mut LoadOutcome,
    quiet: Duration,
    max: Duration,
) -> Duration {
    settle_after_load_with(renderer, id, outcome, quiet, max, &mut refuse_services)
}

/// [`settle_after_load`] with the embedder's `services`.
pub fn settle_after_load_with(
    renderer: &RendererHandle,
    id: NavigationId,
    outcome: &mut LoadOutcome,
    quiet: Duration,
    max: Duration,
    services: Services<'_>,
) -> Duration {
    let start = Instant::now();
    let deadline = start + max;
    let mut quiet_until = start + quiet;
    let current = |o: &LoadOutcome| o.navigation.unwrap_or(id);
    loop {
        let now = Instant::now();
        let until = quiet_until.min(deadline);
        if now >= until {
            break;
        }
        match renderer.recv_timeout(until - now) {
            Ok(Some(FromRenderer::FrameReady {
                endless_animation, ..
            })) => {
                if let Some(f) = renderer.frames().take()
                    && f.navigation == current(outcome)
                {
                    outcome.frame = Some(f);
                }
                // Animations that never end (a pulsating dot, a spinner)
                // would hold the screenshot until `max`: their frames do
                // not count as activity.
                if !endless_animation {
                    quiet_until = Instant::now() + quiet;
                }
            }
            Ok(Some(FromRenderer::Title(t))) => outcome.title = t,
            Ok(Some(FromRenderer::Committed {
                id: nav,
                url,
                error,
                ..
            })) if nav == current(outcome) => {
                outcome.url = url;
                outcome.error = error;
            }
            Ok(Some(FromRenderer::Navigate { url, .. })) => {
                let from = outcome.url.clone();
                if follow(renderer, &from, &url, None, outcome) {
                    quiet_until = Instant::now() + quiet;
                }
            }
            Ok(Some(FromRenderer::Submit {
                url,
                submission,
                new_tab: false,
                ..
            })) => {
                let from = outcome.url.clone();
                if follow(renderer, &from, &url, submission.post, outcome) {
                    quiet_until = Instant::now() + quiet;
                }
            }
            Ok(Some(FromRenderer::Reload)) => {
                let from = outcome.url.clone();
                if follow(renderer, &from, &from, None, outcome) {
                    quiet_until = Instant::now() + quiet;
                }
            }
            Ok(Some(FromRenderer::LoadState {
                id: nav,
                state: LoadState::Settled,
            })) if nav == current(outcome) => outcome.complete = true,
            Ok(Some(other)) => services(renderer, other),
            Ok(None) => {}
            Err(_) => break,
        }
    }
    if let Some(f) = renderer.frames().take()
        && f.navigation == current(outcome)
    {
        outcome.frame = Some(f);
    }
    start.elapsed()
}
