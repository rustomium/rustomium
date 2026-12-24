//! `<video>` in a renderer (milestone M2), with the test acting as the
//! browser: a local HTTP server, a media host whose media process is a
//! scripted stand-in (it answers loads with a video's metadata, so these
//! tests do not depend on the decoders) and records what the renderer
//! tells its players. Covers `videoWidth`/`videoHeight` and `resize`, the
//! natural size in layout, the poster, `getVideoPlaybackQuality()`,
//! `canPlayType`, the video item in the display list, `<video controls>`
//! (pointer, keyboard, fullscreen button) and hidden pages, canvas reads
//! of a video's frame (`drawImage`, `createImageBitmap`, tainting) and
//! text tracks (`<track>`, WebVTT, cues shown over the video).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use rustomium_gfx::{Brush, Color, DisplayItem, DisplayList, Rect, Shape};
use rustomium_ipc::os::LinkEnd;
use rustomium_ipc::{Endpoint, ProcessKind, ProcessLauncher, ThreadLauncher, Transport};
use rustomium_media::protocol::{
    FromMedia, MediaToRenderer, PlayerEvent, ReadyState, RendererToMedia, ToMedia,
};
use rustomium_media::{HostConfig, MediaHost, RendererPort};
use rustomium_net::{NetClient, NetConfig, SiteLock};
use rustomium_renderer::protocol::{PageReply, PageRequest};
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

// ------------------------------------------------------------ the stand-in media process

/// What the stand-in media process was told (`visible:<key>:<bool>`,
/// `play`, `pause`, ...). One test at a time uses it ([`serial`]).
static TOLD: Mutex<Vec<String>> = Mutex::new(Vec::new());
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    let guard = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    TOLD.lock().unwrap_or_else(PoisonError::into_inner).clear();
    guard
}

fn told() -> Vec<String> {
    TOLD.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

enum Input {
    Control(ToMedia),
    Renderer(RendererToMedia),
}

/// A media process that plays a 320×180, 10 s "video": a load gets its
/// metadata, enough data and frame counters at once (only the metadata
/// for a URL containing `metaonly`); a seek is answered and then reports a
/// new size (640×360), as a resolution switch would; `play` reports the
/// position (advancing); a frame grab gets a 160×90 frame (scaled down, as
/// for a large video), red on the left and blue on the right.
fn fake_media_main(endpoint: Endpoint<FromMedia, ToMedia>) {
    let Endpoint { sender, receiver } = endpoint;
    let (tx, rx) = mpsc::channel();
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            while let Ok(m) = receiver.recv() {
                if tx.send(Input::Control(m)).is_err() {
                    return;
                }
            }
        });
    }
    let mut out: Option<rustomium_ipc::Sender<MediaToRenderer>> = None;
    let mut loads = std::collections::HashMap::new();
    let mut positions = std::collections::HashMap::new();
    let mut ready = std::collections::HashSet::new();
    while let Ok(input) = rx.recv() {
        match input {
            Input::Control(ToMedia::Init { .. }) => {
                let _ = sender.send(FromMedia::Ready);
            }
            Input::Control(ToMedia::Renderer { link }) => {
                let Ok(Endpoint {
                    sender: s,
                    receiver: r,
                }) = LinkEnd::claim(link)
                    .and_then(LinkEnd::into_endpoint::<MediaToRenderer, RendererToMedia>)
                else {
                    return;
                };
                out = Some(s);
                let tx = tx.clone();
                std::thread::spawn(move || {
                    while let Ok(m) = r.recv() {
                        if tx.send(Input::Renderer(m)).is_err() {
                            return;
                        }
                    }
                });
            }
            Input::Control(ToMedia::Shutdown) => return,
            Input::Control(_) => {}
            Input::Renderer(msg) => {
                let Some(out) = &out else { continue };
                let send = |key, load, event| {
                    let _ = out.send(MediaToRenderer { key, load, event });
                };
                let log = |s: String| {
                    TOLD.lock().unwrap_or_else(PoisonError::into_inner).push(s);
                };
                match msg {
                    RendererToMedia::Load {
                        key,
                        load,
                        video,
                        url,
                        ..
                    } => {
                        log(format!("load:{video}"));
                        loads.insert(key, load);
                        positions.insert(key, 0.0);
                        send(
                            key,
                            load,
                            PlayerEvent::Metadata {
                                duration: 10.0,
                                seekable: true,
                                video: video.then_some((320, 180)),
                            },
                        );
                        if url.contains("metaonly") {
                            ready.remove(&key);
                            continue;
                        }
                        ready.insert(key);
                        send(key, load, PlayerEvent::ReadyState(ReadyState::EnoughData));
                        send(
                            key,
                            load,
                            PlayerEvent::Quality {
                                total: 24,
                                dropped: 3,
                            },
                        );
                    }
                    RendererToMedia::Seek { key, seconds } => {
                        positions.insert(key, seconds);
                        let load = loads.get(&key).copied().unwrap_or(0);
                        send(key, load, PlayerEvent::Seeked { seconds });
                        send(
                            key,
                            load,
                            PlayerEvent::VideoSize {
                                width: 640,
                                height: 360,
                            },
                        );
                    }
                    RendererToMedia::Play { key } => {
                        log("play".into());
                        let load = loads.get(&key).copied().unwrap_or(0);
                        let seconds = positions.get(&key).copied().unwrap_or(0.0);
                        send(
                            key,
                            load,
                            PlayerEvent::Time {
                                seconds,
                                advancing: true,
                            },
                        );
                    }
                    RendererToMedia::GrabFrame { key, request } => {
                        log("grab".into());
                        let load = loads.get(&key).copied().unwrap_or(0);
                        let frame = ready.contains(&key).then(|| {
                            let (w, h) = (160u32, 90u32);
                            let mut rgba = Vec::with_capacity((w * h * 4) as usize);
                            for _ in 0..h {
                                for x in 0..w {
                                    rgba.extend_from_slice(if x < w / 2 {
                                        &[255, 0, 0, 255]
                                    } else {
                                        &[0, 0, 255, 255]
                                    });
                                }
                            }
                            rustomium_media::protocol::GrabbedFrame {
                                width: w,
                                height: h,
                                pts_us: 0,
                                rgba,
                            }
                        });
                        send(key, load, PlayerEvent::FrameGrab { request, frame });
                    }
                    RendererToMedia::WatchFrames { key, watch } => {
                        log(format!("watch:{watch}"));
                        if watch {
                            let load = loads.get(&key).copied().unwrap_or(0);
                            send(
                                key,
                                load,
                                PlayerEvent::Frame {
                                    presented: 7,
                                    pts_us: 1_500_000,
                                    width: 320,
                                    height: 180,
                                },
                            );
                        }
                    }
                    RendererToMedia::Pause { .. } => log("pause".into()),
                    RendererToMedia::SetVisible { key, visible } => {
                        log(format!("visible:{}:{visible}", key.0));
                    }
                    _ => {}
                }
            }
        }
    }
}

// ------------------------------------------------------------ pages

const POSTER: &str = "<svg xmlns='http://www.w3.org/2000/svg' width='160' height='90'><rect width='160' height='90' fill='teal'/></svg>";

const SUBS: &str = "WEBVTT\n\none\n00:00:00.000 --> 00:00:01.000 line:0 align:start\nHello <b>world</b>\n\ntwo\n00:00:02.000 --> 00:00:04.000\nSecond cue\non two lines\n";
const CAPS: &str = "WEBVTT\n\n00:00:02.000 --> 00:00:03.000\n[music]\n";

fn pages() -> Vec<(&'static str, &'static str, Vec<u8>)> {
    let page = |body: &str| format!("<!doctype html><title>start</title>{body}").into_bytes();
    vec![
        (
            "/pip",
            "text/html",
            "<!doctype html><title>start</title><style>body{margin:0}\
video{display:block;width:320px;height:180px} div{height:3000px}</style>\
<video id=v src=/clip.webm autoplay muted loop></video><div></div>\
<script>\
v.addEventListener('playing', () => { document.title = 'ready'; }, { once: true });\
v.onclick = () => v.requestPictureInPicture().then(() => {\
  document.title = 'shown'; scrollTo(0, 2000);\
  setTimeout(() => { document.title = 'away|' + v.paused;\
    v.onpause = () => { document.title = 'closed|' + v.paused; };\
    document.exitPictureInPicture(); }, 400);\
}, (e) => { document.title = 'shown: ' + e; });\
</script>"
                .into(),
        ),
        ("/clip.webm", "video/webm", vec![0x1a, 0x45, 0xdf, 0xa3]),
        ("/metaonly.webm", "video/webm", vec![0x1a, 0x45, 0xdf, 0xa3]),
        ("/subs.vtt", "text/vtt", SUBS.as_bytes().to_vec()),
        ("/caps.vtt", "text/vtt", CAPS.as_bytes().to_vec()),
        ("/bad.vtt", "text/vtt", b"not a WebVTT file".to_vec()),
        (
            "/canvas",
            "text/html",
            page(
                "<video id=v src=/clip.webm preload=auto muted></video>\
<video id=m src=/metaonly.webm preload=auto muted></video>\
<canvas id=c width=320 height=180></canvas>\
<script>\
const v = document.getElementById('v');\
const m = document.getElementById('m');\
const ctx = document.getElementById('c').getContext('2d');\
const px = (x, y) => Array.from(ctx.getImageData(x, y, 1, 1).data).join(',');\
const blank = () => ctx.clearRect(0, 0, 320, 180);\
ctx.drawImage(v, 0, 0);\
const early = [v.readyState, px(10, 10)].join(':');\
let earlyBitmap = 'pending';\
createImageBitmap(v).then(() => 'resolved', (e) => e.name).then((r) => { earlyBitmap = r; });\
const metaDone = new Promise((resolve) => m.addEventListener('loadedmetadata', () => {\
  const mc = document.createElement('canvas').getContext('2d');\
  mc.drawImage(m, 0, 0);\
  resolve([m.readyState, m.videoWidth, Array.from(mc.getImageData(10, 10, 1, 1).data).join(',')].join(':'));\
}));\
v.addEventListener('canplaythrough', () => {\
  ctx.drawImage(v, 0, 0);\
  const three = px(40, 90) + ';' + px(280, 90);\
  blank();\
  ctx.drawImage(v, 0, 0, 160, 90);\
  const five = px(20, 45) + ';' + px(140, 45) + ';' + px(200, 45);\
  blank();\
  ctx.drawImage(v, 160, 0, 160, 180, 0, 0, 160, 180);\
  const nine = px(40, 90) + ';' + px(200, 90);\
  Promise.all([metaDone, createImageBitmap(v)]).then(([meta, b]) => {\
    blank();\
    ctx.drawImage(b, 0, 0);\
    const bitmap = b.width + 'x' + b.height + ':' + px(40, 90);\
    document.title = 'drawn|' + [early, earlyBitmap, meta, three, five, nine, bitmap].join('|');\
  });\
});\
</script>",
            ),
        ),
        (
            "/taint",
            "text/html",
            page(
                "<video id=v preload=auto muted></video>\
<video id=w crossorigin preload=auto muted></video>\
<script>\
const other = location.origin.replace('127.0.0.1', 'localhost') + '/clip.webm';\
const v = document.getElementById('v');\
const w = document.getElementById('w');\
v.src = other;\
w.src = other;\
const tryIt = (f) => { try { f(); return 'ok'; } catch (e) { return e.name; } };\
let pending = 2;\
const done = async () => {\
  if (--pending) return;\
  const a = document.createElement('canvas').getContext('2d');\
  a.drawImage(v, 0, 0);\
  const b = document.createElement('canvas').getContext('2d');\
  b.drawImage(w, 0, 0);\
  const bitmap = await createImageBitmap(v);\
  const c = document.createElement('canvas').getContext('2d');\
  c.drawImage(bitmap, 0, 0);\
  const same = document.createElement('canvas').getContext('2d');\
  const s = document.createElement('video');\
  s.muted = true;\
  s.src = '/clip.webm';\
  await new Promise((r) => s.addEventListener('canplaythrough', r));\
  same.drawImage(s, 0, 0);\
  document.title = 'taint|' + [\
    tryIt(() => a.getImageData(0, 0, 1, 1)), tryIt(() => a.canvas.toDataURL()),\
    tryIt(() => b.getImageData(0, 0, 1, 1)), tryIt(() => c.getImageData(0, 0, 1, 1)),\
    tryIt(() => same.getImageData(0, 0, 1, 1)),\
  ].join(',');\
};\
v.addEventListener('canplaythrough', done);\
w.addEventListener('canplaythrough', done);\
</script>",
            ),
        ),
        (
            "/tracks",
            "text/html",
            page(
                "<style>body{margin:0} video{display:block;width:320px;height:180px}</style>\
<video id=v src=/clip.webm preload=auto muted>\
<track id=t1 kind=subtitles src=/subs.vtt srclang=en label=English default>\
<track id=t2 kind=captions src=/caps.vtt srclang=fr label=French>\
<track id=t3 kind=chapters src=/bad.vtt default>\
</video>\
<script>\
const v = document.getElementById('v');\
const [t1, t2, t3] = ['t1', 't2', 't3'].map((id) => document.getElementById(id));\
const log = [];\
const ids = (t) => t.activeCues ? Array.from({ length: t.activeCues.length }, (_, i) => t.activeCues[i].id || t.activeCues[i].text).join('+') : 'null';\
const first = [v.textTracks.length, t1.readyState, t1.track.mode, t2.track.mode, t1.kind, t3.kind, t1.track.language, t1.track.label, v.textTracks[0] === t1.track, v.textTracks.getTrackById('t2') === t2.track, t1.track.cues === null, v.textTracks instanceof TextTrackList, t1.track instanceof TextTrack].join(',');\
v.textTracks.addEventListener('addtrack', (e) => log.push('add:' + e.track.id));\
t3.addEventListener('error', () => log.push('error:' + t3.readyState + ':' + t3.track.mode));\
const meta = v.addTextTrack('metadata', 'meta', 'x');\
const cue = new VTTCue(0.5, 3, 'added');\
cue.id = 'a';\
meta.addCue(cue);\
const added = [meta.mode, meta.kind, meta.cues.length, cue.track === meta, meta.activeCues.length, v.textTracks.length, cue instanceof TextTrackCue, cue.line, cue.align, cue.pauseOnExit, typeof TextTrackCue].join(',');\
let step = 0;\
t1.addEventListener('load', () => {\
  const c = t1.track.cues;\
  document.title = 'loaded|' + [first, added, t1.readyState, t1.track.mode, t2.readyState, c.length, c[0].id, c[0].startTime, c[0].endTime, c[0].text, c[0].line, c[0].align, c.getCueById('two').text.replace('\\n', '/'), ids(t1.track), c[0].getCueAsHTML().textContent].join('|');\
});\
const events = [];\
t1.track.cues;\
t1.track.addEventListener('cuechange', () => {\
  events.push('change:' + ids(t1.track));\
  if (step === 1 && t1.track.activeCues.length === 1 && t1.track.activeCues[0].id === 'two') {\
    document.title = 'seeked|' + [ids(t1.track), ids(meta), events.join(' ')].join('|');\
  }\
  if (step === 4 && t1.track.activeCues.length === 0) {\
    document.title = 'played|' + [v.paused, v.currentTime >= 1, events.join(' ')].join('|');\
  }\
});\
document.addEventListener('click', () => {\
  step++;\
  if (step === 1) {\
    events.length = 0;\
    t1.track.cues[0].onexit = () => events.push('exit:one');\
    t1.track.cues[1].onenter = () => events.push('enter:two');\
    v.currentTime = 2.5;\
  } else if (step === 2) {\
    t1.track.mode = 'hidden';\
    t2.track.mode = 'showing';\
    t2.addEventListener('load', () => {\
      document.title = 'modes|' + [t1.track.mode, ids(t1.track), t2.readyState, ids(t2.track), log.join(' ')].join('|');\
    });\
  } else if (step === 3) {\
    t2.track.mode = 'disabled';\
    v.currentTime = 0.5;\
    v.addEventListener('seeked', () => { document.title = 'rewound|' + [ids(t1.track), String(t2.track.activeCues)].join('|'); }, { once: true });\
  } else if (step === 4) {\
    events.length = 0;\
    v.play();\
  }\
});\
</script>",
            ),
        ),
        ("/poster.svg", "image/svg+xml", POSTER.as_bytes().to_vec()),
        (
            "/vfc",
            "text/html",
            page(
                "<video id=v src=/clip.webm preload=auto></video><script>const v = document.getElementById('v');v.addEventListener('canplaythrough', () => {  const gone = v.requestVideoFrameCallback(() => { document.title = 'vfc|canceled callback ran'; });  const id = v.requestVideoFrameCallback((now, m) => {    document.title = 'vfc|' + [typeof now, now > 0, m.presentedFrames, m.mediaTime, m.width, m.height, m.presentationTime <= now, m.expectedDisplayTime > now, gone > 0, id === gone + 1].join(',');  });  v.cancelVideoFrameCallback(gone);}, { once: true });</script>",
            ),
        ),
        (
            "/size",
            "text/html",
            page(
                "<style>body{margin:0} video{display:block}</style>\
<video id=v src=/clip.webm preload=auto playsinline></video>\
<script>\
const v = document.getElementById('v');\
const log = [];\
for (const e of ['loadedmetadata', 'resize', 'canplaythrough']) {\
  v.addEventListener(e, () => log.push(e + ':' + v.videoWidth + 'x' + v.videoHeight + ':' + v.offsetWidth + 'x' + v.offsetHeight));\
}\
const before = [v.videoWidth, v.videoHeight, v.offsetWidth, v.offsetHeight].join(',');\
v.addEventListener('canplaythrough', () => {\
  const q = v.getVideoPlaybackQuality();\
  document.title = 'meta|' + before + '|' + log.join(',') + '|' + [q.totalVideoFrames, q.droppedVideoFrames, q.corruptedVideoFrames, typeof q.creationTime, q instanceof VideoPlaybackQuality, Object.prototype.toString.call(q)].join(',') + '|' + v.playsInline + '|' + typeof v.requestVideoFrameCallback;\
  v.addEventListener('resize', () => {\
    document.title = 'resized|' + log.join(',');\
  });\
  v.currentTime = 1;\
}, { once: true });\
</script>",
            ),
        ),
        (
            "/poster",
            "text/html",
            page(
                "<style>body{margin:0} video{display:block}</style>\
<video id=p poster=poster.svg></video>\
<video id=q poster=poster.svg src=/clip.webm preload=auto style='width:200px;height:200px;border-radius:20px'></video>\
<script>\
const p = document.getElementById('p');\
const q = document.getElementById('q');\
const types = ['video/webm', 'video/webm; codecs=\"vp9, opus\"', 'video/mp4; codecs=av01.0.05M.08', 'video/mp4; codecs=avc1.42E01E', 'video/mp4; codecs=\"av01.0.05M.08, mp4a.40.2\"'].map((t) => p.canPlayType(t)).join('/');\
let ready = false;\
const report = () => {\
  if (!ready || document.readyState !== 'complete') return;\
  document.title = 'poster|' + p.offsetWidth + 'x' + p.offsetHeight + '|' + q.videoWidth + 'x' + q.videoHeight + '|' + p.poster.endsWith('/poster.svg') + '|' + p.playsInline + '|' + types;\
};\
q.addEventListener('canplaythrough', () => { ready = true; report(); });\
window.addEventListener('load', report);\
</script>",
            ),
        ),
        (
            "/controls",
            "text/html",
            page(
                "<style>body{margin:0} video{position:absolute;left:0;top:0;width:320px;height:180px}</style>\
<video id=v controls src=/clip.webm preload=auto></video>\
<script>\
const v = document.getElementById('v');\
const state = () => [v.paused, v.muted, document.fullscreenElement === v].join(',');\
v.addEventListener('canplaythrough', () => { document.title = 'ready|' + state(); });\
v.addEventListener('playing', () => { document.title = 'playing|' + state(); });\
v.addEventListener('pause', () => { document.title = 'paused|' + state(); });\
v.addEventListener('volumechange', () => { document.title = 'volume|' + state(); });\
document.addEventListener('fullscreenchange', () => { document.title = 'fullscreen|' + state(); });\
</script>",
            ),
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
                    let response = match files.iter().find(|(p, _, _)| *p == path) {
                        None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
                        Some((_, ctype, body)) => {
                            let mut r = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n",
                                body.len()
                            )
                            .into_bytes();
                            r.extend_from_slice(body);
                            r
                        }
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

// ------------------------------------------------------------ the tab

/// A renderer and the browser-side media host serving it.
struct Tab {
    r: RendererHandle,
    host: MediaHost,
    titles: std::cell::RefCell<Vec<String>>,
    /// The browser's open page requests (fullscreen).
    requests: std::cell::RefCell<Vec<(u64, PageRequest)>>,
    /// The last frame's display list.
    list: std::cell::RefCell<Option<Arc<DisplayList>>>,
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
            group: 78,
            idle_exit: Duration::ZERO,
        },
        Arc::new(|| ThreadLauncher::default().launch(ProcessKind::Utility, fake_media_main)),
        Some(net),
        port,
        None,
    );
    Tab {
        r,
        host,
        titles: Default::default(),
        requests: Default::default(),
        list: Default::default(),
    }
}

impl Tab {
    /// Handles messages (media requests go to the host) until `stop`.
    fn wait_for(&self, what: &str, mut stop: impl FnMut(&FromRenderer) -> bool) -> FromRenderer {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "timed out waiting for {what} (titles: {:?})",
                self.titles.borrow()
            );
            let Ok(Some(m)) = self.r.recv_timeout(left.min(Duration::from_millis(100))) else {
                let probe = FromRenderer::Title(String::new());
                if stop(&probe) {
                    return probe;
                }
                continue;
            };
            match &m {
                FromRenderer::FrameReady { .. } => {
                    if let Some(f) = self.r.frames().take() {
                        *self.list.borrow_mut() = Some(f.list.clone());
                    }
                }
                FromRenderer::Media(req) => {
                    self.host.handle(req.clone()).expect("valid media request");
                }
                FromRenderer::PageRequest { id, request, .. } => {
                    self.requests.borrow_mut().push((*id, request.clone()));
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

    /// Waits for a new title starting with `prefix` (titles seen so far
    /// do not count).
    fn next_title(&self, prefix: &str) -> String {
        self.titles.borrow_mut().clear();
        self.title(prefix)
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

    fn key(&self, key: &str) {
        self.r.send(ToRenderer::Key {
            down: true,
            key: key.into(),
            code: String::new(),
            text: Some(key.into()),
            modifiers: ClickModifiers::default(),
            repeat: false,
        });
    }

    /// Answers the next fullscreen request of the page.
    fn answer_fullscreen(&self, enter: bool) {
        let mut found = None;
        self.wait_for("a fullscreen request", |_| {
            let mut reqs = self.requests.borrow_mut();
            if let Some(i) = reqs
                .iter()
                .position(|(_, r)| *r == PageRequest::Fullscreen { enter })
            {
                found = Some(reqs.remove(i).0);
                return true;
            }
            false
        });
        self.r.send(ToRenderer::PageReply {
            id: found.unwrap(),
            reply: PageReply::Fullscreen(enter),
        });
    }

    /// Waits until the stand-in media process was told `what`.
    fn told(&self, what: &str) {
        self.wait_for(what, |_| told().iter().any(|t| t == what));
    }

    /// Waits for a frame whose display list has a video item.
    fn video_item(&self) -> (u64, Rect, Rect, (u32, u32)) {
        let mut found = None;
        self.wait_for("a video item", |_| {
            found = self.list.borrow().as_deref().and_then(find_video);
            found.is_some()
        });
        found.unwrap()
    }
}

impl Tab {
    /// Whether the last frame shows a video's control bar (`None`: no
    /// frame yet).
    fn bar_shown(&self) -> Option<bool> {
        fn walk(list: &DisplayList) -> bool {
            list.items().iter().any(|item| match item {
                DisplayItem::Fill {
                    brush: Brush::Solid(c),
                    ..
                } => *c == Color::rgba(0, 0, 0, 140),
                DisplayItem::List(l) => walk(l),
                _ => false,
            })
        }
        self.list.borrow().as_deref().map(walk)
    }
}

/// The caption boxes of a display list (cue text backgrounds).
fn caption_boxes(list: &DisplayList) -> Vec<Rect> {
    let mut out = Vec::new();
    for item in list.items() {
        match item {
            DisplayItem::Fill {
                shape: Shape::Rect(r),
                brush: Brush::Solid(c),
                ..
            } if *c == Color::rgba(0, 0, 0, 204) => out.push(*r),
            DisplayItem::List(l) => out.extend(caption_boxes(l)),
            _ => {}
        }
    }
    out
}

/// Whether a display list draws glyphs inside `area`.
fn glyphs_in(list: &DisplayList, area: Rect) -> bool {
    list.items().iter().any(|item| match item {
        DisplayItem::Glyphs(run) => {
            run.origin.y > area.y0 && run.origin.y < area.y1 && !run.glyphs.is_empty()
        }
        DisplayItem::List(l) => glyphs_in(l, area),
        _ => false,
    })
}

impl Tab {
    /// Waits for a frame with `n` caption boxes; returns them.
    fn captions(&self, n: usize) -> Vec<Rect> {
        let mut found = Vec::new();
        self.wait_for(&format!("{n} caption boxes"), |_| {
            found = self
                .list
                .borrow()
                .as_deref()
                .map(caption_boxes)
                .unwrap_or_default();
            found.len() == n
        });
        found
    }
}

fn find_video(list: &DisplayList) -> Option<(u64, Rect, Rect, (u32, u32))> {
    list.items().iter().find_map(|item| match item {
        DisplayItem::Video {
            player,
            dest,
            src,
            natural,
            ..
        } => Some((*player, *dest, *src, *natural)),
        DisplayItem::List(l) => find_video(l),
        _ => None,
    })
}

// ------------------------------------------------------------ tests

#[test]
fn video_size_resize_and_playback_quality() {
    let _serial = serial();
    let base = server();
    let t = tab();
    t.load(1, &format!("{base}/size"));
    let title = t.title("meta|");
    let parts: Vec<&str> = title.split('|').collect();
    // Before metadata: no video size, the default object size.
    assert_eq!(parts[1], "0,0,300,150", "{title}");
    // The size comes with the metadata (`resize` after `loadedmetadata`),
    // and layout uses it as the natural size.
    assert_eq!(
        parts[2],
        "loadedmetadata:320x180:320x180,resize:320x180:320x180,canplaythrough:320x180:320x180",
        "{title}"
    );
    assert_eq!(
        parts[3], "24,3,0,number,true,[object VideoPlaybackQuality]",
        "{title}"
    );
    // `playsInline` reflects; `requestVideoFrameCallback` is offered.
    assert_eq!(&parts[4..], ["true", "function"], "{title}");
    // The video tells its player that it wants frames decoded.
    assert!(told().contains(&"load:true".to_owned()), "{:?}", told());
    // A new size: `resize`, and the box follows.
    let title = t.title("resized|");
    assert!(title.ends_with(",resize:640x360:640x360"), "{title}");
    t.host.shutdown();
}

/// `requestVideoFrameCallback()`: the player reports presented frames
/// while callbacks wait; a callback runs once for the next frame with its
/// metadata; a canceled one never runs; with no callbacks left the player
/// stops reporting.
#[test]
fn video_frame_callbacks_run_for_presented_frames() {
    let _serial = serial();
    let base = server();
    let t = tab();
    t.load(1, &format!("{base}/vfc"));
    let title = t.title("vfc|");
    assert_eq!(
        title, "vfc|number,true,7,1.5,320,180,true,true,true,true",
        "{title}"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !told().contains(&"watch:false".to_owned()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let told = told();
    assert!(told.contains(&"watch:true".to_owned()), "{told:?}");
    assert!(told.contains(&"watch:false".to_owned()), "{told:?}");
    t.host.shutdown();
}

#[test]
fn posters_size_and_paint_until_playback() {
    let _serial = serial();
    let base = server();
    let t = tab();
    t.load(1, &format!("{base}/poster"));
    let title = t.title("poster|");
    let (maybe, probably) = if rustomium_media::element::decodes_video() {
        ("maybe", "probably")
    } else {
        ("", "")
    };
    let opus = if rustomium_media::decode::decodes(rustomium_media::decode::AudioCodec::Opus)
        && rustomium_media::element::decodes_video()
    {
        "probably"
    } else {
        ""
    };
    // H.264 and AAC where the OS decodes them (M4).
    let os = rustomium_media::caps::os_codecs();
    let h264 = if os.h264 { probably } else { "" };
    let aac = if os.aac { probably } else { "" };
    // The poster's size is the natural size of a video without metadata.
    assert_eq!(
        title,
        format!("poster|160x90|320x180|true|false|{maybe}/{opus}/{probably}/{h264}/{aac}"),
    );
    // The second video shows its poster (not its frames) until it plays;
    // the first one never loads a player. (Frames for a moment longer.)
    let until = Instant::now() + Duration::from_millis(500);
    t.wait_for("frames", |_| Instant::now() >= until);
    let list = t.list.borrow().clone().expect("a frame");
    assert!(find_video(&list).is_none(), "{list:?}");
    t.host.shutdown();
}

#[test]
fn video_controls_play_fullscreen_and_hidden_pages() {
    let _serial = serial();
    let base = server();
    let t = tab();
    t.load(1, &format!("{base}/controls"));
    assert_eq!(t.title("ready|"), "ready|true,false,false");
    // The video item: the player's frames letterboxed into the box (16:9
    // into 16:9 here: the whole box).
    let (player, dest, src, natural) = t.video_item();
    assert!(player != 0);
    assert_eq!(dest, Rect::new(0.0, 0.0, 320.0, 180.0));
    assert_eq!(src, Rect::new(0.0, 0.0, 320.0, 180.0));
    assert_eq!(natural, (320, 180));
    // A click on the video plays it (a user gesture: with sound).
    t.click(160.0, 60.0);
    assert_eq!(t.title("playing|"), "playing|false,false,false");
    t.told("play");
    // The control bar shows while the pointer is over the playing video,
    // and hides about 2 s after it left.
    t.wait_for("the control bar", |_| t.bar_shown() == Some(true));
    t.r.send(ToRenderer::PointerMove(Some((600.0, 500.0))));
    let left = Instant::now();
    t.wait_for("the control bar to hide", |_| t.bar_shown() == Some(false));
    assert!(
        left.elapsed() >= Duration::from_millis(1500),
        "{:?}",
        left.elapsed()
    );
    // The mute button (left of the fullscreen button at the right end of
    // the bar along the bottom).
    t.click(320.0 - 6.0 - 28.0 - 6.0 - 14.0, 160.0);
    assert_eq!(t.title("volume|"), "volume|false,true,false");
    // The fullscreen button asks the browser (the Fullscreen API).
    t.click(320.0 - 6.0 - 14.0, 160.0);
    t.answer_fullscreen(true);
    assert_eq!(t.title("fullscreen|"), "fullscreen|false,true,true");
    // `f` on the focused video leaves fullscreen, Space pauses.
    t.key("f");
    t.answer_fullscreen(false);
    assert_eq!(t.next_title("fullscreen|"), "fullscreen|false,true,false");
    t.key(" ");
    assert_eq!(t.title("paused|"), "paused|true,true,false");
    // Hidden: the player stops decoding video; shown: it resumes.
    t.r.send(ToRenderer::SetHidden(true));
    t.told(&format!("visible:{player}:false"));
    t.r.send(ToRenderer::SetHidden(false));
    t.told(&format!("visible:{player}:true"));
    t.host.shutdown();
}

#[test]
fn draw_image_draws_the_current_frame() {
    let _serial = serial();
    let base = server();
    let t = tab();
    t.load(1, &format!("{base}/canvas"));
    let title = t.title("drawn|");
    let parts: Vec<&str> = title.split('|').collect();
    let (red, blue, clear) = ("255,0,0,255", "0,0,255,255", "0,0,0,0");
    // Before HAVE_CURRENT_DATA: nothing is drawn, and createImageBitmap
    // rejects; with metadata only, still nothing.
    assert_eq!(parts[1], format!("0:{clear}"), "{title}");
    assert_eq!(parts[2], "InvalidStateError", "{title}");
    assert_eq!(parts[3], format!("1:320:{clear}"), "{title}");
    // The 160×90 grab is drawn at the video's size (320×180): 3, 5 and 9
    // arguments.
    assert_eq!(parts[4], format!("{red};{blue}"), "{title}");
    assert_eq!(parts[5], format!("{red};{blue};{clear}"), "{title}");
    assert_eq!(parts[6], format!("{blue};{clear}"), "{title}");
    assert_eq!(parts[7], format!("320x180:{red}"), "{title}");
    // The paused video's frame was grabbed once for all those reads.
    let grabs = told().iter().filter(|s| *s == "grab").count();
    assert_eq!(grabs, 1, "{:?}", told());
    t.host.shutdown();
}

#[test]
fn cross_origin_video_without_cors_taints_the_canvas() {
    let _serial = serial();
    let base = server();
    let t = tab();
    t.load(1, &format!("{base}/taint"));
    // No CORS, other origin: tainted (also through an ImageBitmap);
    // `crossorigin` or the same origin: clean.
    assert_eq!(
        t.title("taint|"),
        "taint|SecurityError,SecurityError,ok,SecurityError,ok"
    );
    t.host.shutdown();
}

#[test]
fn text_tracks_load_follow_time_and_paint() {
    let _serial = serial();
    let base = server();
    let t = tab();
    t.load(1, &format!("{base}/tracks"));
    let title = t.title("loaded|");
    let parts: Vec<&str> = title.split('|').collect();
    // Before loading: the list, the attributes, disabled tracks.
    assert_eq!(
        parts[1], "3,0,disabled,disabled,subtitles,chapters,en,English,true,true,true,true,true",
        "{title}"
    );
    // addTextTrack() and a VTTCue.
    assert_eq!(
        parts[2], "hidden,metadata,1,true,0,4,true,auto,center,false,function",
        "{title}"
    );
    // The default subtitles track shows and loaded; the other one is not
    // loaded (disabled).
    assert_eq!(&parts[3..6], ["2", "showing", "0"], "{title}");
    // Its cues (settings read from the file), the active cue at 0 s.
    assert_eq!(
        &parts[6..],
        [
            "2",
            "one",
            "0",
            "1",
            "Hello <b>world</b>",
            "0",
            "start",
            "Second cue/on two lines",
            "one",
            "Hello world"
        ],
        "{title}"
    );
    // The active cue is painted: one line on a dark box at the bottom of
    // the video (320×180 at the top left), with its glyphs.
    let boxes = t.captions(1);
    let b = boxes[0];
    assert!(b.y1 <= 180.0 && b.y1 > 150.0 && b.y0 > 120.0, "{b:?}");
    assert!((b.x0 + b.x1 - 320.0).abs() < 2.0, "centred: {b:?}");
    assert!(
        glyphs_in(&t.list.borrow().clone().unwrap(), b),
        "glyphs in {b:?}"
    );

    // A seek into the second cue: exit, enter, cuechange; the metadata
    // track's cue is active too; two lines are shown.
    t.click(100.0, 20.0);
    let title = t.title("seeked|");
    assert_eq!(title, "seeked|two|a|exit:one enter:two change:two",);
    let boxes = t.captions(2);
    assert!(boxes[0].y1 <= boxes[1].y0 + 0.5, "{boxes:?}");

    // Hidden: still active, not shown; enabling the captions loads them.
    t.click(100.0, 20.0);
    let title = t.title("modes|");
    assert_eq!(
        title,
        "modes|hidden|two|2|[music]|add:t1 add:t2 add:t3 add: error:3:hidden",
    );
    let boxes = t.captions(1);
    assert!(boxes[0].y1 <= 180.0, "{boxes:?}");

    // Disabled: no active cues; back to 0.5 s: nothing shown.
    t.click(100.0, 20.0);
    assert_eq!(t.title("rewound|"), "rewound|one|null");
    t.captions(0);

    // Playing: the first cue ends at 1 s, between the player's time
    // updates.
    t.click(100.0, 20.0);
    let title = t.title("played|");
    assert_eq!(title, "played|false|true|exit:one change:", "{title}");
    t.host.shutdown();
}

/// A video in Picture-in-Picture goes on when its box leaves the screen,
/// where one with `autoplay` would pause; it does once the window closed.
#[test]
fn a_video_in_picture_in_picture_plays_off_screen() {
    use rustomium_renderer::protocol::{EmbedderSettings, PipEvent};
    let _serial = serial();
    let base = server();
    let t = tab();
    t.r.send(ToRenderer::Embedder(EmbedderSettings {
        video_windows: true,
        ..EmbedderSettings::default()
    }));
    t.load(1, &format!("{base}/pip"));
    t.title("ready");
    t.click(100.0, 50.0);
    let mut id = 0;
    t.wait_for("the request", |_| {
        let reqs = t.requests.borrow();
        let found = reqs
            .iter()
            .find(|(_, r)| matches!(r, PageRequest::PictureInPicture(_)));
        id = found.map_or(0, |r| r.0);
        found.is_some()
    });
    t.r.send(ToRenderer::PageReply {
        id,
        reply: PageReply::PictureInPicture(PipEvent::Opened(320, 180)),
    });
    assert_eq!(t.title("shown"), "shown");
    assert_eq!(t.title("away|"), "away|false");
    assert_eq!(t.title("closed|"), "closed|true");
    t.host.shutdown();
}
