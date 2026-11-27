//! Media Source Extensions in a renderer (milestone M3), end to end: a
//! local HTTP server serves media segments, the page fetches and appends
//! them, the media process (on a thread, with the decoders) parses and
//! plays them with the audio service's null sink. Segments are built at
//! test time with the test muxers from the decoders' conformance vectors
//! (8×8 VP9, 16×16 AV1, cycled at 30 fps) and the Opus packets of
//! `fixtures/tone.webm`, as the `<video>` tests do, and (milestone M4,
//! where the OS decodes H.264/AAC) from the samples of
//! `fixtures/h264-aac.mp4` (provenance in
//! `crates/engine/media/tests/fixtures/README.md`).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rustomium_ipc::{ProcessKind, ProcessLauncher, ThreadLauncher, Transport};
use rustomium_media::demux::testmux::{Mp4Writer, WebmWriter, split_webm};
use rustomium_media::demux::{self, TrackCodec, TrackInfo, TrackKind, VideoCodec};
use rustomium_media::{
    AudioConfig, AudioService, HostConfig, MediaHost, RendererPort, SinkChoice, media_process_main,
};
use rustomium_net::{NetClient, NetConfig, SiteLock};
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
const FRAME_US: i64 = 33_333;

fn manifest(rel: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn ivf(name: &str) -> Vec<Vec<u8>> {
    let bytes = manifest(&format!("../engine/media-native/tests/vectors/{name}"));
    let mut frames = Vec::new();
    let mut i = usize::from(u16::from_le_bytes([bytes[6], bytes[7]]));
    while i + 12 <= bytes.len() {
        let size = u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
        i += 12;
        frames.push(bytes[i..i + size].to_vec());
        i += size;
    }
    frames
}

/// `seconds` of 30 fps video cycling through a vector's frames: (track,
/// packets (pts, keyframe, data)).
fn video(
    codec: VideoCodec,
    vector: &str,
    size: u32,
    seconds: i64,
) -> (TrackInfo, Vec<(i64, bool, Vec<u8>)>) {
    let frames = ivf(vector);
    let n = seconds as usize * 30;
    let packets = (0..n)
        .map(|i| {
            let k = i % frames.len();
            (i as i64 * FRAME_US, k == 0, frames[k].clone())
        })
        .collect();
    (TrackInfo::video(1, codec, size, size), packets)
}

/// The tone's Opus packets repeated for `seconds`, as WebM segments.
fn opus_webm(seconds: i64) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut d = demux::open(Box::new(std::io::Cursor::new(manifest(
        "../engine/media/tests/fixtures/tone.webm",
    ))))
    .expect("tone.webm");
    let mut track = d.tracks()[0].clone();
    assert_eq!(track.codec, TrackCodec::Opus);
    track.id = 1;
    let mut tone = Vec::new();
    while let Some(p) = d.next_packet().unwrap() {
        tone.push(p);
    }
    let mut w = WebmWriter::new(&[track], 1_000_000);
    w.cluster_ms = 1000;
    for r in 0..seconds {
        for p in &tone {
            let pts = p.pts_us + r * 1_000_000;
            if pts < seconds * 1_000_000 {
                w.push(1, pts, true, &p.data);
            }
        }
    }
    split_webm(&w.finish())
}

fn vp9_webm(seconds: i64) -> (Vec<u8>, Vec<Vec<u8>>) {
    let (t, packets) = video(VideoCodec::Vp9, "vp90-2-02-size-08x08.ivf", 8, seconds);
    let mut w = WebmWriter::new(&[t], 1_000_000);
    for (pts, key, data) in &packets {
        w.push(1, *pts, *key, data);
    }
    split_webm(&w.finish())
}

/// The H.264 and AAC tracks of `fixtures/h264-aac.mp4` with their packets
/// in decode order (video: decode times are the sorted presentation
/// times, B-frames get composition offsets).
fn h264_aac() -> Vec<(TrackInfo, Vec<demux::Packet>)> {
    let mut d = demux::open(Box::new(std::io::Cursor::new(manifest(
        "../engine/media/tests/fixtures/h264-aac.mp4",
    ))))
    .expect("h264-aac.mp4");
    let tracks = d.tracks().to_vec();
    let mut packets: Vec<Vec<demux::Packet>> = vec![Vec::new(); tracks.len()];
    while let Some(p) = d.next_packet().unwrap() {
        let i = tracks.iter().position(|t| t.id == p.track).unwrap();
        packets[i].push(p);
    }
    tracks.into_iter().zip(packets).collect()
}

/// Fragmented MP4 of the fixture's tracks matching `kinds` (both: one
/// muxed buffer, as some HLS streams are), in 1 s segments; track ids
/// renumbered from 1. `shift_us` moves every time (a later part of a
/// stream).
fn h264_aac_fmp4(kinds: &[TrackKind], shift_us: i64) -> (Vec<u8>, Vec<Vec<u8>>) {
    let chosen: Vec<(TrackInfo, Vec<demux::Packet>)> = h264_aac()
        .into_iter()
        .filter(|(t, _)| kinds.contains(&t.kind))
        .enumerate()
        .map(|(i, (mut t, p))| {
            t.id = i as u64 + 1;
            (t, p)
        })
        .collect();
    let infos: Vec<TrackInfo> = chosen.iter().map(|(t, _)| t.clone()).collect();
    const SCALE: i64 = 90_000;
    let ticks = |us: i64| us * SCALE / 1_000_000;
    let mut w = Mp4Writer::new(&infos, SCALE as u32);
    // Samples interleaved by decode time.
    let mut all = Vec::new();
    for (t, packets) in &chosen {
        let mut sorted: Vec<i64> = packets.iter().map(|p| p.pts_us).collect();
        sorted.sort_unstable();
        for (p, dts) in packets.iter().zip(sorted) {
            all.push((dts + shift_us, p.pts_us + shift_us, t.id, p));
        }
    }
    all.sort_by_key(|(dts, _, id, _)| (*dts, *id));
    for (dts, pts, id, p) in all {
        let cts = (ticks(pts) - ticks(dts)) as i32;
        w.push_sample(id, ticks(dts), cts, p.keyframe, &p.data);
    }
    w.finish_fragmented(1_000_000)
}

fn av1_fmp4(seconds: i64) -> (Vec<u8>, Vec<Vec<u8>>) {
    let (t, packets) = video(VideoCodec::Av1, "av1-1-b8-01-size-16x16.ivf", 16, seconds);
    let mut w = Mp4Writer::new(&[t], 90_000);
    for (pts, key, data) in &packets {
        w.push(1, *pts, *key, data);
    }
    w.finish_fragmented(1_000_000)
}

/// The test page: `VTYPE` is the video buffer's type; `SEEK` makes it
/// append the first second only, seek to 2.2 s, check the element waits,
/// then append the rest.
const PAGE: &str = r#"<!doctype html><title>start</title><body><script>
const log = [];
const L = (s) => log.push(s);
const v = document.createElement('video');
v.muted = true;
document.body.appendChild(v);
for (const e of ['loadedmetadata', 'canplay', 'playing', 'seeking', 'seeked', 'ended', 'error']) {
  v.addEventListener(e, () => L('v:' + e));
}
const ms = new MediaSource();
L(ms.readyState);
ms.addEventListener('sourceopen', () => L('sourceopen'));
ms.addEventListener('sourceended', () => L('sourceended'));
const get = (u) => fetch(u).then((r) => r.arrayBuffer());
const app = (sb, buf) => new Promise((res) => {
  sb.addEventListener('updateend', res, { once: true });
  sb.appendBuffer(buf);
  if (!sb.updating) L('not updating');
});
const ranges = (tr) => Array.from({ length: tr.length }, (_, i) => tr.start(i).toFixed(1) + '-' + tr.end(i).toFixed(1)).join(' ');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
v.src = URL.createObjectURL(ms);
ms.addEventListener('sourceopen', async () => {
  try {
    const vsb = ms.addSourceBuffer(VTYPE);
    const asb = ATYPE ? ms.addSourceBuffer(ATYPE) : null;
    L('lists ' + ms.sourceBuffers.length + ms.activeSourceBuffers.length);
    await app(vsb, await get(VDIR + 'init'));
    if (asb) await app(asb, await get(ADIR + 'init'));
    const all = SEEK ? 1 : NV;
    for (let i = 0; i < all; i++) await app(vsb, await get(VDIR + i));
    if (SWITCH) {
      // A codec switch: the rest of the stream in another codec, one
      // second later.
      vsb.changeType(SWITCH);
      vsb.timestampOffset = SWITCH_AT;
      await app(vsb, await get(SWITCH_DIR + 'init'));
      for (let i = 0; i < SWITCH_N; i++) await app(vsb, await get(SWITCH_DIR + i));
    }
    for (let i = 0; i < (SEEK ? 1 : NA); i++) if (asb) await app(asb, await get(ADIR + i));
    L('buffered ' + ranges(v.buffered));
    if (SEEK) {
      v.currentTime = 2.2;
      await sleep(300);
      L('waiting ' + v.seeking + ' ' + v.readyState);
      for (let i = 1; i < NV; i++) await app(vsb, await get(VDIR + i));
      for (let i = 1; i < NA; i++) if (asb) await app(asb, await get(ADIR + i));
      L('buffered ' + ranges(v.buffered));
    }
    ms.endOfStream();
    L('duration ' + ms.duration.toFixed(1) + ' ' + v.duration.toFixed(1));
    await v.play();
  } catch (e) {
    document.title = 'fail|' + e + '|' + log.join(',');
  }
});
v.addEventListener('ended', () => {
  const q = v.getVideoPlaybackQuality();
  document.title = 'done|' + log.join(',') + '|' + [v.videoWidth, v.videoHeight, v.currentTime.toFixed(1), q.totalVideoFrames > 20, ms.readyState].join(',');
});
v.addEventListener('error', () => { document.title = 'fail|error ' + (v.error && v.error.message) + '|' + log.join(','); });
</script>"#;

/// The API surface checks, without playing.
const API_PAGE: &str = r#"<!doctype html><title>start</title><script>
(async () => {
  const out = [];
  const t = (s) => MediaSource.isTypeSupported(s);
  out.push([t('video/webm; codecs="vp09.00.51.08.01.01.01.01.00"'), t('video/mp4; codecs="av01.0.05M.08"'),
    t('audio/webm; codecs="opus"'), t('video/mp4; codecs="avc1.4d401e"'), t('audio/mp4; codecs="mp4a.40.2"'),
    MediaSource.canConstructInDedicatedWorker].join(' '));
  const v = document.createElement('video');
  out.push([v.canPlayType('video/webm; codecs="vp9, opus"'), v.canPlayType('video/mp4; codecs="avc1.42E01E"') === ''].join(' '));
  out.push([t('video/mp4; codecs="avc1.64001f,mp4a.40.2"'), t('video/mp4; codecs="avc1.6e0028"'), t('audio/mp4; codecs="mp4a.40.5"'),
    v.canPlayType('video/mp4; codecs="avc1.42E01E, mp4a.40.2"'), v.canPlayType('audio/mp4; codecs="mp4a.40.2"'),
    v.canPlayType('application/vnd.apple.mpegurl')].join(' '));
  const info = await navigator.mediaCapabilities.decodingInfo({ type: 'media-source',
    video: { contentType: 'video/webm; codecs="vp09.00.40.08"', width: 1920, height: 1080, bitrate: 4e6, framerate: 30 } });
  const big = await navigator.mediaCapabilities.decodingInfo({ type: 'media-source',
    video: { contentType: 'video/webm; codecs="vp09.00.51.08"', width: 3840, height: 2160, bitrate: 2e7, framerate: 60 } });
  const h264 = await navigator.mediaCapabilities.decodingInfo({ type: 'media-source',
    video: { contentType: 'video/mp4; codecs="avc1.4d401e"', width: 1280, height: 720, bitrate: 2e6, framerate: 30 } });
  out.push([info.supported, info.smooth, info.powerEfficient, big.supported, big.smooth, h264.supported].join(' '));
  let bad = 'none';
  try { await navigator.mediaCapabilities.decodingInfo({ type: 'bogus' }); } catch (e) { bad = e.name; }
  out.push(bad);
  const ms = new MediaSource();
  let closed = 'none';
  try { ms.addSourceBuffer('video/webm; codecs="vp9"'); } catch (e) { closed = e.name; }
  let unsupported = 'none';
  try { ms.addSourceBuffer('video/mp4; codecs="avc1.4d401e"'); } catch (e) { unsupported = e.name; }
  out.push(closed + ' ' + unsupported + ' ' + ms.readyState + ' ' + String(ms.duration));
  const url = URL.createObjectURL(ms);
  out.push(url.startsWith('blob:') + ' ' + document.pictureInPictureEnabled + ' ' + (typeof SourceBuffer.prototype.changeType));
  document.title = 'api|' + out.join('|');
})();
</script>"#;

const GC_PAGE: &str = r#"<!doctype html><title>start</title><script>
// Only the video and a SourceBuffer stay referenced by the page (the
// media source is reachable through them and the attachment).
window.keep = {};
(() => {
  const ms = new MediaSource();
  keep.v = document.createElement('video');
  keep.v.src = URL.createObjectURL(ms);
  ms.addEventListener('sourceopen', () => {
    keep.sb = ms.addSourceBuffer('video/webm; codecs="vp9"');
    setTimeout(step, 0);
  });
})();
let n = 0;
const step = () => {
  let junk = [];
  for (let i = 0; i < 200000; i++) junk.push({ a: i, b: [i, i + 1], c: 'x' + i });
  n++;
  if (n < 15) { setTimeout(step, 0); return; }
  fetch('/v/init').then((r) => r.arrayBuffer()).then((b) => {
    keep.sb.addEventListener('updateend', () => { document.title = 'gc|' + keep.sb.updating + ' ' + keep.v.readyState; });
    keep.sb.appendBuffer(b);
  }).catch((e) => { document.title = 'gc|' + e; });
};
</script>"#;

fn pages() -> Vec<(String, &'static str, Vec<u8>)> {
    let (vinit, vsegs) = vp9_webm(3);
    let (minit, msegs) = av1_fmp4(3);
    let (ainit, asegs) = opus_webm(3);
    let (hinit, hsegs) = h264_aac_fmp4(&[TrackKind::Video], 0);
    let (cinit, csegs) = h264_aac_fmp4(&[TrackKind::Audio], 0);
    let (xinit, xsegs) = h264_aac_fmp4(&[TrackKind::Video, TrackKind::Audio], 0);
    let (minit1, msegs1) = av1_fmp4(1);
    let opus = (r#"audio/webm; codecs="opus""#, "/a/", asegs.len());
    let page_with = |vtype: &str,
                     dir: &str,
                     seek: bool,
                     nv: usize,
                     audio: Option<(&str, &str, usize)>,
                     switch: Option<(&str, &str, f64, usize)>| {
        let (atype, adir, na) = audio.map_or(("null".to_owned(), "''".to_owned(), 0), |a| {
            (format!("'{}'", a.0), format!("'{}'", a.1), a.2)
        });
        let (stype, sdir, sat, sn) = switch
            .map_or(("null".to_owned(), "''".to_owned(), 0.0, 0), |s| {
                (format!("'{}'", s.0), format!("'{}'", s.1), s.2, s.3)
            });
        PAGE.replace("VTYPE", &format!("'{vtype}'"))
            .replace("VDIR", &format!("'{dir}'"))
            .replace("ATYPE", &atype)
            .replace("ADIR", &adir)
            .replace("SWITCH_DIR", &sdir)
            .replace("SWITCH_AT", &sat.to_string())
            .replace("SWITCH_N", &sn.to_string())
            .replace("SWITCH", &stype)
            .replace("SEEK", if seek { "true" } else { "false" })
            .replace("NV", &nv.to_string())
            .replace("NA", &na.to_string())
            .into_bytes()
    };
    let mut out = vec![
        (
            "/webm".to_owned(),
            "text/html",
            page_with(
                r#"video/webm; codecs="vp9""#,
                "/v/",
                false,
                vsegs.len(),
                Some(opus),
                None,
            ),
        ),
        (
            "/webm-seek".to_owned(),
            "text/html",
            page_with(
                r#"video/webm; codecs="vp9""#,
                "/v/",
                true,
                vsegs.len(),
                Some(opus),
                None,
            ),
        ),
        (
            "/mp4".to_owned(),
            "text/html",
            page_with(
                r#"video/mp4; codecs="av01.0.05M.08""#,
                "/m/",
                false,
                msegs.len(),
                Some(opus),
                None,
            ),
        ),
        (
            "/h264".to_owned(),
            "text/html",
            page_with(
                r#"video/mp4; codecs="avc1.64000b""#,
                "/h/",
                false,
                hsegs.len(),
                Some((r#"audio/mp4; codecs="mp4a.40.2""#, "/c/", csegs.len())),
                None,
            ),
        ),
        (
            "/muxed".to_owned(),
            "text/html",
            page_with(
                r#"video/mp4; codecs="avc1.64000b, mp4a.40.2""#,
                "/x/",
                false,
                xsegs.len(),
                None,
                None,
            ),
        ),
        (
            "/switch".to_owned(),
            "text/html",
            page_with(
                r#"video/mp4; codecs="av01.0.05M.08""#,
                "/m1/",
                false,
                msegs1.len(),
                Some(opus),
                Some((
                    r#"video/mp4; codecs="avc1.64000b""#,
                    "/h/",
                    1.0,
                    hsegs.len(),
                )),
            ),
        ),
        ("/api".to_owned(), "text/html", API_PAGE.as_bytes().to_vec()),
        ("/h/init".to_owned(), "video/mp4", hinit),
        ("/c/init".to_owned(), "audio/mp4", cinit),
        ("/x/init".to_owned(), "video/mp4", xinit),
        ("/m1/init".to_owned(), "video/mp4", minit1),
        ("/gc".to_owned(), "text/html", GC_PAGE.as_bytes().to_vec()),
        ("/v/init".to_owned(), "video/webm", vinit),
        ("/m/init".to_owned(), "video/mp4", minit),
        ("/a/init".to_owned(), "audio/webm", ainit),
    ];
    for (i, s) in vsegs.into_iter().enumerate() {
        out.push((format!("/v/{i}"), "video/webm", s));
    }
    for (i, s) in msegs.into_iter().enumerate() {
        out.push((format!("/m/{i}"), "video/mp4", s));
    }
    for (i, s) in asegs.into_iter().enumerate() {
        out.push((format!("/a/{i}"), "audio/webm", s));
    }
    for (dir, segs) in [("h", hsegs), ("c", csegs), ("x", xsegs), ("m1", msegs1)] {
        for (i, s) in segs.into_iter().enumerate() {
            out.push((format!("/{dir}/{i}"), "video/mp4", s));
        }
    }
    out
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
        Arc::new(|| ThreadLauncher::default().launch(ProcessKind::Utility, media_process_main)),
        Some(net),
        port,
        Some(Arc::new(audio)),
    );
    Tab { r, host }
}

impl Tab {
    /// Loads `url` and handles messages until a title starting with one of
    /// `prefixes` arrives.
    fn run(&self, url: &str, prefixes: &[&str]) -> String {
        self.r.send(ToRenderer::Resize(VIEWPORT));
        self.r.send(ToRenderer::Navigate {
            id: NavigationId(1),
            url: url.into(),
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out on {url}");
            let Ok(Some(m)) = self.r.recv_timeout(left) else {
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
                FromRenderer::Title(t) if prefixes.iter().any(|p| t.starts_with(p)) => return t,
                _ => {}
            }
        }
    }
}

#[test]
fn api_surface_is_honest() {
    let base = server();
    let t = tab();
    let title = t.run(&format!("{base}/api"), &["api|"]);
    let parts: Vec<&str> = title.split('|').collect();
    // H.264 and AAC where the OS decodes them (M4), never High 10 or
    // native HLS.
    let os = rustomium_media::caps::os_codecs();
    assert_eq!(
        parts[1],
        format!("true true true {} {} false", os.h264, os.aac),
        "{title}"
    );
    assert_eq!(parts[2], format!("probably {}", !os.h264), "{title}");
    let both = if os.h264 && os.aac { "probably" } else { "" };
    let aac = if os.aac { "probably" } else { "" };
    assert_eq!(
        parts[3],
        // (`document.title` collapses the spaces of empty answers.)
        format!("{} false {} {both} {aac} ", os.h264 && os.aac, os.aac)
            .split(' ')
            .filter(|w| !w.is_empty())
            .chain([""])
            .collect::<Vec<_>>()
            .join(" "),
        "{title}"
    );
    // 1080p30 VP9 is smooth (software), 4K60 is not.
    assert_eq!(
        parts[4],
        format!("true true false true false {}", os.h264),
        "{title}"
    );
    assert_eq!(parts[5], "TypeError", "{title}");
    // A supported type on a closed media source: InvalidStateError.
    let unsupported = if os.h264 {
        "InvalidStateError"
    } else {
        "NotSupportedError"
    };
    assert_eq!(
        parts[6],
        format!("InvalidStateError {unsupported} closed NaN"),
        "{title}"
    );
    assert_eq!(parts[7], "true false function", "{title}");
    t.host.shutdown();
}

fn check_played(title: &str) {
    assert!(title.starts_with("done|"), "{title}");
    let parts: Vec<&str> = title.split('|').collect();
    let log: Vec<&str> = parts[1].split(',').collect();
    let pos = |e: &str| {
        log.iter()
            .position(|x| x.starts_with(e))
            .unwrap_or_else(|| panic!("no {e} in {log:?}"))
    };
    assert_eq!(log[0], "closed", "{log:?}");
    assert!(pos("sourceopen") < pos("lists 22"), "{log:?}");
    assert!(pos("lists") < pos("v:loadedmetadata"), "{log:?}");
    assert!(pos("v:loadedmetadata") < pos("v:canplay"), "{log:?}");
    assert!(pos("sourceended") < pos("v:ended"), "{log:?}");
    assert!(pos("v:playing") < pos("v:ended"), "{log:?}");
    assert!(
        !log.iter().any(|e| e.starts_with("not updating")),
        "{log:?}"
    );
    // The whole 3 s buffered as one range; the duration from the media.
    assert!(log.contains(&"buffered 0.0-3.0"), "{log:?}");
    // (The element's duration follows asynchronously, from the media process.)
    assert!(
        log.iter().any(|e| e.starts_with("duration 3.0 ")),
        "{log:?}"
    );
    let state: Vec<&str> = parts[2].split(',').collect();
    assert_eq!(state[2..], ["3.0", "true", "ended"], "{title}");
}

#[test]
fn webm_vp9_and_opus_play_through_media_source() {
    let base = server();
    let t = tab();
    let title = t.run(&format!("{base}/webm"), &["done|", "fail|"]);
    check_played(&title);
    assert!(title.ends_with("|8,8,3.0,true,ended"), "{title}");
    t.host.shutdown();
}

#[test]
fn fragmented_mp4_av1_plays_through_media_source() {
    let base = server();
    let t = tab();
    let title = t.run(&format!("{base}/mp4"), &["done|", "fail|"]);
    check_played(&title);
    assert!(title.ends_with("|16,16,3.0,true,ended"), "{title}");
    t.host.shutdown();
}

#[test]
fn seeking_into_unbuffered_media_waits_for_appends() {
    let base = server();
    let t = tab();
    let title = t.run(&format!("{base}/webm-seek"), &["done|", "fail|"]);
    assert!(title.starts_with("done|"), "{title}");
    let log: Vec<&str> = title.split('|').nth(1).unwrap().split(',').collect();
    // Seeking to 2.2 s with only the first second buffered: still seeking
    // at HAVE_METADATA until the rest is appended.
    assert!(log.contains(&"waiting true 1"), "{log:?}");
    let seeking = log.iter().position(|e| *e == "v:seeking").expect("seeking");
    let seeked = log.iter().position(|e| *e == "v:seeked").expect("seeked");
    let waiting = log.iter().position(|e| e.starts_with("waiting")).unwrap();
    assert!(seeking < waiting && waiting < seeked, "{log:?}");
    t.host.shutdown();
}

#[test]
fn media_sources_survive_garbage_collection() {
    let base = server();
    let t = tab();
    let title = t.run(&format!("{base}/gc"), &["gc|"]);
    assert_eq!(title, "gc|false 0");
    t.host.shutdown();
}

/// H.264 video and AAC audio in separate source buffers (dash.js, Shaka,
/// hls.js with alternate audio): fragmented MP4 from the fixture's samples.
#[test]
fn fragmented_mp4_h264_and_aac_play_through_media_source() {
    let os = rustomium_media::caps::os_codecs();
    if !(os.h264 && os.aac) {
        return;
    }
    let base = server();
    let t = tab();
    let title = t.run(&format!("{base}/h264"), &["done|", "fail|"]);
    assert!(title.starts_with("done|"), "{title}");
    let log: Vec<&str> = title.split('|').nth(1).unwrap().split(',').collect();
    assert!(log.contains(&"lists 22"), "{log:?}");
    assert!(
        log.iter().any(|e| e.starts_with("buffered 0.0-2.0")),
        "{log:?}"
    );
    assert!(title.ends_with("|176,100,2.0,true,ended"), "{title}");
    t.host.shutdown();
}

/// One source buffer with both tracks (muxed HLS streams through hls.js).
#[test]
fn muxed_h264_aac_plays_through_one_source_buffer() {
    let os = rustomium_media::caps::os_codecs();
    if !(os.h264 && os.aac) {
        return;
    }
    let base = server();
    let t = tab();
    let title = t.run(&format!("{base}/muxed"), &["done|", "fail|"]);
    assert!(title.starts_with("done|"), "{title}");
    let log: Vec<&str> = title.split('|').nth(1).unwrap().split(',').collect();
    assert!(log.contains(&"lists 11"), "{log:?}");
    assert!(title.ends_with("|176,100,2.0,true,ended"), "{title}");
    t.host.shutdown();
}

/// `changeType()` from AV1 to H.264 in the middle of a stream: the video
/// decoder is replaced at the new initialization segment and playback goes
/// on to the end at the new size.
#[test]
fn change_type_switches_from_av1_to_h264() {
    if !rustomium_media::caps::os_codecs().h264 {
        return;
    }
    let base = server();
    let t = tab();
    let title = t.run(&format!("{base}/switch"), &["done|", "fail|"]);
    assert!(title.starts_with("done|"), "{title}");
    let log: Vec<&str> = title.split('|').nth(1).unwrap().split(',').collect();
    // The fixture's first frame is at 33 ms (B-frames, no edit list): a
    // small gap at the switch, which playback crosses.
    assert!(
        log.iter()
            .any(|e| e.starts_with("buffered 0.0-") && e.ends_with("-3.0")),
        "{log:?}"
    );
    assert!(title.ends_with("|176,100,3.0,true,ended"), "{title}");
    t.host.shutdown();
}
