//! Receiving WebRTC media in a real renderer (WebRTC v2), end to end: the
//! page's `RTCPeerConnection` offers to receive audio and video; the test's
//! own str0m peer (an SFU-like sender) answers and sends Opus (a 440 Hz
//! tone) and VP8 (a libvpx conformance vector) over loopback UDP. The
//! network service depacketizes, the media process decodes, the page plays
//! `srcObject = event.streams[0]` in a `<video>`.
//!
//! Checks: `track` events with the remote stream, `unmute` on the first
//! frames, `loadedmetadata`/`resize` with the vector's size, autoplay with
//! sound (Chrome exempts MediaStreams), the decoded picture through
//! `drawImage(video)` matches the reference decoder's output, the audio
//! reaches the tab's audio group (the tone's level) and a Web Audio graph
//! through `createMediaStreamSource()`, and `getStats()` / sources report
//! the receive side.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, UdpSocket};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use rustomium_ipc::{ProcessKind, ProcessLauncher, ThreadLauncher, Transport};
use rustomium_media::{
    AudioConfig, AudioService, HostConfig, MediaHost, RendererPort, SinkChoice, media_process_main,
};
use rustomium_net::{NetClient, NetConfig, SiteLock};
use rustomium_renderer::{
    ClickModifiers, FromRenderer, MouseButton, NavigationId, RendererHandle, RendererOptions,
    ToRenderer, Viewport, spawn_renderer,
};
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc};

const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
    scale: 1.0,
    dark: false,
};

const GROUP: u64 = 902;

/// Pixels the page samples (x, y), also computed from the reference
/// decode.
const SAMPLES: [(u32, u32); 5] = [(10, 10), (88, 50), (150, 20), (30, 90), (170, 95)];

const PAGE: &str = r#"<!doctype html><title>pending</title>
<button id=b style="position:absolute;left:0;top:0;width:200px;height:100px">start</button>
<video id=v autoplay></video>
<script>
const log = [];
const finish = () => { document.title = 'done|' + log.join('|'); };
const fail = (e) => { log.push('FAIL ' + (e && e.name) + ' ' + (e && e.message) + ' ' + (e && e.stack)); finish(); };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const until = async (f, what) => {
  const end = Date.now() + 20000;
  while (!f()) { if (Date.now() > end) throw new Error('timed out: ' + what); await sleep(50); }
};
const statsOf = async (pc, kind) => {
  let r = null;
  (await pc.getStats()).forEach((s) => { if (s.type === 'inbound-rtp' && s.kind === kind) r = s; });
  return r;
};
(async () => {
  const pc = new RTCPeerConnection();
  pc.addTransceiver('audio', { direction: 'recvonly' });
  pc.addTransceiver('video', { direction: 'recvonly' });
  const tracks = [];
  let unmuted = 0, resized = 0, meta = 0;
  pc.ontrack = (e) => {
    tracks.push(e.track.kind + ':' + e.streams.length + ':' + e.track.muted);
    e.track.onunmute = () => { unmuted++; };
    if (e.streams[0] && v.srcObject !== e.streams[0]) v.srcObject = e.streams[0];
  };
  v.onresize = () => { resized++; };
  v.onloadedmetadata = () => { meta++; };
  await pc.setLocalDescription();
  await until(() => pc.iceGatheringState === 'complete', 'gathering');
  const r = await fetch('/offer', { method: 'POST', body: pc.localDescription.sdp });
  await pc.setRemoteDescription({ type: 'answer', sdp: await r.text() });
  log.push('tracks ' + tracks.join(','));
  // str0m names a stream per section: play both tracks in one stream of
  // the page's own (the element follows its tracks).
  const stream = new MediaStream(pc.getReceivers().map((r) => r.track));
  v.srcObject = stream;
  log.push('stream ' + stream.getTracks().length + ' ' + stream.getVideoTracks().length);
  await until(() => unmuted === 2, 'unmute');
  await until(() => v.videoWidth > 0 && !v.paused && v.readyState === 4, 'playing');
  log.push('video ' + v.videoWidth + 'x' + v.videoHeight + ' meta ' + meta + ' resize ' + (resized >= 1) + ' paused ' + v.paused + ' duration ' + v.duration);
  // All 30 frames of the vector (then key frames only, frame 0 again).
  const decoded = async () => { const s = await statsOf(pc, 'video'); return s ? s.framesDecoded || 0 : 0; };
  const untilDecoded = async (n, what) => {
    const end = Date.now() + 20000;
    while ((await decoded()) < n) { if (Date.now() > end) throw new Error('timed out: ' + what + ' at ' + (await decoded())); await sleep(100); }
  };
  await untilDecoded(30, 'decoding');
  await fetch('/phase2');
  const start = await decoded();
  await untilDecoded(start + 15, 'key frames');
  await sleep(200);
  const c = document.createElement('canvas');
  c.width = v.videoWidth; c.height = v.videoHeight;
  const g = c.getContext('2d');
  g.drawImage(v, 0, 0);
  const d = g.getImageData(0, 0, c.width, c.height).data;
  const px = (x, y) => { const i = (y * c.width + x) * 4; return d[i] + ',' + d[i + 1] + ',' + d[i + 2]; };
  log.push('pixels ' + [[10, 10], [88, 50], [150, 20], [30, 90], [170, 95]].map(([x, y]) => px(x, y)).join(' '));
  const vs = await statsOf(pc, 'video');
  const as = await statsOf(pc, 'audio');
  log.push('vstats ' + (vs.framesDecoded >= 45) + ' ' + (vs.keyFramesDecoded >= 15) + ' ' + vs.frameWidth + 'x' + vs.frameHeight + ' ' + (vs.packetsReceived > 0) + ' ' + (typeof vs.codecId === 'string'));
  log.push('astats ' + (as.totalSamplesReceived > 24000) + ' ' + (as.audioLevel > 0.1 && as.audioLevel < 0.4) + ' ' + (as.concealedSamples < as.totalSamplesReceived / 4) + ' ' + (as.jitterBufferEmittedCount > 0));
  const src = pc.getReceivers()[0].getSynchronizationSources();
  log.push('sources ' + src.length + ' ' + (src.length && src[0].source > 0) + ' ' + (src.length && src[0].audioLevel >= 0));
  const params = pc.getReceivers()[1].getParameters();
  log.push('params ' + params.codecs.some((c) => c.mimeType === 'video/VP8') + ' ' + (params.headerExtensions.length > 0));
  finish();
})().catch(fail);
// Web Audio: the click starts a context that takes the stream's audio.
b.onclick = async () => {
  const ctx = new AudioContext();
  await ctx.resume();
  const src = ctx.createMediaStreamSource(v.srcObject);
  const an = ctx.createAnalyser();
  src.connect(an);
  await sleep(1000);
  const t = new Float32Array(an.fftSize);
  an.getFloatTimeDomainData(t);
  let p = 0; for (const x of t) p = Math.max(p, Math.abs(x));
  document.title = 'webaudio|' + (p > 0.1 && p < 0.4) + '|' + (src.mediaStream === v.srcObject);
};
</script>"#;

/// The default-route address (what the service's sockets bind).
fn local_ip() -> IpAddr {
    let s = UdpSocket::bind("0.0.0.0:0").unwrap();
    match s
        .connect("8.8.8.8:53")
        .ok()
        .and_then(|()| s.local_addr().ok())
    {
        Some(a) if !a.ip().is_unspecified() => a.ip(),
        _ => IpAddr::V4(Ipv4Addr::LOCALHOST),
    }
}

fn vp8_frames() -> Vec<Vec<u8>> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../engine/media-native/tests/vectors/vp80-00-comprehensive-001.ivf"
    );
    let ivf = std::fs::read(path).unwrap();
    let header = usize::from(u16::from_le_bytes([ivf[6], ivf[7]]));
    let mut out = Vec::new();
    let mut at = header;
    while at + 12 <= ivf.len() {
        let n = u32::from_le_bytes(ivf[at..at + 4].try_into().unwrap()) as usize;
        out.push(ivf[at + 12..at + 12 + n].to_vec());
        at += 12 + n;
    }
    out
}

fn opus_packets() -> Vec<Vec<u8>> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../engine/media/tests/fixtures/tone.webm"
    );
    let file = std::fs::read(path).unwrap();
    let mut d = rustomium_media::demux::open(Box::new(std::io::Cursor::new(file))).unwrap();
    let mut out = Vec::new();
    while let Ok(Some(p)) = d.next_packet() {
        out.push(p.data);
    }
    assert!(out.len() > 40);
    out
}

/// H.264 key frames (Annex B) of the Media Foundation fixture (a luma
/// ramp with a white square), 176×100.
fn h264_keyframes() -> Vec<Vec<u8>> {
    use rustomium_media::demux::{TrackCodec, TrackKind, avc::NalConfig};
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../engine/media/tests/fixtures/h264-aac.mp4"
    );
    let file = std::fs::read(path).unwrap();
    let mut d = rustomium_media::demux::open(Box::new(std::io::Cursor::new(file))).unwrap();
    let track = d
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Video && matches!(t.codec, TrackCodec::Video(_)))
        .cloned()
        .unwrap();
    let config = NalConfig::parse_avcc(&track.codec_private).unwrap();
    let mut out = Vec::new();
    while let Ok(Some(p)) = d.next_packet() {
        if p.track == track.id && p.keyframe {
            let mut annex_b = Vec::new();
            config.to_annex_b(&p.data, true, &mut annex_b).unwrap();
            out.push(annex_b);
        }
    }
    assert!(!out.is_empty());
    out
}

#[derive(Clone, Copy, PartialEq)]
enum Video {
    Vp8,
    H264,
}

impl Video {
    /// The frames to send, and the frame sent repeatedly in phase 2.
    fn frames(self) -> Vec<Vec<u8>> {
        match self {
            Video::Vp8 => vp8_frames(),
            // Key frames only: no B-frames (WebRTC H.264 has none).
            Video::H264 => h264_keyframes(),
        }
    }
}

/// The reference decode of the first frame sent in phase 2, as RGBA (the
/// canvas path's conversion).
fn reference_pixels(video: Video) -> Vec<String> {
    use rustomium_media::ring::video::{ColorInfo, FrameInfo, PixelFormat, VideoFrame};
    let frames = video.frames();
    let p = match video {
        Video::Vp8 => {
            let mut dec = rustomium_media_native::vpx::VpxDecoder::new(
                rustomium_media_native::vpx::VpxCodec::Vp8,
                1,
            )
            .unwrap();
            dec.decode(&frames[0], 0).unwrap().remove(0)
        }
        Video::H264 => {
            let mut dec = rustomium_media_native::os::OsVideoDecoder::new(
                rustomium_media_native::OsCodec::H264,
                0,
                0,
            )
            .unwrap();
            let mut pics = dec.decode(&frames[0], 0, true).unwrap();
            pics.extend(dec.drain().unwrap());
            pics.remove(0)
        }
    };
    let info = FrameInfo::packed(
        1,
        0,
        0,
        (p.width, p.height),
        PixelFormat::I420,
        ColorInfo::default(),
    )
    .unwrap();
    let frame = VideoFrame { info, data: p.data };
    let (w, _, rgba) = rustomium_media::ring::convert::frame_to_rgba(&frame, usize::MAX).unwrap();
    SAMPLES
        .iter()
        .map(|&(x, y)| {
            let i = ((y * w + x) * 4) as usize;
            format!("{},{},{}", rgba[i], rgba[i + 1], rgba[i + 2])
        })
        .collect()
}

/// The sending peer: answers the page's offer with str0m's SDP API and
/// sends once connected; `/phase2` switches the video to key frames only.
struct Sender {
    offers: mpsc::Receiver<(String, mpsc::Sender<String>)>,
    phase2: Arc<Mutex<bool>>,
    video: Video,
}

impl Sender {
    fn run(self) {
        let Ok((offer, reply)) = self.offers.recv() else {
            return;
        };
        // The page's host candidates are mDNS names str0m cannot resolve:
        // it learns the page's address from its checks (peer reflexive).
        let offer: String = offer
            .lines()
            .filter(|l| !l.starts_with("a=candidate"))
            .map(|l| format!("{l}\r\n"))
            .collect();
        let mut rtc = Rtc::builder()
            .set_crypto_provider(rustomium_net::rtc_test_support::crypto_provider())
            .build(Instant::now());
        let sock = UdpSocket::bind((local_ip(), 0)).unwrap();
        let local = sock.local_addr().unwrap();
        rtc.add_local_candidate(Candidate::host(local, "udp").unwrap());
        let offer = SdpOffer::from_sdp_string(&offer).expect("offer parses");
        let answer = rtc.sdp_api().accept_offer(offer).expect("answer");
        let _ = reply.send(answer.to_sdp_string());
        let mut mids: Vec<(Mid, MediaKind)> = Vec::new();
        let mut connected = false;
        let vp8 = self.video.frames();
        let codec = match self.video {
            Video::Vp8 => Codec::Vp8,
            Video::H264 => Codec::H264,
        };
        let opus = opus_packets();
        let (mut ai, mut vi) = (0u64, 0u64);
        let start = Instant::now();
        let mut next_audio = start;
        let mut next_video = start;
        let mut buf = vec![0u8; 2048];
        let deadline = start + Duration::from_secs(90);
        while Instant::now() < deadline {
            // Media when due.
            let now = Instant::now();
            if connected {
                for (mid, kind) in mids.clone() {
                    match kind {
                        MediaKind::Audio if now >= next_audio => {
                            let Some(w) = rtc.writer(mid) else { continue };
                            let Some(pt) = w
                                .payload_params()
                                .find(|p| p.spec().codec == Codec::Opus)
                                .map(|p| p.pt())
                            else {
                                continue;
                            };
                            let p = opus[(ai as usize) % opus.len()].clone();
                            let _ = w.write(
                                pt,
                                now,
                                MediaTime::new(ai * 960, str0m::media::Frequency::FORTY_EIGHT_KHZ),
                                p,
                            );
                            ai += 1;
                            next_audio = start + Duration::from_millis(20 * ai);
                        }
                        MediaKind::Video if now >= next_video => {
                            let Some(w) = rtc.writer(mid) else { continue };
                            let Some(pt) = w
                                .payload_params()
                                .find(|p| p.spec().codec == codec)
                                .map(|p| p.pt())
                            else {
                                continue;
                            };
                            let phase2 = *self.phase2.lock().unwrap();
                            let frame = if phase2 {
                                vp8[0].clone()
                            } else {
                                vp8[(vi as usize) % vp8.len()].clone()
                            };
                            let _ = w.write(pt, now, MediaTime::from_90khz(vi * 3000), frame);
                            vi += 1;
                            next_video = start + Duration::from_millis(33 * vi);
                        }
                        _ => {}
                    }
                }
            }
            match rtc.poll_output() {
                Ok(Output::Transmit(t)) => {
                    let _ = sock.send_to(&t.contents, t.destination);
                }
                Ok(Output::Event(e)) => match e {
                    Event::Connected => connected = true,
                    Event::MediaAdded(m) => mids.push((m.mid, m.kind)),
                    _ => {}
                },
                Ok(Output::Timeout(t)) => {
                    let wake = t.min(next_audio).min(next_video);
                    let wait = wake.saturating_duration_since(Instant::now());
                    let _ = sock.set_read_timeout(Some(wait.max(Duration::from_millis(1))));
                    match sock.recv_from(&mut buf) {
                        Ok((n, from)) => {
                            if let Ok(r) = Receive::new(Protocol::Udp, from, local, &buf[..n]) {
                                let _ = rtc.handle_input(Input::Receive(Instant::now(), r));
                            }
                        }
                        Err(_) => {
                            let _ = rtc.handle_input(Input::Timeout(Instant::now()));
                        }
                    }
                }
                Err(e) => panic!("sender: {e}"),
            }
        }
    }
}

fn server(
    offers: mpsc::Sender<(String, mpsc::Sender<String>)>,
    phase2: Arc<Mutex<bool>>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let offers = Arc::new(Mutex::new(offers));
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { continue };
            let offers = offers.clone();
            let phase2 = phase2.clone();
            std::thread::spawn(move || {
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
                let len: usize = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())?
                    })
                    .unwrap_or(0);
                let mut body = vec![0u8; len];
                if s.read_exact(&mut body).is_err() {
                    return;
                }
                let (ctype, out) = match path.as_str() {
                    "/offer" => {
                        let (tx, rx) = mpsc::channel();
                        let _ = offers
                            .lock()
                            .unwrap()
                            .send((String::from_utf8_lossy(&body).into_owned(), tx));
                        ("application/sdp", rx.recv().unwrap_or_default())
                    }
                    "/phase2" => {
                        *phase2.lock().unwrap() = true;
                        ("text/plain", "ok".into())
                    }
                    _ => ("text/html", PAGE.to_owned()),
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                    out.len()
                );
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

struct Tab {
    r: RendererHandle,
    host: MediaHost,
}

fn tab(group: u64) -> Tab {
    let service = NetClient::launch_in_process(NetConfig::default()).expect("net");
    let lock = SiteLock::Site("http://127.0.0.1".into());
    // The renderer's connection has the site lock its media process gets
    // (the media process may subscribe only to its renderer's tracks).
    let net = service.connect(lock.clone()).expect("connect").1;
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
            lock,
            group,
            idle_exit: Duration::ZERO,
        },
        Arc::new(|| ThreadLauncher::default().launch(ProcessKind::Utility, media_process_main)),
        Some(service),
        port,
        Some(Arc::new(audio)),
    );
    Tab { r, host }
}

impl Tab {
    fn until(&self, what: &str, secs: u64, mut stop: impl FnMut(&str) -> bool) -> String {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for {what}");
            let Ok(Some(m)) = self.r.recv_timeout(left.min(Duration::from_millis(50))) else {
                continue;
            };
            match m {
                FromRenderer::FrameReady { .. } => {
                    let _ = self.r.frames().take();
                }
                FromRenderer::Media(req) => {
                    self.host.handle(req).expect("valid media request");
                }
                FromRenderer::Console { level, message } => eprintln!("console {level}: {message}"),
                FromRenderer::Title(t) if stop(&t) => return t,
                _ => {}
            }
        }
    }

    fn pump(&self, d: Duration) {
        let end = Instant::now() + d;
        while Instant::now() < end {
            if let Ok(Some(m)) = self.r.recv_timeout(Duration::from_millis(20)) {
                match m {
                    FromRenderer::FrameReady { .. } => {
                        let _ = self.r.frames().take();
                    }
                    FromRenderer::Media(req) => {
                        self.host.handle(req).expect("valid media request");
                    }
                    _ => {}
                }
            }
        }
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

fn play(video: Video, size: &str) {
    let (offer_tx, offer_rx) = mpsc::channel();
    let phase2 = Arc::new(Mutex::new(false));
    let base = server(offer_tx, phase2.clone());
    let sender = Sender {
        offers: offer_rx,
        phase2,
        video,
    };
    std::thread::spawn(move || sender.run());
    let group = GROUP + video as u64;
    let t = tab(group);
    // The page counts decoded frames from getStats().
    t.r.send(ToRenderer::Resize(VIEWPORT));
    t.r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: format!("{base}/"),
    });
    let title = t.until("the page", 80, |t| t.starts_with("done|"));
    let log: Vec<&str> = title.split('|').skip(1).collect();
    eprintln!("{log:#?}");
    assert!(!title.contains("FAIL"), "{title}");
    assert_eq!(log[0], "tracks audio:1:true,video:1:true");
    assert_eq!(log[1], "stream 2 1");
    assert_eq!(
        log[2],
        format!("video {size} meta 1 resize true paused false duration Infinity")
    );
    assert_eq!(
        log[3],
        format!("pixels {}", reference_pixels(video).join(" "))
    );
    assert_eq!(log[4], format!("vstats true true {size} true true"));
    assert_eq!(log[5], "astats true true true true");
    assert_eq!(log[6], "sources 1 true true");
    assert_eq!(log[7], "params true true");
    // The audio plays in the tab's group (null sink): the tone's level.
    let deadline = Instant::now() + Duration::from_secs(5);
    while audio().group_peak(group) < 0.1 && Instant::now() < deadline {
        t.pump(Duration::from_millis(50));
    }
    let peak = audio().group_peak(group);
    assert!(peak > 0.1 && peak < 0.4, "peak {peak}");
    // A Web Audio graph gets the stream's audio.
    t.click(50.0, 50.0);
    let w = t.until("web audio", 20, |t| t.starts_with("webaudio|"));
    assert_eq!(w, "webaudio|true|true");
    t.host.shutdown();
    let _ = t.r.shutdown();
}

#[test]
fn remote_vp8_and_opus_play() {
    play(Video::Vp8, "176x144");
}

#[test]
fn remote_h264_plays() {
    if !rustomium_media::caps::os_codecs().h264 {
        eprintln!("skipped: no OS H.264 decoder");
        return;
    }
    play(Video::H264, "176x100");
}
