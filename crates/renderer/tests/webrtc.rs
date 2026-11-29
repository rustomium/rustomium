//! WebRTC in a real renderer with the network service in process: the
//! loopback case (two `RTCPeerConnection`s of one page exchange
//! descriptions and candidates and talk over data channels, with real ICE,
//! DTLS and SCTP on loopback UDP), the Kasada-style probe (a data channel,
//! `createOffer`, `setLocalDescription`, reading `localDescription.sdp`) and
//! the privacy rule that host candidates are mDNS names.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererHandle, RendererOptions, Viewport, load_blocking,
    spawn_renderer,
};

const VIEWPORT: Viewport = Viewport {
    width: 400.0,
    height: 300.0,
    scale: 1.0,
    dark: false,
};

const PAGE: &str = r#"<!doctype html><title>pending</title><script>
const log = [];
const finish = () => { document.title = 'done: ' + log.join(' | '); };
const fail = (e) => { log.push('FAIL ' + (e && e.name) + ' ' + (e && e.message)); finish(); };
(async () => {
  // The Kasada probe.
  const probe = new RTCPeerConnection();
  probe.createDataChannel('');
  const offer = await probe.createOffer();
  await probe.setLocalDescription(offer);
  const sdp = probe.localDescription.sdp;
  log.push('probe ' + probe.localDescription.type + ' ' + sdp.includes('m=application 9 UDP/DTLS/SCTP webrtc-datachannel') + ' ' + /a=fingerprint:sha-256 ([0-9A-F]{2}:){31}[0-9A-F]{2}/.test(sdp));
  const av = await new RTCPeerConnection().createOffer({ offerToReceiveAudio: true, offerToReceiveVideo: true });
  log.push('codecs ' + av.sdp.includes('a=rtpmap:111 opus/48000/2') + ' ' + av.sdp.includes('a=rtpmap:96 VP8/90000') + ' ' + av.sdp.includes('a=rtpmap:45 AV1/90000'));
  probe.close();

  // negotiationneeded fires once the page yields.
  const nn = new RTCPeerConnection();
  const fired = new Promise((r) => { nn.onnegotiationneeded = () => r('fired'); });
  nn.createDataChannel('x');
  log.push('negotiationneeded ' + await fired);
  nn.close();

  // Loopback.
  const a = new RTCPeerConnection(), b = new RTCPeerConnection();
  const candidates = [];
  a.onicecandidate = (e) => { if (e.candidate) { candidates.push(e.candidate.candidate); b.addIceCandidate(e.candidate).catch(fail); } };
  b.onicecandidate = (e) => { if (e.candidate) a.addIceCandidate(e.candidate).catch(fail); };
  const states = [];
  a.onconnectionstatechange = () => states.push(a.connectionState);
  const chat = a.createDataChannel('chat');
  const neg = a.createDataChannel('neg', { negotiated: true, id: 5, ordered: false, maxRetransmits: 0 });
  const negB = b.createDataChannel('neg', { negotiated: true, id: 5, ordered: false, maxRetransmits: 0 });
  let needed = 0;
  a.onnegotiationneeded = () => needed++;
  const opened = new Promise((r) => { chat.onopen = r; });
  const remote = new Promise((r) => { b.ondatachannel = (e) => r(e.channel); });
  await a.setLocalDescription();
  log.push('signaling ' + a.signalingState + ' gathering ' + a.iceGatheringState);
  await b.setRemoteDescription(a.localDescription);
  await b.setLocalDescription();
  await a.setRemoteDescription(b.localDescription);
  log.push('stable ' + a.signalingState + ' ' + b.signalingState + ' needed ' + needed);
  await opened;
  const bc = await remote;
  log.push('open ' + chat.readyState + ' ' + bc.label + ' id ' + (chat.id === bc.id) + ' sctp ' + a.sctp.state + ' ' + a.sctp.maxMessageSize);
  const got = [];
  const done = new Promise((r) => {
    bc.onmessage = (e) => {
      got.push(typeof e.data === 'string' ? '<' + e.data + '>' : '[' + new Uint8Array(e.data).join(',') + ']');
      if (got.length === 4) r();
    };
  });
  chat.send('hello');
  chat.send(new Uint8Array([1, 2, 3]));
  chat.send(new Blob(['blob']));
  chat.send('');
  await done;
  log.push('b got ' + got.join(' '));
  const back = new Promise((r) => { chat.onmessage = (e) => r(e.data); });
  bc.send('pong');
  log.push('a got ' + await back);
  const negGot = new Promise((r) => { neg.onmessage = (e) => r(new Uint8Array(e.data).length); });
  negB.send(new ArrayBuffer(1000));
  log.push('negotiated ' + neg.id + ' ' + await negGot);
  const bigGot = new Promise((r) => { chat.onmessage = (e) => r(e.data.byteLength); });
  bc.send(new ArrayBuffer(200000));
  log.push('big ' + await bigGot);
  try { chat.send('x'.repeat(300000)); } catch (e) { log.push('too big ' + e.name); }
  log.push('mdns ' + (candidates.length > 0 && candidates.every((c) => / [0-9a-f-]{36}\.local \d+ typ host/.test(c))));
  log.push('states ' + states.join(','));
  const stats = await a.getStats();
  const types = []; stats.forEach((s) => types.push(s.type));
  log.push('stats ' + types.includes('peer-connection') + ' ' + types.includes('data-channel') + ' ' + types.includes('transport'));
  const closed = new Promise((r) => { bc.onclose = r; });
  chat.close();
  await closed;
  log.push('closed ' + chat.readyState + ' ' + bc.readyState);
  a.close();
  log.push('pc closed ' + a.signalingState + ' ' + a.connectionState);
  finish();
})().catch(fail);
</script>"#;

fn wait_for_done(r: &RendererHandle, title: String) -> String {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut title = title;
    while !title.starts_with("done: ") {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "timed out; title: {title}");
        if let Ok(Some(FromRenderer::Title(t))) = r.recv_timeout(left) {
            title = t;
        }
    }
    title
}

#[test]
fn loopback_peer_connections_exchange_data() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{PAGE}",
                PAGE.len()
            );
        }
    });
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    let r = spawn_renderer(
        &ThreadLauncher {
            transport: Transport::InProcessSerialized,
        },
        net,
        RendererOptions {
            system_fonts: false,
            ..RendererOptions::default()
        },
        None,
    )
    .expect("renderer");
    let out = load_blocking(
        &r,
        NavigationId(1),
        &format!("http://127.0.0.1:{port}/"),
        VIEWPORT,
        Duration::from_secs(60),
    );
    assert!(out.complete);
    let title = wait_for_done(&r, out.title);
    let log: Vec<&str> = title["done: ".len()..].split(" | ").collect();
    let expected = [
        "probe offer true true",
        "codecs true true true",
        "negotiationneeded fired",
        "signaling have-local-offer gathering gathering",
        "stable stable stable needed 0",
        "open open chat id true sctp connected 262144",
        "b got <hello> [1,2,3] [98,108,111,98] <>",
        "a got pong",
        "negotiated 5 1000",
        "big 200000",
        "too big TypeError",
        "mdns true",
        "states connecting,connected",
        "stats true true true",
        "closed closed closed",
        "pc closed closed closed",
    ];
    assert_eq!(log, expected, "{title}");
    let _ = r.shutdown();
}
