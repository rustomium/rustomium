//! The browser ↔ media process ↔ renderer plumbing (M0) with media
//! processes on threads (`ThreadLauncher`, as in `--single-process`): player
//! brokering, keys as capabilities, rings, idle exit and lifetime.

use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rustomium_ipc::os::{LinkEnd, SharedMemory, Transferer};
use rustomium_ipc::{Endpoint, ProcessKind, ProcessLauncher, ThreadLauncher};
use rustomium_media::protocol::{CorsMode, MediaErrorCode, PlayerEvent, Preload};
use rustomium_media::ring::pcm::{PcmFormat, PcmRingWriter};
use rustomium_media::ring::video::{ColorInfo, FrameInfo, PixelFormat, VideoRingWriter};
use rustomium_media::{
    AudioConfig, AudioProvider, AudioService, FromMedia, HostConfig, LaunchMedia, MediaClient,
    MediaHost, MediaReply, MediaRequest, MediaToRenderer, PlayerKey, RendererPort, RendererToMedia,
    SinkChoice, ToMedia, media_process_main,
};
use rustomium_net::{NetClient, NetConfig, SiteLock};

const WAIT: Duration = Duration::from_secs(10);

fn audio() -> AudioProvider {
    static SERVICE: OnceLock<AudioService> = OnceLock::new();
    Arc::new(|| {
        SERVICE
            .get_or_init(|| {
                AudioService::start(AudioConfig {
                    sink: SinkChoice::Null,
                    ..AudioConfig::default()
                })
            })
            .clone()
    })
}

struct Renderer {
    replies: mpsc::Receiver<MediaReply>,
    violations: mpsc::Receiver<String>,
    client: MediaClient,
}

impl Renderer {
    fn reply(&mut self) -> MediaReply {
        let r = self.replies.recv_timeout(WAIT).expect("a reply");
        self.client.reply(&r);
        r
    }

    fn create(&mut self, host: &MediaHost) -> PlayerKey {
        let (request, msg) = self.client.create_player();
        host.handle(msg).expect("create");
        loop {
            match self.reply() {
                MediaReply::Connected { .. } => continue,
                MediaReply::PlayerCreated { request: r, key } if r == request => return key,
                other => panic!("unexpected reply {other:?}"),
            }
        }
    }
}

fn host_with(launch: LaunchMedia, idle_exit: Duration, group: u64) -> (MediaHost, Renderer) {
    let (reply_tx, replies) = mpsc::channel();
    let (violation_tx, violations) = mpsc::channel();
    let reply_tx = std::sync::Mutex::new(reply_tx);
    let violation_tx = std::sync::Mutex::new(violation_tx);
    let port = RendererPort {
        transferer: Transferer::local(),
        deliver: Box::new(move |r| {
            let _ = reply_tx.lock().unwrap().send(r);
        }),
        terminate: Box::new(move |reason| {
            let _ = violation_tx.lock().unwrap().send(reason);
        }),
    };
    let net = NetClient::launch_in_process(NetConfig::default()).expect("network service");
    let host = MediaHost::new(
        HostConfig {
            lock: SiteLock::Site("https://example.com".into()),
            group,
            idle_exit,
        },
        launch,
        Some(net),
        port,
        Some(audio()),
    );
    (
        host,
        Renderer {
            replies,
            violations,
            client: MediaClient::new(),
        },
    )
}

fn real_media() -> LaunchMedia {
    Arc::new(|| ThreadLauncher::default().launch(ProcessKind::Utility, media_process_main))
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed() < WAIT, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn players_are_brokered_and_keys_are_capabilities() {
    let (host, mut r) = host_with(real_media(), Duration::ZERO, 1);
    assert!(!host.is_running(), "the media process starts lazily");
    let key = r.create(&host);
    assert!(host.is_running());
    assert!(r.client.is_connected());
    assert!(r.client.has_player(key));
    assert!(host.owns(key));
    // A second player shares the process.
    let other = r.create(&host);
    assert_ne!(key, other);
    assert_eq!(host.launches(), 1);
    assert_eq!(host.players(), 2);

    // The renderer talks to its media process directly; something that
    // is not audio fails cleanly.
    assert!(r.client.send(RendererToMedia::Load {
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
        csp: None,
    }));
    loop {
        match r.client.recv_timeout(WAIT) {
            Some(MediaToRenderer {
                key: k,
                load: 1,
                event: PlayerEvent::Error { code, .. },
            }) => {
                assert_eq!(k, key);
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

    // Destroying a key the browser did not create for this renderer is a
    // violation (the browser terminates the renderer).
    assert!(
        host.handle(MediaRequest::DestroyPlayer {
            key: PlayerKey(key.0 + 1_000_000)
        })
        .is_err()
    );
    let msg = r.client.destroy_player(other);
    host.handle(msg).expect("destroy own player");
    assert!(!host.owns(other));
    assert!(
        host.handle(MediaRequest::DestroyPlayer { key: other })
            .is_err(),
        "a destroyed key is no longer valid"
    );

    // A command for a key the renderer does not own, sent straight to the
    // media process: the media process reports the renderer. (A key never
    // granted: the destroy of `other` travels browser → media on another
    // link, so a `Play { key: other }` could still overtake it.)
    assert!(r.client.send(RendererToMedia::Play {
        key: PlayerKey(other.0 + 1_000_000)
    }));
    let reason = r.violations.recv_timeout(WAIT).expect("violation");
    assert!(reason.contains("unknown player key"), "{reason}");
    host.shutdown();
    assert!(!host.is_running());
}

/// The renderer's link and the browser's are not ordered with each other:
/// commands that come in before their player, or after its end, are no
/// violation (they ended pages that opened many videos under load).
#[test]
fn commands_may_overtake_the_browsers_messages() {
    let mut child = ThreadLauncher::default()
        .launch::<ToMedia, FromMedia>(ProcessKind::Utility, media_process_main)
        .expect("media process");
    let control = child.endpoint.sender.clone();
    let recv = |child: &mut rustomium_ipc::ChildProcess<ToMedia, FromMedia>| {
        child
            .endpoint
            .receiver
            .recv_timeout(WAIT)
            .expect("link")
            .expect("message")
    };
    let (media_end, renderer_end) = rustomium_ipc::os::local_link();
    let link = Transferer::local().link(media_end).unwrap();
    control
        .send(ToMedia::Init {
            lock: SiteLock::Site("https://example.com".into()),
            net: None,
            idle_exit_ms: 0,
        })
        .unwrap();
    control.send(ToMedia::Renderer { link }).unwrap();
    let renderer: Endpoint<RendererToMedia, MediaToRenderer> =
        renderer_end.into_endpoint().unwrap();
    let pause = |k: u64| {
        let key = PlayerKey(k);
        renderer
            .sender
            .send(RendererToMedia::Pause { key })
            .unwrap();
    };
    assert_eq!(recv(&mut child), FromMedia::Ready);
    // Two players are named before they are known, the second one also
    // before the answer to the first question.
    pause(1);
    assert_eq!(recv(&mut child), FromMedia::Fence);
    pause(2);
    std::thread::sleep(Duration::from_millis(100));
    control
        .send(ToMedia::CreatePlayer { key: PlayerKey(1) })
        .unwrap();
    control.send(ToMedia::Fence).unwrap();
    assert_eq!(recv(&mut child), FromMedia::Fence);
    control
        .send(ToMedia::CreatePlayer { key: PlayerKey(2) })
        .unwrap();
    control.send(ToMedia::Fence).unwrap();
    // A destroyed player's last commands do nothing.
    control
        .send(ToMedia::DestroyPlayer { key: PlayerKey(1) })
        .unwrap();
    control.send(ToMedia::ProbeDecoders).unwrap();
    assert!(matches!(recv(&mut child), FromMedia::Decoders(_)));
    pause(1);
    pause(2);
    // One that was never created still is a violation.
    pause(3);
    assert_eq!(recv(&mut child), FromMedia::Fence);
    control.send(ToMedia::Fence).unwrap();
    match recv(&mut child) {
        FromMedia::RendererViolation(r) => assert!(r.contains("unknown player key 3"), "{r}"),
        other => panic!("{other:?}"),
    }
}

/// Players that went with a crashed media process may still be named until
/// the renderer hears of it.
#[test]
fn players_of_a_dead_media_process_can_be_destroyed() {
    let (host, mut r) = host_with(real_media(), Duration::ZERO, 3);
    let (key, other) = (r.create(&host), r.create(&host));
    r.client.disconnect();
    assert_eq!(r.reply(), MediaReply::ProcessGone { crashed: false });
    assert!(host.handle(MediaRequest::CaptureAudio { key }).is_ok());
    assert!(host.handle(MediaRequest::DestroyPlayer { key }).is_ok());
    assert!(host.handle(MediaRequest::DestroyPlayer { key }).is_err());
    let msg = r.client.destroy_player(other);
    assert!(host.handle(msg).is_ok());
}

#[test]
fn the_media_process_exits_with_its_renderer_link_and_when_idle() {
    let (host, mut r) = host_with(real_media(), Duration::from_millis(300), 2);
    let key = r.create(&host);
    // The renderer goes away: the media process ends normally.
    r.client.disconnect();
    assert_eq!(r.reply(), MediaReply::ProcessGone { crashed: false });
    assert!(!host.is_running());
    assert!(!host.owns(key));
    // The next player starts a new process with a new link.
    let key = r.create(&host);
    assert_eq!(host.launches(), 2);
    let msg = r.client.destroy_player(key);
    host.handle(msg).expect("destroy");
    // No players for the idle time: the process exits on its own.
    assert_eq!(r.reply(), MediaReply::ProcessGone { crashed: false });
    assert!(!host.is_running());
}

/// A stand-in media process that asks for rings and fills them, or names
/// a key it was never given.
fn fake_media(ep: Endpoint<FromMedia, ToMedia>) {
    let mut link = None;
    while let Ok(msg) = ep.receiver.recv() {
        match msg {
            ToMedia::Init { .. } => {
                let _ = ep.sender.send(FromMedia::Ready);
            }
            ToMedia::Renderer { link: token } => {
                link = LinkEnd::claim(token).ok();
            }
            ToMedia::CreatePlayer { key } if key.0 % 2 == 0 => {
                // A hostile process: a key that is not its own.
                let _ = ep.sender.send(FromMedia::NeedAudioRing {
                    key: PlayerKey(key.0 + 1_000_001),
                    format: PcmFormat {
                        sample_rate: 48_000,
                        channels: 2,
                    },
                });
            }
            ToMedia::CreatePlayer { key } => {
                let _ = ep.sender.send(FromMedia::NeedAudioRing {
                    key,
                    format: PcmFormat {
                        sample_rate: 44_100,
                        channels: 1,
                    },
                });
                let _ = ep.sender.send(FromMedia::NeedVideoRing {
                    key,
                    width: 64,
                    height: 36,
                    format: PixelFormat::I420,
                });
            }
            ToMedia::AudioRing { ring, .. } => {
                let shm = SharedMemory::claim(ring).expect("ring");
                let mut w = PcmRingWriter::open(shm).expect("pcm ring");
                w.write(&vec![0.4; 20_000]);
            }
            ToMedia::VideoRing { ring, .. } => {
                let shm = SharedMemory::claim(ring).expect("ring");
                let mut w = VideoRingWriter::open(shm).expect("video ring");
                let info = FrameInfo::packed(
                    1,
                    0,
                    40_000,
                    (64, 36),
                    PixelFormat::I420,
                    ColorInfo::default(),
                )
                .unwrap();
                w.push(&info, &vec![128; info.data_len as usize])
                    .expect("frame");
            }
            ToMedia::Shutdown => break,
            _ => {}
        }
    }
    drop(link);
}

fn fake() -> LaunchMedia {
    Arc::new(|| ThreadLauncher::default().launch(ProcessKind::Utility, fake_media))
}

#[test]
fn rings_reach_the_audio_service_and_the_frame_store() {
    let (host, mut r) = host_with(fake(), Duration::ZERO, 77);
    // Odd keys get rings from the fake process; an even one makes it
    // misbehave (and be dropped), so try again.
    let key = loop {
        let key = r.create(&host);
        if key.0 % 2 == 1 {
            break key;
        }
        while !matches!(r.reply(), MediaReply::ProcessGone { .. }) {}
    };
    let service = audio()();
    wait_until("the stream is audible", || service.group_peak(77) > 0.3);
    service.set_group_muted(77, true);
    wait_until("a frame arrives", || {
        host.newest_frame(key).is_some_and(|f| {
            f.info.width == 64 && f.plane(1).is_some_and(|p| p.iter().all(|&v| v == 128))
        })
    });
    host.shutdown();
    service.remove_group(77);
}

#[test]
fn a_media_process_naming_foreign_keys_is_dropped() {
    let (host, mut r) = host_with(fake(), Duration::ZERO, 3);
    // Find an even key: the fake process answers it with a foreign key.
    loop {
        let (request, msg) = r.client.create_player();
        host.handle(msg).expect("create");
        let key = loop {
            match r.reply() {
                MediaReply::PlayerCreated { request: q, key } if q == request => break Some(key),
                MediaReply::ProcessGone { .. } => break None,
                _ => {}
            }
        };
        if key.is_some_and(|k| k.0 % 2 == 0) {
            break;
        }
    }
    match r.reply() {
        MediaReply::ProcessGone { crashed } => {
            assert!(crashed, "a terminated media process is reported as crashed");
        }
        other => panic!("unexpected reply {other:?}"),
    }
    assert!(!host.is_running());
    assert_eq!(host.players(), 0);
}

#[test]
fn decoders_are_probed_in_the_media_process() {
    let (host, mut r) = host_with(real_media(), Duration::ZERO, 4);
    r.create(&host);
    let list = host.probe_decoders(WAIT).expect("an answer");
    eprintln!("OS decoders in the media process: {list:?}");
    host.shutdown();
}
