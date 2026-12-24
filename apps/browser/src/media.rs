//! The media broker (docs/design-media.md, D-24): one [`MediaHost`] per
//! renderer that asked for a player, the browser's audio service, and the
//! tab audio indicator and mute (UI-002).
//!
//! A renderer's media process starts lazily, on its first player request,
//! with the renderer's site lock and sandbox; it ends with the renderer
//! ([`renderer_gone`]) or after [`IDLE_EXIT`] without players. Player keys
//! are capabilities of one renderer: a renderer naming another key is
//! terminated, like one breaking its site lock in `broadcast.rs`.
//!
//! The tab strip shows a speaker on tabs whose audio is audible (the audio
//! service's per-tab peak, with a short hold so pauses between sounds do
//! not flicker) and a crossed speaker on muted tabs; clicking it mutes or
//! unmutes the tab's group in the audio service.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use rustomium_ui::TabAudio;

use rustomium_media::protocol::MediaReply;
use rustomium_media::ring::video::VideoFrame;
use rustomium_media::{
    AudioConfig, AudioService, HostConfig, MediaHost, MediaRequest, PlayerKey, RendererPort,
};
use rustomium_net::NetClient;
use rustomium_renderer::{RendererHandle, ToRenderer};

/// A media process exits after this long without players.
pub(crate) const IDLE_EXIT: Duration = Duration::from_secs(30);

static HOSTS: Mutex<Option<HashMap<u64, MediaHost>>> = Mutex::new(None);

static AUDIO: OnceLock<AudioService> = OnceLock::new();

/// The browser's audio service, started on first use (with the null sink
/// when `RUSTOMIUM_AUDIO_SINK=null` or no device opens).
pub(crate) fn audio() -> AudioService {
    AUDIO
        .get_or_init(|| {
            let mut config = AudioConfig::from_env();
            if SILENT.load(std::sync::atomic::Ordering::Relaxed)
                && config.sink == rustomium_media::SinkChoice::Auto
            {
                config.sink = rustomium_media::SinkChoice::Null;
            }
            let a = AudioService::start(config);
            eprintln!(
                "rustomium: audio output: {} sink, {} Hz, {} channels",
                a.sink_name(),
                a.output_format().sample_rate,
                a.output_format().channels
            );
            a
        })
        .clone()
}

/// Makes the audio service, when it starts, use the null sink unless
/// `RUSTOMIUM_AUDIO_SINK` asks for the device (screenshots play silently).
pub(crate) fn use_silent_audio() {
    SILENT.store(true, std::sync::atomic::Ordering::Relaxed);
}

static SILENT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The audio service if something started it.
pub(crate) fn audio_if_started() -> Option<AudioService> {
    AUDIO.get().cloned()
}

/// A tab's audio stays "audible" this long after its last sound.
const AUDIBLE_HOLD: Duration = Duration::from_millis(1500);
/// Peak level above which a tab counts as audible (about -60 dBFS).
const AUDIBLE_PEAK: f32 = 0.001;

#[derive(Default)]
struct Indicators {
    muted: HashSet<u64>,
    last_audible: HashMap<u64, Instant>,
}

static INDICATORS: Mutex<Option<Indicators>> = Mutex::new(None);

fn with_indicators<R>(f: impl FnOnce(&mut Indicators) -> R) -> R {
    let mut g = INDICATORS.lock().unwrap_or_else(PoisonError::into_inner);
    f(g.get_or_insert_with(Indicators::default))
}

/// Mutes or unmutes tab `tab` (its speaker was clicked); returns its new
/// indicator.
pub(crate) fn toggle_mute(tab: u64) -> TabAudio {
    let muted = with_indicators(|i| {
        if i.muted.remove(&tab) {
            false
        } else {
            i.muted.insert(tab);
            true
        }
    });
    audio().set_group_muted(tab, muted);
    tab_audio(tab)
}

/// Whether the user muted tab `tab`.
pub(crate) fn tab_muted(tab: u64) -> bool {
    with_indicators(|i| i.muted.contains(&tab))
}

/// Tab `tab`'s indicator now.
pub(crate) fn tab_audio(tab: u64) -> TabAudio {
    let peak = audio_if_started().map_or(0.0, |a| a.group_peak(tab));
    with_indicators(|i| {
        let now = Instant::now();
        if peak > AUDIBLE_PEAK {
            i.last_audible.insert(tab, now);
        }
        if i.muted.contains(&tab) {
            TabAudio::Muted
        } else if i
            .last_audible
            .get(&tab)
            .is_some_and(|t| now.duration_since(*t) < AUDIBLE_HOLD)
        {
            TabAudio::Audible
        } else {
            i.last_audible.remove(&tab);
            TabAudio::None
        }
    })
}

/// Whether the indicators need another look soon (some tab is audible or
/// the audio service is mixing).
pub(crate) fn indicators_active() -> bool {
    let mixing = audio_if_started().is_some_and(|a| {
        let s = a.stats();
        s.streams > 0 && !s.idle
    });
    mixing || with_indicators(|i| !i.last_audible.is_empty())
}

/// Tab `tab` closed: forget its mute state.
pub(crate) fn tab_closed(tab: u64) {
    let was_muted = with_indicators(|i| {
        i.last_audible.remove(&tab);
        i.muted.remove(&tab)
    });
    if let Some(a) = audio_if_started() {
        if was_muted {
            a.set_group_muted(tab, false);
        }
        a.remove_group(tab);
    }
}

fn with_hosts<R>(f: impl FnOnce(&mut HashMap<u64, MediaHost>) -> R) -> R {
    let mut guard = HOSTS.lock().unwrap_or_else(PoisonError::into_inner);
    f(guard.get_or_insert_with(HashMap::new))
}

/// The media host of `renderer` (made on first use).
fn host_for<'a>(
    hosts: &'a mut HashMap<u64, MediaHost>,
    renderer: &RendererHandle,
    net: &NetClient,
    tab: u64,
    lock: rustomium_net::SiteLock,
) -> &'a mut MediaHost {
    match hosts.entry(renderer.id()) {
        Entry::Occupied(e) => e.into_mut(),
        Entry::Vacant(v) => {
            let sender = Mutex::new(renderer.sender());
            let terminator = renderer.terminator();
            let id = renderer.id();
            let players = renderer.video_players();
            let port = RendererPort {
                transferer: renderer.transferer().clone(),
                deliver: Box::new(move |reply| {
                    // The compositor learns about players before the
                    // renderer can name them in a display list.
                    match &reply {
                        MediaReply::PlayerCreated { key, .. } => {
                            crate::video::player_created(id, key.0);
                            players.allow(key.0);
                        }
                        MediaReply::ProcessGone { .. } => crate::video::media_gone(id),
                        _ => {}
                    }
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
    }
}

/// Makes sure `renderer` (of tab `tab`) has a media host, for capture
/// sources (WebRTC v3); `false` for a renderer without a site lock.
pub(crate) fn ensure_host(renderer: &RendererHandle, net: &NetClient, tab: u64) -> bool {
    let Some(lock) = renderer.site_lock().cloned() else {
        return false;
    };
    with_hosts(|hosts| {
        host_for(hosts, renderer, net, tab, lock);
    });
    true
}

/// Hands a capture source to renderer `renderer`'s media process.
pub(crate) fn add_capture_source(
    renderer: u64,
    source: u64,
    ring: rustomium_ipc::os::SharedMemory,
    layout: rustomium_media::capture::SourceRing,
) -> Result<(), String> {
    with_hosts(|hosts| {
        hosts
            .get(&renderer)
            .ok_or_else(|| "the renderer has no media host".to_owned())?
            .add_capture_source(source, ring, layout)
    })
}

/// A capture source of renderer `renderer` ended.
pub(crate) fn remove_capture_source(renderer: u64, source: u64) {
    with_hosts(|hosts| {
        if let Some(h) = hosts.get(&renderer) {
            h.remove_capture_source(source);
        }
    });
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
        match request {
            MediaRequest::CreatePlayer { request } => {
                renderer.send(ToRenderer::Media(MediaReply::PlayerRefused { request }));
                return Ok(());
            }
            MediaRequest::CreateAudioOutput { request, .. } => {
                renderer.send(ToRenderer::Media(MediaReply::AudioOutputRefused {
                    request,
                }));
                return Ok(());
            }
            MediaRequest::DestroyAudioOutput { .. } | MediaRequest::CaptureAudio { .. } => {
                return Ok(());
            }
            MediaRequest::DestroyPlayer { .. } => {}
        }
        return Err("media request from a renderer without media".into());
    };
    with_hosts(|hosts| {
        let host = host_for(hosts, renderer, net, tab, lock);
        let destroyed = match &request {
            MediaRequest::DestroyPlayer { key } => Some(key.0),
            MediaRequest::CreatePlayer { .. }
            | MediaRequest::CreateAudioOutput { .. }
            | MediaRequest::DestroyAudioOutput { .. }
            | MediaRequest::CaptureAudio { .. } => None,
        };
        host.handle(request).map_err(|e| e.reason().to_owned())?;
        if let Some(key) = destroyed {
            crate::video::player_destroyed(key);
        }
        Ok(())
    })
}

/// The newest frame in the ring of player `key` of renderer `renderer`
/// not returned before (see `video.rs`).
pub(crate) fn newest_frame(renderer: u64, key: u64) -> Option<VideoFrame> {
    with_hosts(|hosts| hosts.get(&renderer)?.newest_frame(PlayerKey(key)))
}

/// The running media processes: (renderer id, OS process id (`None`: a
/// thread), network connection).
pub(crate) fn media_processes() -> Vec<(u64, Option<u32>, Option<rustomium_net::ConnectionId>)> {
    with_hosts(|hosts| {
        hosts
            .iter()
            .filter(|(_, h)| h.is_running())
            .map(|(&id, h)| (id, h.media_pid(), h.media_net_connection()))
            .collect()
    })
}

/// Ends the media process with OS process id `pid` (the task manager's
/// "End process"); its renderer is told it crashed. Returns whether one
/// was found.
pub(crate) fn terminate_media(pid: u32) -> bool {
    with_hosts(|hosts| {
        hosts
            .values()
            .find(|h| h.media_pid() == Some(pid))
            .is_some_and(MediaHost::terminate_media)
    })
}

/// The renderer `id` is gone: its media process ends too.
pub(crate) fn renderer_gone(id: u64) {
    crate::capture::renderer_gone(id);
    crate::video::renderer_gone(id);
    let host = with_hosts(|hosts| hosts.remove(&id));
    if let Some(host) = host {
        host.shutdown();
    }
}
