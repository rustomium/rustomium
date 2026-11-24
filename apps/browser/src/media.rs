//! The media broker (docs/design-media.md, D-24, milestone M0): one
//! [`MediaHost`] per renderer that asked for a player, and the browser's
//! audio service.
//!
//! A renderer's media process starts lazily, on its first player request,
//! with the renderer's site lock and sandbox; it ends with the renderer
//! ([`renderer_gone`]) or after [`IDLE_EXIT`] without players. Player keys
//! are capabilities of one renderer: a renderer naming another key is
//! terminated, like one breaking its site lock in `broadcast.rs`.
//!
//! Nothing uses this before milestone M1: pages still see no media
//! support (`compat.js`), so renderers send no requests yet.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use rustomium_media::protocol::MediaReply;
use rustomium_media::{
    AudioConfig, AudioService, HostConfig, MediaHost, MediaRequest, RendererPort,
};
use rustomium_net::NetClient;
use rustomium_renderer::{RendererHandle, ToRenderer};

/// A media process exits after this long without players.
pub(crate) const IDLE_EXIT: Duration = Duration::from_secs(30);

static HOSTS: Mutex<Option<HashMap<u64, MediaHost>>> = Mutex::new(None);

/// The browser's audio service, started on first use (with the null sink
/// when `RUSTOMIUM_AUDIO_SINK=null` or no device opens).
pub(crate) fn audio() -> AudioService {
    static AUDIO: OnceLock<AudioService> = OnceLock::new();
    AUDIO
        .get_or_init(|| AudioService::start(AudioConfig::from_env()))
        .clone()
}

fn with_hosts<R>(f: impl FnOnce(&mut HashMap<u64, MediaHost>) -> R) -> R {
    let mut guard = HOSTS.lock().unwrap_or_else(PoisonError::into_inner);
    f(guard.get_or_insert_with(HashMap::new))
}

/// A media request from `renderer`, the renderer of tab `tab`. An error
/// is a violation: the caller terminates the renderer.
pub(crate) fn from_renderer(
    renderer: &RendererHandle,
    net: &NetClient,
    tab: u64,
    request: MediaRequest,
) -> Result<(), String> {
    let Some(lock) = renderer.site_lock().cloned() else {
        // Only tab renderers (always site-locked) get media.
        if let MediaRequest::CreatePlayer { request } = request {
            renderer.send(ToRenderer::Media(MediaReply::PlayerRefused { request }));
            return Ok(());
        }
        return Err("media request from a renderer without media".into());
    };
    with_hosts(|hosts| {
        let host = match hosts.entry(renderer.id()) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(v) => {
                let sender = Mutex::new(renderer.sender());
                let terminator = renderer.terminator();
                let port = RendererPort {
                    transferer: renderer.transferer().clone(),
                    deliver: Box::new(move |reply| {
                        let _ = sender
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .send(ToRenderer::Media(reply));
                    }),
                    terminate: Box::new(move |reason| {
                        eprintln!("rustomium: terminating a renderer: {reason}");
                        terminator.terminate();
                    }),
                };
                v.insert(MediaHost::new(
                    HostConfig {
                        lock,
                        group: tab,
                        idle_exit: IDLE_EXIT,
                    },
                    Arc::new(crate::process::launch_media),
                    Some(net.clone()),
                    port,
                    Some(Arc::new(audio)),
                ))
            }
        };
        host.handle(request).map_err(|e| e.reason().to_owned())
    })
}

/// The renderer `id` is gone: its media process ends too.
pub(crate) fn renderer_gone(id: u64) {
    let host = with_hosts(|hosts| hosts.remove(&id));
    if let Some(host) = host {
        host.shutdown();
    }
}
