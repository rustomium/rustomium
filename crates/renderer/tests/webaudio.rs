//! Web Audio in a renderer (milestone M5), with the test acting as the
//! browser: a local HTTP server, a media host whose media process runs on
//! a thread, the audio service with the null sink. Covers the autoplay
//! policy (a context starts after a click), the output ring in the tab's
//! audio group (what the tab audio indicator reads), `decodeAudioData`
//! through the media process, `createMediaElementSource()` (the element's
//! audio reaches the graph instead of the speakers) and hidden pages.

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

const BUTTON: &str =
    "<button id=b style='position:absolute;left:0;top:0;width:400px;height:60px'>go</button>";

fn pages() -> Vec<(&'static str, &'static str, Vec<u8>)> {
    vec![
        ("/tone.wav", "audio/wav", wav(0.5)),
        ("/long.wav", "audio/wav", wav(6.0)),
        (
            "/osc",
            "text/html",
            format!(
                "{BUTTON}<script>\
                 const ctx = new AudioContext();\
                 document.title = 'created|' + ctx.state;\
                 b.onclick = async () => {{\
                   await ctx.resume();\
                   const o = ctx.createOscillator(); const g = ctx.createGain(); g.gain.value = 0.5;\
                   o.connect(g).connect(ctx.destination); o.start();\
                   setTimeout(() => {{ document.title = 'running|' + ctx.state + '|' + (ctx.currentTime > 0.1) + '|' + (ctx.outputLatency > 0); }}, 400);\
                 }};\
                 </script>"
            )
            .into_bytes(),
        ),
        (
            "/decode",
            "text/html",
            "<script>\
             (async () => {\
               const ctx = new OfflineAudioContext(1, 128, 48000);\
               const bytes = await (await fetch('/tone.wav')).arrayBuffer();\
               const buf = await ctx.decodeAudioData(bytes);\
               let peak = 0; for (const v of buf.getChannelData(0)) peak = Math.max(peak, Math.abs(v));\
               let err = 'none';\
               try { await ctx.decodeAudioData(new Uint8Array(64).buffer); } catch (e) { err = e.name; }\
               document.title = 'decoded|' + buf.numberOfChannels + '|' + buf.sampleRate + '|' + buf.length + '|' + (peak > 0.2 && peak < 0.3) + '|' + err;\
             })().catch((e) => { document.title = 'decoded|error|' + e; });\
             </script>"
                .as_bytes()
                .to_vec(),
        ),
        (
            "/capture",
            "text/html",
            format!(
                "{BUTTON}<audio id=a src='/long.wav'></audio><script>\
                 const ctx = new AudioContext();\
                 const src = ctx.createMediaElementSource(a);\
                 const an = ctx.createAnalyser();\
                 src.connect(an).connect(ctx.destination);\
                 b.onclick = async () => {{\
                   await ctx.resume(); await a.play();\
                   const t = new Float32Array(an.fftSize);\
                   setTimeout(() => {{ an.getFloatTimeDomainData(t); let p = 0; for (const v of t) p = Math.max(p, Math.abs(v));\
                     document.title = 'captured|' + (p > 0.1) + '|' + (a.currentTime > 0.2); }}, 800);\
                 }};\
                 </script>"
            )
            .into_bytes(),
        ),
        (
            "/streamdest",
            "text/html",
            format!(
                "{BUTTON}<script>\
                 const ctx = new AudioContext();\
                 const dest = ctx.createMediaStreamDestination();\
                 const o = ctx.createOscillator(); o.connect(dest); o.start();\
                 const track = dest.stream.getAudioTracks()[0];\
                 const other = new AudioContext({{ sampleRate: 44100 }});\
                 const src = other.createMediaStreamSource(dest.stream);\
                 const an = other.createAnalyser(); src.connect(an);\
                 const peak = () => {{ const t = new Float32Array(an.fftSize); an.getFloatTimeDomainData(t); let p = 0; for (const v of t) p = Math.max(p, Math.abs(v)); return p; }};\
                 b.onclick = async () => {{\
                   await ctx.resume(); await other.resume();\
                   setTimeout(() => {{ const live = peak(); track.stop();\
                     setTimeout(() => {{ document.title = 'tapped|' + track.kind + '|' + live.toFixed(2) + '|' + peak().toFixed(2); }}, 400); }}, 600);\
                 }};\
                 </script>"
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
                        Some((_, ctype, body)) => {
                            let f = from.filter(|f| *f < body.len());
                            let (status, start) = match f {
                                Some(f) => (
                                    format!(
                                        "206 Partial Content\r\nContent-Range: bytes {f}-{}/{}",
                                        body.len() - 1,
                                        body.len()
                                    ),
                                    f,
                                ),
                                None => ("200 OK".to_owned(), 0),
                            };
                            let mut r = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n",
                                body.len() - start
                            )
                            .into_bytes();
                            r.extend_from_slice(&body[start..]);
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

fn tab(group: u64) -> Tab {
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
            group,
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
            let Ok(Some(m)) = self.r.recv_timeout(left.min(Duration::from_millis(100))) else {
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

    /// Handles messages for `d`.
    fn pump(&self, d: Duration) {
        let end = Instant::now() + d;
        while Instant::now() < end {
            if let Ok(Some(m)) = self.r.recv_timeout(Duration::from_millis(20)) {
                match &m {
                    FromRenderer::FrameReady { .. } => {
                        let _ = self.r.frames().take();
                    }
                    FromRenderer::Media(req) => {
                        self.host.handle(req.clone()).expect("valid media request");
                    }
                    FromRenderer::Title(t) => self.titles.borrow_mut().push(t.clone()),
                    _ => {}
                }
            }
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
fn a_context_starts_on_a_click_and_plays_in_its_tab() {
    let base = server();
    let t = tab(501);
    t.load(1, &format!("{base}/osc"));
    // No gesture yet: suspended (autoplay policy).
    assert_eq!(t.title("created|"), "created|suspended");
    assert!(audio().group_peak(501) == 0.0);
    t.click(50.0, 30.0);
    assert_eq!(t.title("running|"), "running|running|true|true");
    // The tab's audio group hears it (the tab audio indicator).
    let deadline = Instant::now() + Duration::from_secs(5);
    while audio().group_peak(501) < 0.1 && Instant::now() < deadline {
        t.pump(Duration::from_millis(50));
    }
    let peak = audio().group_peak(501);
    assert!(peak > 0.3 && peak <= 0.51, "peak {peak}");
    // Hidden pages keep playing.
    t.r.send(ToRenderer::SetHidden(true));
    let before = audio().stats().frames_mixed;
    t.pump(Duration::from_millis(500));
    assert!(audio().stats().frames_mixed > before);
    assert!(audio().group_peak(501) > 0.1);
    t.host.shutdown();
}

#[test]
fn decode_audio_data_runs_in_the_media_process() {
    let base = server();
    let t = tab(502);
    t.load(1, &format!("{base}/decode"));
    // 0.5 s at 8 kHz, resampled to 48 kHz; a tone at 8000/32768 ≈ 0.244.
    assert_eq!(
        t.title("decoded|"),
        "decoded|1|48000|24000|true|EncodingError"
    );
    assert!(t.host.is_running(), "decoded by the media process");
    t.host.shutdown();
}

#[test]
fn a_media_element_plays_into_the_graph() {
    let base = server();
    let t = tab(503);
    t.load(1, &format!("{base}/capture"));
    t.pump(Duration::from_millis(300));
    t.click(50.0, 30.0);
    assert_eq!(t.title("captured|"), "captured|true|true");
    // Only the context's ring is mixed: the element's goes to the graph.
    assert_eq!(audio().stats().streams.min(1), 1);
    t.host.shutdown();
}

#[test]
fn a_stream_destination_feeds_a_stream_source() {
    let base = server();
    let t = tab(504);
    t.load(1, &format!("{base}/streamdest"));
    t.pump(Duration::from_millis(300));
    t.click(50.0, 30.0);
    // The oscillator reaches the other context (resampled to 44.1 kHz)
    // until its track stops.
    assert_eq!(t.title("tapped|"), "tapped|audio|1.00|0.00");
    t.host.shutdown();
}
