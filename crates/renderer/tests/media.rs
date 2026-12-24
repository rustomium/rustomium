//! `<audio>` and `new Audio()` in a renderer (milestone M1), with the test
//! acting as the browser: a local HTTP server, a media host whose media
//! process runs on a thread, the audio service with the null sink. Covers
//! the element's events, play promises and the autoplay policy, `<source>`
//! fallback, errors, seeking, `canPlayType` and playback in a hidden page.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rustomium_ipc::{ProcessKind, ProcessLauncher, ThreadLauncher, Transport};
use rustomium_media::{
    AudioConfig, AudioService, HostConfig, MediaHost, RendererPort, SinkChoice, media_process_main,
};
use rustomium_net::{NetClient, NetConfig, SiteLock};
use rustomium_renderer::{
    ClickModifiers, FromRenderer, LoadState, MouseButton, NavigationId, RendererHandle,
    RendererOptions, ToRenderer, Viewport, spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
    scale: 1.0,
    dark: false,
};

fn fixture(name: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../engine/media/tests/fixtures")
        .join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// A WAV file: `seconds` of a 440 Hz tone, 8 kHz mono.
fn wav(seconds: f64) -> Vec<u8> {
    let rate = 8_000u32;
    let frames = (f64::from(rate) * seconds) as u32;
    let mut v = Vec::new();
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + frames * 2).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    for x in [1u16, 1] {
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&(rate * 2).to_le_bytes());
    for x in [2u16, 16] {
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.extend_from_slice(b"data");
    v.extend_from_slice(&(frames * 2).to_le_bytes());
    for i in 0..frames {
        let s = ((f64::from(i) * 440.0 * std::f64::consts::TAU / f64::from(rate)).sin() * 8000.0)
            as i16;
        v.extend_from_slice(&s.to_le_bytes());
    }
    v
}

/// An `Audio` with a `data:` URL that is no media file (an MP3 frame
/// header and zeros, as bot-protection scripts probe with): `error` with
/// `MEDIA_ERR_SRC_NOT_SUPPORTED`, as in Chrome. Also reports whether
/// `getContext('webgl')` answered at once.
const DATA_ERROR: &str = "<script>\
const a = new Audio('data:audio/mpeg;base64,/+NIZAAAAAAAAAAAAAAAAAAAAAAAWGluZwAAAA8AAAAAAAACQABAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQECAgICAgICAgICAgICAgICAgICAgICAgP//////////////////////////////////8AAAA5TEFNRTMuOThyAc0AAAAAAAAAABQgJAJAQgAAgAAAAkCsIfbmAAAAAAAAAAAAAAAAAAAA');\
const t0 = performance.now();\
const gl = document.createElement('canvas').getContext('webgl');\
const quick = performance.now() - t0 < 1000;\
a.onloadedmetadata = () => { document.title = 'error|none'; };\
a.onerror = () => { document.title = 'error|' + a.error.code + '|' + a.networkState + '|' + (gl === null) + '|' + quick; };\
</script>";

const LOG: &str = "<script>\
window.log = [];\
const watch = (el, name) => {\
  for (const e of ['loadstart','durationchange','loadedmetadata','loadeddata','canplay','canplaythrough','play','playing','pause','seeking','seeked','ended','error','emptied','abort','waiting','volumechange','ratechange']) {\
    el.addEventListener(e, () => window.log.push(name + ':' + e));\
  }\
};\
</script>";

fn pages() -> Vec<(&'static str, &'static str, Vec<u8>)> {
    vec![
        ("/tone.wav", "audio/wav", wav(0.6)),
        ("/long.wav", "audio/wav", wav(4.0)),
        ("/tone.mp3", "audio/mpeg", fixture("tone.mp3")),
        ("/tone.ogg", "audio/ogg", fixture("tone.ogg")),
        (
            "/autoplay",
            "text/html",
            format!(
                "<!doctype html><title>start</title>{LOG}\
<audio id=a src=/tone.wav autoplay muted></audio>\
<script>\
const a = document.getElementById('a'); watch(a, 'a');\
a.addEventListener('ended', () => {{\
  document.title = 'done|' + log.join(',') + '|' + a.paused + '|' + a.ended + '|' + Math.round(a.currentTime * 10) / 10 + '|' + Math.round(a.duration * 10) / 10 + '|' + a.readyState + '|' + a.networkState;\
}});\
</script>"
            )
            .into_bytes(),
        ),
        (
            "/onscreen",
            "text/html",
            "<!doctype html><title>start</title><style>body{margin:0}\
video{display:block;width:300px;height:200px} div{height:3000px}</style>\
<video id=a src=/long.wav autoplay muted loop></video><div></div>\
<video id=b src=/long.wav autoplay muted loop></video>\
<video id=c src=/long.wav muted loop></video>\
<script>\
c.play();\
const now = () => [a, b, c].map((v) => v.paused ? 'paused' : 'playing').join();\
let step = 0;\
setInterval(() => {\
  if ([a, b, c].some((v) => v.readyState < 4)) return;\
  if (step === 0 && !a.paused) { step = 1; setTimeout(() => {\
    document.title = 'top|' + now(); step = 2; scrollTo(0, 3000); }, 300); }\
  if (step === 2 && !b.paused && a.paused) { step = 3; document.title = 'down|' + now(); scrollTo(0, 0); }\
  if (step === 3 && !a.paused && b.paused) { step = 4; document.title = 'back|' + now(); }\
}, 20);\
</script>"
                .into(),
        ),
        (
            "/policy",
            "text/html",
            format!(
                "<!doctype html><title>start</title>{LOG}\
<style>body{{margin:0}} button{{position:absolute;left:10px;top:10px;width:100px;height:40px}}</style>\
<button id=b>play</button>\
<script>\
const a = new Audio('/tone.mp3');\
watch(a, 'a');\
const types = ['audio/mpeg','audio/ogg; codecs=vorbis','audio/mp4','video/webm','audio/wav'].map((t) => a.canPlayType(t)).join('/');\
a.play().then(() => {{ document.title = 'early resolved'; }}, (e) => {{\
  document.title = 'blocked|' + e.name + '|' + types + '|' + (a instanceof HTMLAudioElement) + '|' + a.preload;\
}});\
document.getElementById('b').onclick = () => {{\
  a.play().then(() => {{\
    document.title = 'playing|' + a.paused + '|' + log.filter((e) => /:play(ing)?$/.test(e)).join(',');\
  }}, (e) => {{ document.title = 'still blocked|' + e.name; }});\
}};\
</script>"
            )
            .into_bytes(),
        ),
        (
            "/sources",
            "text/html",
            format!(
                "<!doctype html><title>start</title>{LOG}\
<audio id=a preload=auto>\
<source src=/x.mp4 type='video/mp4; codecs=avc1.6E0028'>\
<source id=s2 src=/missing.ogg type=audio/ogg>\
<source src=/tone.ogg>\
</audio>\
<audio id=b src=/missing.mp3 muted></audio>\
<script>\
const a = document.getElementById('a'); watch(a, 'a');\
const b = document.getElementById('b'); watch(b, 'b');\
let srcErrors = 0;\
document.getElementById('s2').addEventListener('error', () => srcErrors++);\
let done = 0;\
const report = () => {{\
  if (++done < 2) return;\
  b.play().catch((e) => {{\
    document.title = 'sources|' + a.currentSrc.split('/').pop() + '|' + srcErrors + '|' + (a.error === null) + '|' + b.error.code + '|' + b.networkState + '|' + e.name + '|' + log.filter((x) => x.endsWith('error')).join(',');\
  }});\
}};\
a.addEventListener('loadedmetadata', report);\
b.addEventListener('error', report);\
</script>"
            )
            .into_bytes(),
        ),
        (
            "/seek",
            "text/html",
            format!(
                "<!doctype html><title>start</title>{LOG}\
<audio id=a src=/long.wav preload=auto muted></audio>\
<script>\
const a = document.getElementById('a'); watch(a, 'a');\
a.addEventListener('loadedmetadata', () => {{\
  a.currentTime = 2.5;\
  window.seekingNow = a.seeking + ':' + a.currentTime;\
}}, {{ once: true }});\
a.addEventListener('seeked', () => {{\
  const b = a.buffered;\
  document.title = 'seeked|' + seekingNow + '|' + a.seeking + '|' + Math.round(a.currentTime * 10) / 10 + '|' + a.seekable.length + ':' + a.seekable.end(0) + '|' + (b.length > 0) + '|' + log.filter((x) => /seek/.test(x)).join(',');\
}});\
</script>"
            )
            .into_bytes(),
        ),
        (
            "/hidden",
            "text/html",
            format!(
                "<!doctype html><title>start</title>{LOG}\
<audio id=a src=/long.wav muted></audio>\
<script>\
const a = document.getElementById('a'); watch(a, 'a');\
let updates = 0;\
a.addEventListener('timeupdate', () => updates++);\
a.play().then(() => {{ document.title = 'playing'; }});\
a.addEventListener('ended', () => {{ document.title = 'ended|' + document.visibilityState + '|' + (updates > 4); }});\
</script>"
            )
            .into_bytes(),
        ),
        (
            "/data-error",
            "text/html",
            format!("<!doctype html><title>start</title>{DATA_ERROR}").into_bytes(),
        ),
        (
            "/controls",
            "text/html",
            format!(
                "<!doctype html><title>start</title>{LOG}<style>body{{margin:0}} audio{{position:absolute;left:0;top:0}}</style><audio id=a controls src=/long.wav preload=auto></audio><script>const a = document.getElementById('a'); watch(a, 'a');window.state = () => [a.offsetWidth, a.offsetHeight, a.paused, a.muted].join(',');a.addEventListener('playing', () => {{ document.title = 'playing|' + state(); }});a.addEventListener('volumechange', () => {{ document.title = 'volume|' + state(); }});a.addEventListener('pause', () => {{ document.title = 'paused|' + state(); }});document.title = 'ready|' + state();</script>"
            )
            .into_bytes(),
        ),
    ]
}

fn server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let files = Arc::new(pages());
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { continue };
            let files = files.clone();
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
                    let from = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("range: bytes=")
                                .map(str::to_owned)
                        })
                        .and_then(|r| r.split('-').next()?.parse::<usize>().ok());
                    let response = match files.iter().find(|(p, _, _)| *p == path) {
                        None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
                        Some((_, ctype, body)) => match from {
                            Some(f) if f < body.len() => {
                                let mut r = format!(
                                    "HTTP/1.1 206 Partial Content\r\nContent-Type: {ctype}\r\nContent-Range: bytes {f}-{}/{}\r\nContent-Length: {}\r\n\r\n",
                                    body.len() - 1,
                                    body.len(),
                                    body.len() - f
                                )
                                .into_bytes();
                                r.extend_from_slice(&body[f..]);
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
                        },
                    };
                    if s.write_all(&response).is_err() {
                        return;
                    }
                }
            });
        }
    });
    format!("http://{addr}")
}

fn audio() -> AudioService {
    static A: OnceLock<AudioService> = OnceLock::new();
    A.get_or_init(|| {
        AudioService::start(AudioConfig {
            sink: SinkChoice::Null,
            ..AudioConfig::default()
        })
    })
    .clone()
}

/// A renderer and the browser-side media host serving it.
struct Tab {
    r: RendererHandle,
    host: MediaHost,
    titles: std::cell::RefCell<Vec<String>>,
}

fn tab() -> Tab {
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    let r = spawn_renderer(
        &ThreadLauncher {
            transport: Transport::InProcessSerialized,
        },
        net.clone(),
        RendererOptions {
            system_fonts: false,
            javascript: true,
            logging: false,
        },
        None,
    )
    .expect("renderer");
    let sender = Mutex::new(r.sender());
    let port = RendererPort {
        transferer: r.transferer().clone(),
        deliver: Box::new(move |reply| {
            let _ = sender.lock().unwrap().send(ToRenderer::Media(reply));
        }),
        terminate: Box::new(|reason| panic!("renderer terminated: {reason}")),
    };
    let host = MediaHost::new(
        HostConfig {
            lock: SiteLock::Site("http://127.0.0.1".into()),
            group: 77,
            idle_exit: Duration::ZERO,
        },
        Arc::new(|| ThreadLauncher::default().launch(ProcessKind::Utility, media_process_main)),
        Some(net),
        port,
        Some(Arc::new(audio)),
    );
    Tab {
        r,
        host,
        titles: Default::default(),
    }
}

impl Tab {
    /// Handles messages (media requests go to the host) until `stop`.
    fn wait_for(&self, what: &str, mut stop: impl FnMut(&FromRenderer) -> bool) -> FromRenderer {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for {what}");
            let Ok(Some(m)) = self.r.recv_timeout(left) else {
                continue;
            };
            match &m {
                FromRenderer::FrameReady { .. } => {
                    let _ = self.r.frames().take();
                }
                FromRenderer::Media(req) => {
                    self.host.handle(req.clone()).expect("valid media request");
                }
                FromRenderer::Console { level, message } => eprintln!("console {level}: {message}"),
                FromRenderer::Title(t) => self.titles.borrow_mut().push(t.clone()),
                _ => {}
            }
            if stop(&m) {
                return m;
            }
        }
    }

    fn title(&self, prefix: &str) -> String {
        if let Some(t) = self.titles.borrow().iter().find(|t| t.starts_with(prefix)) {
            return t.clone();
        }
        match self.wait_for(
            prefix,
            |m| matches!(m, FromRenderer::Title(t) if t.starts_with(prefix)),
        ) {
            FromRenderer::Title(t) => t,
            _ => unreachable!(),
        }
    }

    fn load(&self, id: u64, url: &str) {
        self.r.send(ToRenderer::Resize(VIEWPORT));
        self.r.send(ToRenderer::Navigate {
            id: NavigationId(id),
            url: url.into(),
        });
        self.wait_for("load", |m| {
            matches!(m, FromRenderer::LoadState { id: n, state: LoadState::Complete } if *n == NavigationId(id))
        });
    }

    fn click(&self, x: f32, y: f32) {
        let modifiers = ClickModifiers::default();
        self.r.send(ToRenderer::PointerMove(Some((x, y))));
        for down in [true, false] {
            self.r.send(ToRenderer::MouseButton {
                down,
                x,
                y,
                button: MouseButton::Primary,
                modifiers,
            });
        }
        self.r.send(ToRenderer::Click {
            x,
            y,
            button: MouseButton::Primary,
            modifiers,
        });
    }
}

#[test]
fn muted_autoplay_plays_to_the_end_with_the_standard_events() {
    let base = server();
    let t = tab();
    t.load(1, &format!("{base}/autoplay"));
    let title = t.title("done|");
    let parts: Vec<&str> = title.split('|').collect();
    let events: Vec<&str> = parts[1].split(',').collect();
    let pos = |e: &str| {
        events
            .iter()
            .position(|x| *x == format!("a:{e}"))
            .unwrap_or_else(|| panic!("no {e} in {events:?}"))
    };
    // The load and the ready-state events in order, then play/playing,
    // the end.
    assert!(pos("loadstart") < pos("durationchange"), "{events:?}");
    assert!(pos("durationchange") < pos("loadedmetadata"));
    assert!(pos("loadedmetadata") < pos("loadeddata"));
    assert!(pos("loadeddata") < pos("canplay"));
    assert!(pos("canplay") < pos("play"));
    assert!(pos("play") < pos("playing"));
    assert!(pos("playing") < pos("canplaythrough"));
    assert!(pos("pause") < pos("ended"));
    // paused, ended, currentTime, duration, readyState, networkState.
    assert_eq!(
        &parts[2..],
        ["true", "true", "0.6", "0.6", "4", "1"],
        "{title}"
    );
    t.host.shutdown();
}

/// Videos with `autoplay` and no sound play only while they are on screen;
/// one a script started goes on.
#[test]
fn muted_videos_autoplay_only_on_screen() {
    let base = server();
    let t = tab();
    t.load(1, &format!("{base}/onscreen"));
    assert_eq!(t.title("top|"), "top|playing,paused,playing");
    assert_eq!(t.title("down|"), "down|paused,playing,playing");
    assert_eq!(t.title("back|"), "back|playing,paused,playing");
    t.host.shutdown();
}

#[test]
fn play_needs_a_user_gesture_unless_muted() {
    let base = server();
    let t = tab();
    t.load(1, &format!("{base}/policy"));
    let title = t.title("blocked|");
    // (`video/webm` with the video decoders, M2.)
    let webm = if rustomium_media::element::decodes_video() {
        "maybe"
    } else {
        ""
    };
    // (`audio/mp4` with AAC from the OS or Opus, M4.)
    use rustomium_media::decode::{AudioCodec, decodes};
    let m4a = if decodes(AudioCodec::Aac) || decodes(AudioCodec::Opus) {
        "maybe"
    } else {
        ""
    };
    assert_eq!(
        title,
        format!("blocked|NotAllowedError|probably/probably/{m4a}/{webm}/probably|true|auto")
    );
    t.click(50.0, 30.0);
    let title = t.title("playing|");
    assert_eq!(title, "playing|false|a:play,a:playing");
    t.host.shutdown();
}

#[test]
fn source_children_fall_back_and_errors_are_reported() {
    let base = server();
    let t = tab();
    t.load(1, &format!("{base}/sources"));
    let title = t.title("sources|");
    assert_eq!(
        title,
        "sources|tone.ogg|1|true|4|3|NotSupportedError|b:error"
    );
    t.host.shutdown();
}

#[test]
fn undecodable_data_urls_fire_error() {
    let base = server();
    let t = tab();
    t.load(1, &format!("{base}/data-error"));
    // (This test answers no GL requests, so only the error is checked.)
    let title = t.title("error|");
    assert!(title.starts_with("error|4|3|"), "{title}");
    t.host.shutdown();
}

/// A headless load without a browser behind it (`load_blocking`) refuses
/// media players at once: media elements fail with
/// `MEDIA_ERR_SRC_NOT_SUPPORTED`.
#[test]
fn headless_loads_refuse_players() {
    let base = server();
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    let r = spawn_renderer(
        &ThreadLauncher {
            transport: Transport::InProcessSerialized,
        },
        net,
        RendererOptions {
            system_fonts: false,
            javascript: true,
            logging: false,
        },
        None,
    )
    .expect("renderer");
    let mut out = rustomium_renderer::load_blocking(
        &r,
        NavigationId(1),
        &format!("{base}/data-error"),
        VIEWPORT,
        Duration::from_secs(30),
    );
    assert!(out.complete);
    rustomium_renderer::settle_after_load(
        &r,
        NavigationId(1),
        &mut out,
        Duration::from_millis(300),
        Duration::from_secs(10),
    );
    // (Whether WebGL answered at once is checked in `headless.rs`: the
    // GL link broker is per process, and tests here run in parallel.)
    assert!(out.title.starts_with("error|4|3|true|"), "{}", out.title);
    r.shutdown();
}

#[test]
fn seeking_moves_the_clock() {
    let base = server();
    let t = tab();
    t.load(1, &format!("{base}/seek"));
    let title = t.title("seeked|");
    assert_eq!(
        title,
        "seeked|true:2.5|false|2.5|1:4|true|a:seeking,a:seeked"
    );
    t.host.shutdown();
}

#[test]
fn hidden_pages_keep_playing() {
    let base = server();
    let t = tab();
    t.load(1, &format!("{base}/hidden"));
    t.title("playing");
    // Hidden: timers are throttled to 1 Hz, rendering stops; the audio
    // and its events go on.
    t.r.send(ToRenderer::SetHidden(true));
    let start = Instant::now();
    let title = t.title("ended|");
    assert_eq!(title, "ended|hidden|true");
    assert!(
        start.elapsed() < Duration::from_secs(8),
        "{:?}",
        start.elapsed()
    );
    let stats = audio().stats();
    assert!(stats.frames_mixed > 0, "{stats:?}");
    t.host.shutdown();
}

#[test]
fn audio_controls_play_mute_and_pause() {
    let base = server();
    let t = tab();
    t.load(1, &format!("{base}/controls"));
    assert_eq!(t.title("ready|"), "ready|300,40,true,false");
    // The play button (left end of the bar): a user gesture, so the
    // unmuted element plays.
    t.click(20.0, 20.0);
    assert_eq!(t.title("playing|"), "playing|300,40,false,false");
    // The mute button (right end).
    t.click(280.0, 20.0);
    assert_eq!(t.title("volume|"), "volume|300,40,false,true");
    // Space on the focused controls pauses.
    t.r.send(ToRenderer::Key {
        down: true,
        key: " ".into(),
        code: "Space".into(),
        text: Some(" ".into()),
        modifiers: ClickModifiers::default(),
        repeat: false,
    });
    assert_eq!(t.title("paused|"), "paused|300,40,true,true");
    t.host.shutdown();
}
