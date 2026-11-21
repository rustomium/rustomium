//! Loading a page synchronously, for headless screenshots and tests.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::protocol::{FromRenderer, LoadState, NavigationId, ToRenderer, Viewport};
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
}

/// Loads `url` in `renderer` with `viewport` and waits until it completes
/// or `timeout` passes. Uses navigation id `id`.
pub fn load_blocking(
    renderer: &RendererHandle,
    id: NavigationId,
    url: &str,
    viewport: Viewport,
    timeout: Duration,
) -> LoadOutcome {
    let start = Instant::now();
    let deadline = start + timeout;
    let mut out = LoadOutcome::default();
    if !renderer.send(ToRenderer::Resize(viewport))
        || !renderer.send(ToRenderer::Navigate {
            id,
            url: url.to_owned(),
        })
    {
        return out;
    }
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
            } if nav == id => {
                out.url = url;
                out.error = error;
            }
            FromRenderer::Title(t) => out.title = t,
            FromRenderer::FrameReady { .. } => {
                if let Some(f) = renderer.frames().take()
                    && f.navigation == id
                {
                    out.first_frame.get_or_insert(start.elapsed());
                    out.frame = Some(f);
                }
            }
            FromRenderer::LoadState {
                id: nav,
                state: LoadState::Complete,
            } if nav == id => {
                out.complete = true;
                out.load_time = Some(start.elapsed());
                break;
            }
            _ => {}
        }
    }
    if let Some(f) = renderer.frames().take()
        && f.navigation == id
    {
        out.frame = Some(f);
    }
    out
}
