//! Players end to end (milestone M1): a local HTTP server with Range
//! support, the media process on a thread, the audio service with the
//! null sink. Covers progressive download, decoding into the PCM ring,
//! the audio clock, pause, seek, loop, rate, the end and errors; `<video>`
//! playback in [`video`] (feature `native`).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use rustomium_ipc::os::Transferer;
use rustomium_ipc::{ProcessKind, ProcessLauncher, ThreadLauncher};
use rustomium_media::protocol::{
    CorsMode, MediaErrorCode, NetworkActivity, PlayerEvent, Preload, ReadyState,
};
use rustomium_media::{
    AudioConfig, AudioProvider, AudioService, HostConfig, MediaClient, MediaHost, MediaReply,
    MediaToRenderer, PlayerKey, RendererPort, RendererToMedia, SinkChoice, media_process_main,
};
use rustomium_net::{NetClient, NetConfig, SiteLock};

/// How long to wait for an event. Generous: on a loaded machine (a full
/// workspace test run next to other builds) seconds pass before the test
/// server accepts a connection; the tests take a second or two alone.
const WAIT: Duration = Duration::from_secs(60);

fn audio_service() -> AudioService {
    static SERVICE: OnceLock<AudioService> = OnceLock::new();
    SERVICE
        .get_or_init(|| {
            AudioService::start(AudioConfig {
                sink: SinkChoice::Null,
                ..AudioConfig::default()
            })
        })
        .clone()
}

/// A WAV file: `seconds` of a 440 Hz tone.
fn wav(rate: u32, seconds: f64) -> Vec<u8> {
    let frames = (f64::from(rate) * seconds) as u32;
    let data_len = frames * 2;
    let mut v = Vec::new();
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + data_len).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&(rate * 2).to_le_bytes());
    v.extend_from_slice(&2u16.to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&data_len.to_le_bytes());
    for i in 0..frames {
        let s = ((f64::from(i) * 440.0 * 2.0 * std::f64::consts::PI / f64::from(rate)).sin()
            * 8000.0) as i16;
        v.extend_from_slice(&s.to_le_bytes());
    }
    v
}

/// Requests seen by the server: (path, Range header).
type Log = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// Serves `files` with Range support (paths starting with `/norange/`
/// ignore ranges).
fn server(files: Vec<(&'static str, Vec<u8>)>) -> (String, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let log: Log = Arc::default();
    let files = Arc::new(files);
    let l = log.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let (files, log) = (files.clone(), l.clone());
            std::thread::spawn(move || {
                loop {
                    let mut buf = Vec::new();
                    let mut b = [0u8; 1];
                    while !buf.ends_with(b"\r\n\r\n") {
                        match s.read(&mut b) {
                            Ok(1) => buf.push(b[0]),
                            _ => return,
                        }
                    }
                    let head = String::from_utf8_lossy(&buf).to_string();
                    let path = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let range = head.lines().find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("range").then(|| v.trim().to_owned())
                    });
                    log.lock().unwrap().push((path.clone(), range.clone()));
                    // `/norange/…` ignores Range; `/stall/…` too, and holds
                    // the second half of the body back for a while.
                    let stall = path.starts_with("/stall/");
                    let name = path
                        .trim_start_matches("/norange")
                        .trim_start_matches("/cut")
                        .trim_start_matches("/stall");
                    let Some((_, body)) = files.iter().find(|(n, _)| *n == name) else {
                        let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                        continue;
                    };
                    let ranges = !path.starts_with("/norange/") && !stall;
                    let from = range
                        .as_deref()
                        .and_then(|r| r.strip_prefix("bytes="))
                        .and_then(|r| r.split('-').next())
                        .and_then(|n| n.parse::<usize>().ok())
                        .filter(|_| ranges);
                    let ctype = if name.ends_with(".wav") {
                        "audio/wav"
                    } else {
                        "audio/mpeg"
                    };
                    let response = match from {
                        Some(f) if f < body.len() => {
                            let part = &body[f..];
                            let mut r = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Type: {ctype}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {f}-{}/{}\r\nContent-Length: {}\r\n\r\n",
                                body.len() - 1,
                                body.len(),
                                part.len()
                            )
                            .into_bytes();
                            r.extend_from_slice(part);
                            r
                        }
                        _ => {
                            let mut r = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n",
                                body.len()
                            )
                            .into_bytes();
                            r.extend_from_slice(body);
                            r
                        }
                    };
                    // `/cut/…` loses the connection after 40 kB of body.
                    if path.starts_with("/cut/") {
                        let _ = s.write_all(&response[..response.len().min(40_000)]);
                        return;
                    }
                    let (now, later) = response.split_at(if stall {
                        response.len() - body.len() / 2
                    } else {
                        response.len()
                    });
                    if s.write_all(now).is_err() {
                        return;
                    }
                    if !later.is_empty() {
                        // Longer than the test takes, even on a loaded machine.
                        std::thread::sleep(Duration::from_secs(120));
                        if s.write_all(later).is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    (format!("http://{addr}"), log)
}

struct Page {
    host: MediaHost,
    client: MediaClient,
    replies: mpsc::Receiver<MediaReply>,
    group: u64,
}

fn page(group: u64) -> Page {
    let (tx, replies) = mpsc::channel();
    let tx = Mutex::new(tx);
    let port = RendererPort {
        transferer: Transferer::local(),
        deliver: Box::new(move |r| {
            let _ = tx.lock().unwrap().send(r);
        }),
        terminate: Box::new(|reason| panic!("renderer terminated: {reason}")),
    };
    let net = NetClient::launch_in_process(NetConfig {
        use_platform_verifier: false,
        ..NetConfig::default()
    })
    .expect("network service");
    let audio: AudioProvider = Arc::new(audio_service);
    let host = MediaHost::new(
        HostConfig {
            lock: SiteLock::Site("http://127.0.0.1".into()),
            group,
            idle_exit: Duration::ZERO,
        },
        Arc::new(|| ThreadLauncher::default().launch(ProcessKind::Utility, media_process_main)),
        Some(net),
        port,
        Some(audio),
    );
    Page {
        host,
        client: MediaClient::new(),
        replies,
        group,
    }
}

impl Page {
    fn player(&mut self) -> PlayerKey {
        let (request, msg) = self.client.create_player();
        self.host.handle(msg).unwrap();
        loop {
            let r = self.replies.recv_timeout(WAIT).expect("reply");
            self.client.reply(&r);
            match r {
                MediaReply::Connected { .. } => {}
                MediaReply::PlayerCreated { request: q, key } if q == request => return key,
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    fn load(&self, key: PlayerKey, load: u64, url: &str, preload: Preload, play: bool) {
        assert!(self.client.send(RendererToMedia::Load {
            key,
            load,
            url: url.into(),
            cors: CorsMode::NoCors,
            origin: "http://127.0.0.1".into(),
            referrer: None,
            preload,
            video: false,
            play,
            mse: false,
            csp: None,
        }));
    }

    /// Waits for an event matching `want` (of load `load`), returning the
    /// events seen before it too.
    fn until(
        &self,
        load: u64,
        what: &str,
        mut want: impl FnMut(&PlayerEvent) -> bool,
    ) -> Vec<PlayerEvent> {
        let deadline = Instant::now() + WAIT;
        let mut seen = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Some(MediaToRenderer { load: l, event, .. }) = self.client.recv_timeout(left)
            else {
                panic!("timed out waiting for {what}; saw {seen:?}");
            };
            if l != load {
                continue;
            }
            let hit = want(&event);
            seen.push(event);
            if hit {
                return seen;
            }
        }
    }
}

#[test]
fn a_wav_plays_through_the_audio_service_to_the_end() {
    let (base, log) = server(vec![("/tone.wav", wav(22_050, 1.0))]);
    let mut p = page(901);
    let key = p.player();
    p.load(key, 1, &format!("{base}/tone.wav"), Preload::Auto, true);
    p.client.send(RendererToMedia::SetVolume {
        key,
        volume: 0.5,
        muted: false,
    });
    let seen = p.until(1, "metadata", |e| matches!(e, PlayerEvent::Metadata { .. }));
    let Some(PlayerEvent::Metadata {
        duration, seekable, ..
    }) = seen.last()
    else {
        unreachable!()
    };
    assert!((duration - 1.0).abs() < 0.01, "{duration}");
    assert!(seekable);
    let mut all = seen.clone();
    all.extend(p.until(1, "enough data", |e| {
        *e == PlayerEvent::ReadyState(ReadyState::EnoughData)
    }));
    // The clock advances with the mixer: timeupdates at about 4 Hz.
    let start = Instant::now();
    let mut times = Vec::new();
    let seen = p.until(1, "the end", |e| {
        if let PlayerEvent::Time {
            seconds,
            advancing: true,
        } = e
        {
            times.push(*seconds);
        }
        *e == PlayerEvent::Ended
    });
    let took = start.elapsed();
    assert!(
        took > Duration::from_millis(600) && took < Duration::from_secs(4),
        "played 1 s in {took:?}"
    );
    assert!(times.len() >= 2, "{times:?}");
    assert!(times.windows(2).all(|w| w[1] >= w[0]), "{times:?}");
    all.extend(seen);
    assert!(
        all.iter()
            .any(|e| matches!(e, PlayerEvent::Buffered(r) if r.first().is_some_and(|r| r.1 > 0.9))),
        "{all:?}"
    );
    let stats = audio_service().stats();
    assert!(stats.frames_mixed > 0, "{stats:?}");
    // The first request asks for a range from 0.
    let log = log.lock().unwrap().clone();
    assert_eq!(log[0].1.as_deref(), Some("bytes=0-"), "{log:?}");
    p.host.shutdown();
    let _ = p.group;
}

#[test]
fn pause_holds_the_clock_and_seek_moves_it() {
    let (base, _) = server(vec![("/long.wav", wav(8_000, 5.0))]);
    let mut p = page(902);
    let key = p.player();
    p.load(key, 1, &format!("{base}/long.wav"), Preload::Auto, true);
    p.until(
        1,
        "playing time",
        |e| matches!(e, PlayerEvent::Time { seconds, advancing: true } if *seconds > 0.3),
    );
    p.client.send(RendererToMedia::Pause { key });
    let seen = p.until(1, "paused time", |e| {
        matches!(
            e,
            PlayerEvent::Time {
                advancing: false,
                ..
            }
        )
    });
    let Some(PlayerEvent::Time {
        seconds: paused, ..
    }) = seen.last()
    else {
        unreachable!()
    };
    let paused = *paused;
    std::thread::sleep(Duration::from_millis(500));
    // While paused, nothing advances (a silent player sends nothing).
    while let Some(m) = p.client.try_recv() {
        if let PlayerEvent::Time { seconds, .. } = m.event {
            assert!((seconds - paused).abs() < 0.05, "{seconds} vs {paused}");
        }
    }
    p.client.send(RendererToMedia::Seek { key, seconds: 3.5 });
    let seen = p.until(1, "seeked", |e| matches!(e, PlayerEvent::Seeked { .. }));
    let Some(PlayerEvent::Seeked { seconds }) = seen.last() else {
        unreachable!()
    };
    assert!((seconds - 3.5).abs() < 0.05, "{seconds}");
    p.client.send(RendererToMedia::Play { key });
    p.until(
        1,
        "time after the seek",
        |e| matches!(e, PlayerEvent::Time { seconds, advancing: true } if *seconds > 3.6),
    );
    // Twice the rate (pitch kept: time-stretched): the rest plays in
    // about 0.7 s.
    p.client.send(RendererToMedia::SetRate {
        key,
        rate: 2.0,
        preserves_pitch: true,
    });
    let start = Instant::now();
    p.until(1, "the end", |e| *e == PlayerEvent::Ended);
    assert!(
        start.elapsed() < Duration::from_millis(1600),
        "{:?}",
        start.elapsed()
    );
    p.host.shutdown();
}

#[test]
fn loops_are_gapless_and_reported() {
    let (base, _) = server(vec![("/short.wav", wav(8_000, 0.4))]);
    let mut p = page(903);
    let key = p.player();
    p.client
        .send(RendererToMedia::SetLoop { key, looping: true });
    p.load(key, 1, &format!("{base}/short.wav"), Preload::Auto, true);
    p.until(1, "a loop", |e| *e == PlayerEvent::Looped);
    p.until(1, "another loop", |e| *e == PlayerEvent::Looped);
    p.client.send(RendererToMedia::SetLoop {
        key,
        looping: false,
    });
    p.until(1, "the end", |e| *e == PlayerEvent::Ended);
    p.host.shutdown();
}

#[test]
fn servers_without_ranges_and_missing_files() {
    let (base, _) = server(vec![("/tone.wav", wav(8_000, 2.0))]);
    let mut p = page(904);
    let key = p.player();
    // A server that ignores Range: plays, and seeking re-downloads from
    // the start.
    p.load(
        key,
        1,
        &format!("{base}/norange/tone.wav"),
        Preload::Auto,
        false,
    );
    let seen = p.until(1, "metadata", |e| matches!(e, PlayerEvent::Metadata { .. }));
    assert!(
        seen.iter()
            .any(|e| matches!(e, PlayerEvent::Metadata { .. }))
    );
    p.client.send(RendererToMedia::Seek { key, seconds: 1.5 });
    p.until(1, "seeked", |e| matches!(e, PlayerEvent::Seeked { .. }));
    // A new load replaces the old; a missing file is "not supported".
    p.load(key, 2, &format!("{base}/missing.mp3"), Preload::Auto, false);
    let seen = p.until(2, "an error", |e| matches!(e, PlayerEvent::Error { .. }));
    assert!(matches!(
        seen.last(),
        Some(PlayerEvent::Error {
            code: MediaErrorCode::SrcNotSupported,
            ..
        })
    ));
    p.host.shutdown();
}

/// A seek behind what the decoder has read while a server without ranges
/// is still sending: served from the bytes kept (it used to fail as a seek
/// on a forward-only stream, `MEDIA_ERR_DECODE`, whenever the decoder had
/// read past the target before the download completed).
#[test]
fn seeking_back_without_ranges_before_the_download_completes() {
    let (base, _) = server(vec![("/tone.wav", wav(8_000, 2.0))]);
    let mut p = page(906);
    let key = p.player();
    p.load(
        key,
        1,
        &format!("{base}/stall/tone.wav"),
        Preload::Auto,
        false,
    );
    // The first second arrives; the rest is held back.
    let mut seen = p.until(1, "metadata", |e| matches!(e, PlayerEvent::Metadata { .. }));
    // Forward (reading on to the target), then back behind the bytes read.
    for target in [0.75, 0.25] {
        p.client.send(RendererToMedia::Seek {
            key,
            seconds: target,
        });
        let step = p.until(1, "seeked", |e| {
            matches!(e, PlayerEvent::Seeked { .. } | PlayerEvent::Error { .. })
        });
        assert!(
            matches!(step.last(), Some(PlayerEvent::Seeked { seconds }) if (seconds - target).abs() < 0.05),
            "seek to {target}: {step:?}"
        );
        seen.extend(step);
    }
    // All while the rest was held back.
    assert!(
        !seen.contains(&PlayerEvent::Network(NetworkActivity::Complete)),
        "{seen:?}"
    );
    p.host.shutdown();
}

#[test]
fn preload_none_fetches_nothing_until_play() {
    let (base, log) = server(vec![("/tone.wav", wav(8_000, 1.0))]);
    let mut p = page(905);
    let key = p.player();
    p.load(key, 1, &format!("{base}/tone.wav"), Preload::None, false);
    std::thread::sleep(Duration::from_millis(400));
    assert!(log.lock().unwrap().is_empty(), "preload=none fetched");
    p.client.send(RendererToMedia::Play { key });
    let seen = p.until(1, "the end", |e| *e == PlayerEvent::Ended);
    assert!(
        seen.iter()
            .any(|e| *e == PlayerEvent::Network(NetworkActivity::Complete)
                || matches!(e, PlayerEvent::Buffered(_))),
        "{seen:?}"
    );
    assert!(!log.lock().unwrap().is_empty());
    p.host.shutdown();
}

#[cfg(feature = "native")]
#[path = "player/video.rs"]
mod video;

#[test]
fn a_long_download_stays_a_window_ahead_of_playback() {
    // 96 kB/s: 30 s ahead are 2.9 MB of 11.5.
    let (base, _) = server(vec![("/long.wav", wav(48_000, 120.0))]);
    for (preload, most) in [(Preload::Auto, 45.0), (Preload::Metadata, 5.0)] {
        let mut p = page(931);
        let key = p.player();
        p.load(key, 1, &format!("{base}/long.wav"), preload, false);
        let mut end = 0.0f64;
        p.until(1, "the pause of the download", |e| {
            if let PlayerEvent::Buffered(r) = e {
                end = r.iter().fold(end, |m, r| m.max(r.1));
            }
            *e == PlayerEvent::Network(NetworkActivity::Suspended)
        });
        // Nothing more arrives while nothing plays.
        while let Some(m) = p.client.recv_timeout(Duration::from_millis(700)) {
            if let PlayerEvent::Buffered(r) = &m.event {
                end = r.iter().fold(end, |m, r| m.max(r.1));
            }
        }
        assert!(end < most, "{preload:?}: {end} s are buffered");
        p.host.shutdown();
    }
}

#[test]
fn a_connection_lost_on_the_way_is_followed_by_another() {
    let (base, log) = server(vec![("/tone.wav", wav(22_050, 3.0))]);
    let mut p = page(932);
    let key = p.player();
    p.load(key, 1, &format!("{base}/cut/tone.wav"), Preload::Auto, true);
    p.until(1, "the end", |e| {
        assert!(!matches!(e, PlayerEvent::Error { .. }), "{e:?}");
        *e == PlayerEvent::Ended
    });
    let log = log.lock().unwrap().clone();
    assert!(log.len() >= 4, "{log:?}");
    p.host.shutdown();
}
