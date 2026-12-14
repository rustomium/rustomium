//! Capture and sending (WebRTC v3) in a real renderer, end to end, with
//! fake devices: the test plays the browser (it grants `getUserMedia()`
//! through the capture broker, whose capture process runs on a thread, and
//! hands the rings to the renderer's media process), the network service
//! runs in process.
//!
//! The page previews the camera in a `<video>`, then two
//! `RTCPeerConnection`s of the page send its camera and microphone to each
//! other (the webrtc samples' "peerconnection"): the receiving `<video>`
//! shows the fake camera's pattern (checked through `drawImage`), its audio
//! reaches the tab's audio group at the fake tone's level, and `getStats()`
//! reports both sides. Also: `enumerateDevices()` before and after the
//! grant, track settings and capabilities, `stop()`, `replaceTrack()`,
//! `setParameters()`, a denied request and an unknown device.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rustomium_ipc::{ProcessKind, ProcessLauncher, ThreadLauncher, Transport};
use rustomium_media::capture::broker::CaptureBroker;
use rustomium_media::capture::capture_process_main;
use rustomium_media::capture::request::{CaptureError, open_tracks, page_devices};
use rustomium_media::{
    AudioConfig, AudioService, HostConfig, MediaHost, RendererPort, SinkChoice, media_process_main,
};
use rustomium_net::{NetClient, NetConfig, SiteLock};
use rustomium_renderer::protocol::{PageReply, PageRequest};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererHandle, RendererOptions, ToRenderer, Viewport,
    spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
    scale: 1.0,
    dark: false,
};

const PAGE: &str = r#"<!doctype html><title>pending</title>
<video id=local autoplay muted playsinline></video>
<video id=remote autoplay playsinline></video>
<script>
const log = [];
const finish = () => { document.title = 'done|' + log.join('|'); };
const fail = (e) => { log.push('FAIL ' + (e && e.name) + ' ' + (e && e.message) + ' ' + (e && e.stack)); finish(); };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const until = async (f, what) => {
  const end = Date.now() + 30000;
  while (!(await f())) { if (Date.now() > end) throw new Error('timed out: ' + what); await sleep(50); }
};
// The colour at (x, y) of a video, as 'r,g,b'.
const pixel = (v, fx, fy) => {
  const c = document.createElement('canvas');
  c.width = v.videoWidth; c.height = v.videoHeight;
  const g = c.getContext('2d');
  g.drawImage(v, 0, 0);
  const d = g.getImageData(Math.floor(c.width * fx), Math.floor(c.height * fy), 1, 1).data;
  return [d[0], d[1], d[2]];
};
// Red, green, blue, grey quadrants (the fake camera's pattern).
const quadrants = (v) => [pixel(v, 0.25, 0.2), pixel(v, 0.75, 0.2), pixel(v, 0.25, 0.8), pixel(v, 0.75, 0.8)];
const near = (got, want, tol) => got.every((x, i) => Math.abs(x - want[i]) <= tol);
const pattern = (q, tol) => near(q[0], [255, 0, 0], tol) && near(q[1], [0, 255, 0], tol) && near(q[2], [0, 0, 255], tol) && near(q[3], [192, 192, 192], tol + 20);
const statsOf = async (pc, type, kind) => {
  let r = null;
  (await pc.getStats()).forEach((s) => { if (s.type === type && (!kind || s.kind === kind)) r = s; });
  return r;
};
(async () => {
  const md = navigator.mediaDevices;
  log.push('api ' + (typeof md.getUserMedia) + ' ' + md.getSupportedConstraints().width + ' ' + (md instanceof MediaDevices));
  let before = await md.enumerateDevices();
  log.push('before ' + before.map((d) => d.kind + ':' + (d.label === '') + ':' + (d.deviceId === '')).join(','));
  // Required constraints that cannot be met.
  try { await md.getUserMedia({ video: { deviceId: { exact: 'nope' } } }); log.push('exact ok?'); }
  catch (e) { log.push('overconstrained ' + e.name + ' ' + e.constraint); }
  try { await md.getUserMedia({}); } catch (e) { log.push('empty ' + e.name); }

  const stream = await md.getUserMedia({ audio: true, video: { width: 320, height: 240 } });
  const [vt] = stream.getVideoTracks();
  const [at] = stream.getAudioTracks();
  const s = vt.getSettings();
  log.push('tracks ' + stream.getTracks().length + ' ' + vt.label + ' ' + at.label + ' ' + vt.readyState + ' ' + vt.muted);
  log.push('settings ' + s.width + 'x' + s.height + ' ' + s.frameRate + ' ' + (s.deviceId.length === 64) + ' ' + at.getSettings().sampleRate + ' ' + at.getSettings().echoCancellation);
  log.push('caps ' + vt.getCapabilities().width.max + ' ' + JSON.stringify(vt.getConstraints()));
  let after = await md.enumerateDevices();
  log.push('after ' + after.filter((d) => d.kind !== 'audiooutput').map((d) => d.kind + ':' + d.label + ':' + (d.deviceId === s.deviceId || d.kind === 'audioinput')).join(','));

  // The preview.
  local.srcObject = stream;
  await until(() => local.videoWidth > 0 && local.readyState === 4, 'preview');
  await sleep(300);
  // drawImage draws nothing until the media process answered a frame
  // grab (bindings::media::video_frame): poll, as for the remote video.
  let pq = [];
  await until(() => { pq = quadrants(local); return pattern(pq, 12); }, 'preview pattern');
  log.push('preview ' + local.videoWidth + 'x' + local.videoHeight + ' ' + pattern(pq, 12) + ' ' + JSON.stringify(pq));

  // Loopback: pc1 sends the stream to pc2.
  const pc1 = new RTCPeerConnection(), pc2 = new RTCPeerConnection();
  pc1.onicecandidate = (e) => { if (e.candidate) pc2.addIceCandidate(e.candidate).catch(fail); };
  pc2.onicecandidate = (e) => { if (e.candidate) pc1.addIceCandidate(e.candidate).catch(fail); };
  let ontrack = 0;
  pc2.ontrack = (e) => { ontrack++; if (remote.srcObject !== e.streams[0]) remote.srcObject = e.streams[0]; };
  for (const t of stream.getTracks()) pc1.addTrack(t, stream);
  const offer = await pc1.createOffer();
  log.push('offer ' + /a=msid:\S+ \S+/.test(offer.sdp) + ' ' + /a=ssrc-group:FID \d+ \d+/.test(offer.sdp) + ' ' + /a=ssrc:\d+ cname:\S+/.test(offer.sdp) + ' ' + offer.sdp.includes('a=sendrecv'));
  await pc1.setLocalDescription(offer);
  await pc2.setRemoteDescription(offer);
  const answer = await pc2.createAnswer();
  await pc2.setLocalDescription(answer);
  await pc1.setRemoteDescription(answer);
  log.push('negotiated ' + ontrack + ' ' + (remote.srcObject.id === stream.id));
  await until(() => remote.videoWidth > 0 && !remote.paused && remote.readyState === 4, 'remote video');
  // Encoded frames are not exact: compare colours loosely, after the
  // encoder settled.
  let rq = [];
  await until(() => { rq = quadrants(remote); return pattern(rq, 40); }, 'remote pattern ' + JSON.stringify(rq));
  log.push('remote ' + remote.videoWidth + 'x' + remote.videoHeight + ' true');
  await until(async () => { const o = await statsOf(pc1, 'outbound-rtp', 'video'); return o && o.framesEncoded > 20 && o.packetsSent > 20; }, 'outbound stats');
  const ov = await statsOf(pc1, 'outbound-rtp', 'video');
  const oa = await statsOf(pc1, 'outbound-rtp', 'audio');
  const iv = await statsOf(pc2, 'inbound-rtp', 'video');
  const ms = await statsOf(pc1, 'media-source', 'video');
  log.push('stats ' + (ov.framesEncoded > 20) + ' ' + ov.encoderImplementation + ' ' + (oa.packetsSent > 10) + ' ' + (iv.framesDecoded > 10) + ' ' + (ms && ms.trackIdentifier === vt.id) + ' ' + ov.frameWidth);
  const sender = pc1.getSenders().find((x) => x.track === vt);
  const p = sender.getParameters();
  p.encodings[0].maxBitrate = 200000;
  await sender.setParameters(p);
  log.push('params ' + sender.getParameters().encodings[0].maxBitrate + ' ' + (sender.getParameters().rtcp.cname.length > 0));
  try { await sender.setParameters(p); } catch (e) { log.push('stale ' + e.name); }
  // replaceTrack with a clone keeps the call going.
  const clone = vt.clone();
  await sender.replaceTrack(clone);
  log.push('replaced ' + (sender.track === clone) + ' ' + clone.readyState);
  // Stopping every track of the camera ends its source.
  vt.stop();
  clone.stop();
  log.push('stopped ' + vt.readyState + ' ' + stream.active);
  finish();
})().catch(fail);
</script>"#;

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

fn server(page: &'static str) -> String {
    server_with(page, "")
}

/// A server of `page` at `/` and `frame` at `/frame`.
fn server_with(page: &'static str, frame: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { continue };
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
                let body = if head.starts_with("GET /frame") {
                    frame
                } else {
                    page
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    format!("http://{addr}")
}

/// The browser's part, for the test: grants (or denies) capture.
struct Tab {
    r: RendererHandle,
    host: MediaHost,
    broker: CaptureBroker,
    allow: bool,
    granted: Mutex<bool>,
    /// Source → session.
    sessions: Mutex<Vec<(u64, u64)>>,
}

const SALT: &[u8] = b"test salt";

fn tab(group: u64, allow: bool) -> Tab {
    let service = NetClient::launch_in_process(NetConfig::default()).expect("net");
    let lock = SiteLock::Site("http://127.0.0.1".into());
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
    let broker = CaptureBroker::new(
        Arc::new(|| ThreadLauncher::default().launch(ProcessKind::Utility, capture_process_main)),
        true,
    );
    Tab {
        r,
        host,
        broker,
        allow,
        granted: Mutex::new(false),
        sessions: Mutex::new(Vec::new()),
    }
}

impl Tab {
    fn handle(&self, m: FromRenderer) -> Option<String> {
        match m {
            FromRenderer::FrameReady { .. } => {
                let _ = self.r.frames().take();
            }
            FromRenderer::Media(req) => self.host.handle(req).expect("valid media request"),
            FromRenderer::Console { level, message } => eprintln!("console {level}: {message}"),
            FromRenderer::Title(t) => return Some(t),
            FromRenderer::PageRequest { id, request, .. } => match request {
                PageRequest::Media { origin, request } => {
                    let reply = if self.allow {
                        match open_tracks(
                            &self.broker,
                            &request,
                            SALT,
                            &origin,
                            Duration::from_secs(10),
                        ) {
                            Ok(opened) => {
                                *self.granted.lock().unwrap() = true;
                                let mut tracks = Vec::new();
                                for t in opened {
                                    self.sessions
                                        .lock()
                                        .unwrap()
                                        .push((t.track.source, t.session.session));
                                    self.host
                                        .add_capture_source(
                                            t.track.source,
                                            t.session.ring,
                                            t.session.layout,
                                        )
                                        .expect("source added");
                                    tracks.push(t.track);
                                }
                                Ok(tracks)
                            }
                            Err(e) => Err(e),
                        }
                    } else {
                        Err(CaptureError::denied())
                    };
                    self.r.send(ToRenderer::PageReply {
                        id,
                        reply: PageReply::Media(reply),
                    });
                }
                PageRequest::Devices { origin } => {
                    let g = *self.granted.lock().unwrap();
                    let list = page_devices(
                        &self.broker.devices(Duration::from_secs(5)),
                        SALT,
                        &origin,
                        g,
                        g,
                    );
                    self.r.send(ToRenderer::PageReply {
                        id,
                        reply: PageReply::Devices(list),
                    });
                }
                PageRequest::StopCapture { source } => {
                    let mut s = self.sessions.lock().unwrap();
                    if let Some(i) = s.iter().position(|(x, _)| *x == source) {
                        let (_, session) = s.remove(i);
                        self.broker.close(session);
                        self.host.remove_capture_source(source);
                    }
                }
                _ => {}
            },
            _ => {}
        }
        None
    }

    fn until(&self, what: &str, secs: u64, mut stop: impl FnMut(&str) -> bool) -> String {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for {what}");
            let Ok(Some(m)) = self.r.recv_timeout(left.min(Duration::from_millis(50))) else {
                continue;
            };
            if let Some(t) = self.handle(m)
                && stop(&t)
            {
                return t;
            }
        }
    }

    fn pump(&self, d: Duration) {
        let end = Instant::now() + d;
        while Instant::now() < end {
            if let Ok(Some(m)) = self.r.recv_timeout(Duration::from_millis(20)) {
                self.handle(m);
            }
        }
    }
}

#[test]
fn camera_and_microphone_go_through_a_loopback_call() {
    let group = 951;
    let base = server(PAGE);
    let t = tab(group, true);
    t.r.send(ToRenderer::Resize(VIEWPORT));
    t.r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: format!("{base}/"),
    });
    let title = t.until("the page", 150, |t| t.starts_with("done|"));
    let log: Vec<&str> = title.split('|').skip(1).collect();
    eprintln!("{log:#?}");
    assert!(!title.contains("FAIL"), "{title}");
    let at = |prefix: &str| -> &str {
        log.iter()
            .find(|l| l.starts_with(prefix))
            .copied()
            .unwrap_or_else(|| panic!("no '{prefix}' in {log:?}"))
    };
    assert_eq!(at("api "), "api function true true");
    assert_eq!(
        at("before "),
        "before audioinput:true:true,videoinput:true:true"
    );
    assert_eq!(
        at("overconstrained "),
        "overconstrained OverconstrainedError deviceId"
    );
    assert_eq!(at("empty "), "empty TypeError");
    assert_eq!(
        at("tracks "),
        "tracks 2 fake_device_0 Fake Default Audio Input live false"
    );
    assert_eq!(at("settings "), "settings 320x240 30 true 48000 true");
    assert_eq!(at("caps "), "caps 1920 {\"width\":320,\"height\":240}");
    assert_eq!(
        at("after "),
        "after audioinput:Fake Default Audio Input:true,videoinput:fake_device_0:true"
    );
    assert!(
        at("preview ").starts_with("preview 320x240 true"),
        "{log:?}"
    );
    assert_eq!(at("offer "), "offer true true true true");
    assert_eq!(at("negotiated "), "negotiated 2 true");
    assert_eq!(at("remote "), "remote 320x240 true");
    assert!(
        at("stats ").starts_with("stats true libvpx true true true 320"),
        "{log:?}"
    );
    assert_eq!(at("params "), "params 200000 true");
    assert_eq!(at("stale "), "stale InvalidModificationError");
    assert_eq!(at("replaced "), "replaced true live");
    assert_eq!(at("stopped "), "stopped ended true");
    // The remote audio (the fake tone) plays in the tab's group.
    let deadline = Instant::now() + Duration::from_secs(10);
    while audio().group_peak(group) < 0.1 && Instant::now() < deadline {
        t.pump(Duration::from_millis(50));
    }
    let peak = audio().group_peak(group);
    assert!(peak > 0.1 && peak < 0.5, "peak {peak}");
    // The camera's source ended (both tracks stopped): its session closed.
    t.pump(Duration::from_millis(300));
    assert_eq!(t.broker.sessions(), 1, "the microphone stays open");
    t.host.shutdown();
    t.broker.shutdown();
    let _ = t.r.shutdown();
}

const DENIED: &str = r#"<!doctype html><title>pending</title><script>
(async () => {
  try { await navigator.mediaDevices.getUserMedia({ video: true }); document.title = 'done|granted?'; }
  catch (e) { document.title = 'done|' + e.name + ' ' + e.message; }
})();
</script>"#;

#[test]
fn a_denied_request_rejects_like_chrome() {
    let base = server(DENIED);
    let t = tab(952, false);
    t.r.send(ToRenderer::Resize(VIEWPORT));
    t.r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: format!("{base}/"),
    });
    let title = t.until("the page", 60, |t| t.starts_with("done|"));
    assert_eq!(title, "done|NotAllowedError Permission denied");
    assert_eq!(t.broker.sessions(), 0);
    t.host.shutdown();
    t.broker.shutdown();
    let _ = t.r.shutdown();
}

const FRAMES: &str = r#"<!doctype html><title>pending</title><body><script>
const results = {};
addEventListener('message', (e) => {
  results[e.data.split(' ')[0]] = e.data;
  if (Object.keys(results).length === 2) document.title = 'done|' + results.plain + '|' + results.allowed;
});
const port = location.port;
for (const [name, allow] of [['plain', null], ['allowed', 'camera']]) {
  const f = document.createElement('iframe');
  if (allow) f.allow = allow;
  f.src = 'http://localhost:' + port + '/frame#' + name;
  document.body.appendChild(f);
}
</script>"#;

const FRAME: &str = r#"<!doctype html><script>
const name = location.hash.slice(1);
navigator.mediaDevices.getUserMedia({ video: true }).then(
  (s) => parent.postMessage(name + ' granted ' + s.getVideoTracks().length, '*'),
  (e) => parent.postMessage(name + ' ' + e.name + ' ' + e.message, '*'));
</script>"#;

#[test]
fn camera_policy_in_cross_origin_frames() {
    let base = server_with(FRAMES, FRAME);
    let t = tab(953, true);
    t.r.send(ToRenderer::Resize(VIEWPORT));
    t.r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: format!("{base}/"),
    });
    let title = t.until("the frames", 60, |t| t.starts_with("done|"));
    // Without `allow` the frame is refused before the browser hears of
    // it; with `allow="camera"` the request goes to the browser.
    assert_eq!(
        title,
        "done|plain NotAllowedError Permission denied|allowed granted 1"
    );
    t.host.shutdown();
    t.broker.shutdown();
    let _ = t.r.shutdown();
}
