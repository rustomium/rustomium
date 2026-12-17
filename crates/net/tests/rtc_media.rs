//! Receiving media (WebRTC v2) in the network service: a str0m peer of the
//! test's own sends Opus, VP8 (a libvpx conformance vector) and H.264 over
//! loopback UDP to a peer connection of the service, which depacketizes the
//! frames and forwards them to a subscriber on a second connection with the
//! same site lock (the media process's, in the browser). Checks: frames
//! arrive byte-exact with key frame flags and RTP times, through packet
//! loss (NACK and RTX), the renderer hears `Flowing` and `Sources`, a
//! subscriber's key frame request reaches the sender as a PLI, `inbound-rtp`
//! statistics count, and a token is useless to another site.

#![cfg(feature = "webrtc")]

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rustomium_net::rtc_protocol::{
    CandidateKind, FrameCodec, MediaCodec, MediaFrame, MediaKind, MediaSection, RemoteCandidate,
    RemoteParams, RtcCommand, RtcEvent, TrackToken,
};
use rustomium_net::{NetClient, NetConfig, RtcHandle, SiteLock};
use rustomium_url::Url;
use str0m::format::{Codec, CodecConfig, CodecSpec, FormatParams, PayloadParams};
use str0m::media::{Frequency, MediaKind as SMediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::rtp::{Extension, ExtensionMap};
use str0m::{Candidate, Event, IceCreds, Input, Output, Rtc, RtcConfig};

fn renderer(service: &NetClient, url: &str) -> NetClient {
    service
        .connect(SiteLock::for_url(&Url::parse(url).unwrap()))
        .unwrap()
        .1
}

/// The address a socket of the service binds (the default-route IPv4
/// address, or loopback without a network).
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

/// The VP8 conformance vector's frames (IVF).
fn vp8_frames() -> Vec<Vec<u8>> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../engine/media-native/tests/vectors/vp80-00-comprehensive-001.ivf"
    );
    let ivf = std::fs::read(path).unwrap();
    assert_eq!(&ivf[..4], b"DKIF");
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

/// H.264 access units in Annex B: SPS + PPS + IDR, then non-IDR slices
/// (synthetic payloads: only the NAL headers matter to RTP).
fn h264_units() -> Vec<Vec<u8>> {
    let nal = |header: u8, len: usize, seed: u8| {
        let mut v = vec![0, 0, 0, 1, header];
        v.extend((0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) | 1));
        v
    };
    let mut idr = nal(0x67, 12, 1);
    idr.extend(nal(0x68, 4, 2));
    idr.extend(nal(0x65, 3000, 3));
    let mut out = vec![idr];
    for i in 0..5u8 {
        out.push(nal(0x41, 800 + usize::from(i) * 100, 10 + i));
    }
    out
}

const OPUS: u8 = 111;
const VP8: u8 = 96;
const VP8_RTX: u8 = 97;
const H264: u8 = 102;
const H264_RTX: u8 = 103;

fn sections() -> Vec<MediaSection> {
    let codec =
        |pt, name: &str, clock, channels, fmtp: Option<&str>, rtx, fb: &[&str]| MediaCodec {
            pt,
            name: name.into(),
            clock,
            channels,
            fmtp: fmtp.map(Into::into),
            rtx,
            red: None,
            feedback: fb.iter().map(|s| s.to_string()).collect(),
        };
    let exts = |audio: bool| {
        let mut v = vec![
            (
                2,
                "http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time".to_string(),
            ),
            (
                3,
                "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01"
                    .to_string(),
            ),
            (4, "urn:ietf:params:rtp-hdrext:sdes:mid".to_string()),
        ];
        if audio {
            v.insert(
                0,
                (1, "urn:ietf:params:rtp-hdrext:ssrc-audio-level".to_string()),
            );
        }
        v
    };
    let video_fb = ["goog-remb", "transport-cc", "ccm fir", "nack", "nack pli"];
    vec![
        MediaSection {
            mid: "0".into(),
            kind: MediaKind::Audio,
            receive: true,
            codecs: vec![codec(
                OPUS,
                "opus",
                48_000,
                Some(2),
                Some("minptime=10;useinbandfec=1"),
                None,
                &["transport-cc"],
            )],
            extensions: exts(true),
            ssrcs: vec![(1111, None)],
            send: None,
        },
        MediaSection {
            mid: "1".into(),
            kind: MediaKind::Video,
            receive: true,
            codecs: vec![codec(
                VP8,
                "VP8",
                90_000,
                None,
                None,
                Some(VP8_RTX),
                &video_fb,
            )],
            extensions: exts(false),
            ssrcs: vec![(2222, Some(2223))],
            send: None,
        },
        MediaSection {
            mid: "2".into(),
            kind: MediaKind::Video,
            receive: true,
            codecs: vec![codec(
                H264,
                "H264",
                90_000,
                None,
                Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"),
                Some(H264_RTX),
                &video_fb,
            )],
            extensions: exts(false),
            // Not announced: mapped by the mid header extension.
            ssrcs: Vec::new(),
            send: None,
        },
    ]
}

/// The sending peer: str0m on a UDP socket of its own.
struct TestPeer {
    rtc: Rtc,
    sock: UdpSocket,
    local: SocketAddr,
    /// Video RTP packets to drop once (by sequence number index).
    drop_every: usize,
    sent_rtp: usize,
    dropped: usize,
    keyframe_requests: usize,
}

/// The next datagram within `wait`. (The socket does not block: on Windows
/// a datagram that arrives as a blocking read times out can be lost.)
fn receive(sock: &UdpSocket, buf: &mut [u8], wait: Duration) -> Option<(usize, SocketAddr)> {
    let end = Instant::now() + wait;
    loop {
        if let Ok(r) = sock.recv_from(buf) {
            return Some(r);
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

impl TestPeer {
    fn new() -> (TestPeer, IceCreds, Vec<u8>) {
        let (cert, fingerprint) = rustomium_net::rtc_test_support::certificate();
        let creds = IceCreds {
            ufrag: "tEsT".into(),
            pass: "abcdefghijklmnopqrstuvwx".into(),
        };
        let mut rtc = RtcConfig::new()
            .set_crypto_provider(rustomium_net::rtc_test_support::crypto_provider())
            .set_dtls_cert(cert)
            .set_local_ice_credentials(creds.clone())
            .build(Instant::now());
        let sock = UdpSocket::bind((local_ip(), 0)).unwrap();
        sock.set_nonblocking(true).unwrap();
        let local = sock.local_addr().unwrap();
        rtc.add_local_candidate(Candidate::host(local, "udp").unwrap());
        // Media: the same payload types and extension ids as the service.
        let mut config = CodecConfig::empty();
        let spec = |codec, clock, channels, format| CodecSpec {
            codec,
            clock_rate: clock,
            channels,
            format,
        };
        let params = vec![
            PayloadParams::new(
                OPUS.into(),
                None,
                spec(
                    Codec::Opus,
                    Frequency::FORTY_EIGHT_KHZ,
                    Some(2),
                    FormatParams::default(),
                ),
            ),
            PayloadParams::new(
                VP8.into(),
                Some(VP8_RTX.into()),
                spec(
                    Codec::Vp8,
                    Frequency::NINETY_KHZ,
                    None,
                    FormatParams::default(),
                ),
            ),
            PayloadParams::new(
                H264.into(),
                Some(H264_RTX.into()),
                spec(
                    Codec::H264,
                    Frequency::NINETY_KHZ,
                    None,
                    FormatParams::parse_line(
                        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f",
                    ),
                ),
            ),
        ];
        let _ = &mut config;
        let mut api = rtc.direct_api();
        api.set_codec_config(CodecConfig::new_from_payload_params(params));
        let mut exts = ExtensionMap::empty();
        exts.set(1, Extension::AudioLevel);
        exts.set(2, Extension::AbsoluteSendTime);
        exts.set(3, Extension::TransportSequenceNumber);
        exts.set(4, Extension::RtpMid);
        api.set_extension_map(exts);
        for (mid, kind, pt, ssrc, rtx) in [
            ("0", SMediaKind::Audio, OPUS, 1111u32, None),
            ("1", SMediaKind::Video, VP8, 2222, Some(2223u32)),
            ("2", SMediaKind::Video, H264, 3333, Some(3334)),
        ] {
            let mid: Mid = mid.into();
            api.declare_media(mid, kind);
            api.set_remote_pts(mid, vec![pt.into()]);
            // Every lost packet is sent again: by default str0m drops the
            // resends above 15 % of the bytes sent, about what the test
            // loses, and the frame never arrives.
            api.declare_stream_tx(ssrc.into(), rtx.map(Into::into), mid, None)
                .set_rtx_cache(1024, Duration::from_secs(3), None);
        }
        (
            TestPeer {
                rtc,
                sock,
                local,
                drop_every: 0,
                sent_rtp: 0,
                dropped: 0,
                keyframe_requests: 0,
            },
            creds,
            fingerprint,
        )
    }

    /// Runs str0m until `until`.
    fn pump(&mut self, until: Instant) {
        let mut buf = vec![0u8; 2048];
        loop {
            match self.rtc.poll_output().unwrap() {
                Output::Transmit(t) => {
                    let b = &t.contents;
                    // An SRTP packet (not RTCP: payload types 64..=95 after
                    // the marker bit) of the video streams.
                    let rtp = b.len() > 12
                        && (128..192).contains(&b[0])
                        && !(64..96).contains(&(b[1] & 0x7f));
                    if rtp && b[1] & 0x7f != OPUS {
                        self.sent_rtp += 1;
                        if self.drop_every > 0 && self.sent_rtp.is_multiple_of(self.drop_every) {
                            self.dropped += 1;
                            continue;
                        }
                    }
                    let _ = self.sock.send_to(b, t.destination);
                }
                Output::Event(e) => {
                    if let Event::KeyframeRequest(_) = e {
                        self.keyframe_requests += 1;
                    }
                }
                Output::Timeout(t) => {
                    let now = Instant::now();
                    if now >= until {
                        return;
                    }
                    let wait = t.min(until).saturating_duration_since(now);
                    match receive(&self.sock, &mut buf, wait) {
                        Some((n, from)) => {
                            if let Ok(r) = Receive::new(Protocol::Udp, from, self.local, &buf[..n])
                            {
                                self.rtc
                                    .handle_input(Input::Receive(Instant::now(), r))
                                    .unwrap();
                            }
                        }
                        None => {
                            self.rtc
                                .handle_input(Input::Timeout(Instant::now()))
                                .unwrap();
                        }
                    }
                }
            }
        }
    }

    fn write(&mut self, mid: &str, pt: u8, rtp: u64, clock: Frequency, data: &[u8]) {
        let w = self.rtc.writer(mid.into()).expect("writer");
        w.write(
            pt.into(),
            Instant::now(),
            MediaTime::new(rtp, clock),
            data.to_vec(),
        )
        .unwrap();
    }
}

struct Events(mpsc::Receiver<RtcEvent>);

impl Events {
    #[track_caller]
    fn wait<T>(&self, peer: &mut TestPeer, mut f: impl FnMut(&RtcEvent) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            while let Ok(e) = self.0.try_recv() {
                if let Some(t) = f(&e) {
                    return t;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out at {}",
                std::panic::Location::caller()
            );
            peer.pump(Instant::now() + Duration::from_millis(10));
        }
    }
}

fn open(client: &NetClient) -> (RtcHandle, Events) {
    let (tx, rx) = mpsc::channel();
    let handle = client.open_rtc(
        std::sync::Arc::new(move |e| {
            let _ = tx.send(e);
        }),
        false,
    );
    (handle, Events(rx))
}

#[test]
fn frames_reach_a_subscriber_of_the_same_site() {
    let service = NetClient::launch_in_process(NetConfig::default()).unwrap();
    let r = renderer(&service, "https://a.test/");
    // The media process's connection: the renderer's lock.
    let m = renderer(&service, "https://a.test/");
    let other = renderer(&service, "https://b.test/");

    let (pc, events) = open(&r);
    pc.send(RtcCommand::Create(Box::default()));
    let (mut peer, creds, fingerprint) = TestPeer::new();
    let (ufrag, pwd, our_fp) = events.wait(&mut peer, |e| match e {
        RtcEvent::Created {
            ufrag,
            pwd,
            fingerprint,
        } => Some((ufrag.clone(), pwd.clone(), fingerprint.clone())),
        _ => None,
    });
    pc.send(RtcCommand::Gather);
    // The service answers: ICE controlled, DTLS client.
    pc.send(RtcCommand::SetRemote(Box::new(RemoteParams {
        ufrag: creds.ufrag.clone(),
        pwd: creds.pass.clone(),
        fingerprint_algorithm: "sha-256".into(),
        fingerprint,
        dtls_client: true,
        ice_controlling: false,
        ice_lite: false,
        sctp_port: None,
        max_message_size: 0,
    })));
    pc.send(RtcCommand::AddCandidate(Box::new(RemoteCandidate {
        address: peer.local.ip().to_string(),
        port: peer.local.port(),
        tcp: false,
        kind: CandidateKind::Host,
        priority: 2_130_706_431,
        component: 1,
    })));
    pc.send(RtcCommand::SetMedia(sections()));
    {
        let mut api = peer.rtc.direct_api();
        api.set_ice_controlling(true);
        api.set_remote_ice_credentials(IceCreds { ufrag, pass: pwd });
        api.set_remote_fingerprint(str0m::config::Fingerprint {
            hash_func: "sha-256".into(),
            bytes: our_fp,
        });
        api.start_dtls(false).unwrap();
    }
    let mut tokens: Vec<(String, TrackToken)> = Vec::new();
    while tokens.len() < 3 {
        let t = events.wait(&mut peer, |e| match e {
            RtcEvent::Receiver { mid, token } => Some((mid.clone(), *token)),
            _ => None,
        });
        tokens.push(t);
    }
    tokens.sort_by(|a, b| a.0.cmp(&b.0));
    events.wait(&mut peer, |e| {
        matches!(e, RtcEvent::Connected).then_some(())
    });

    // Another site cannot use a token.
    let (foreign, fe) = open(&other);
    foreign.send(RtcCommand::Subscribe { token: tokens[1].1 });
    fe.wait(&mut peer, |e| {
        matches!(e, RtcEvent::Closed { error: Some(_) }).then_some(())
    });

    // Subscribers on the media connection.
    let mut subs = Vec::new();
    for (i, (_, token)) in tokens.iter().enumerate() {
        let (h, ev) = open(&m);
        h.send(RtcCommand::Subscribe { token: *token });
        let kind = ev.wait(&mut peer, |e| match e {
            RtcEvent::Subscribed { kind } => Some(*kind),
            RtcEvent::Closed { error } => panic!("subscription {i} refused: {error:?}"),
            _ => None,
        });
        assert_eq!(
            kind,
            if i == 0 {
                MediaKind::Audio
            } else {
                MediaKind::Video
            }
        );
        subs.push((h, ev));
    }

    // Send: 25 Opus packets, VP8 frames (every 7th RTP video packet is
    // lost once, NACK + RTX repair it), H.264 access units.
    peer.drop_every = 7;
    let vp8 = vp8_frames();
    let h264 = h264_units();
    let opus: Vec<Vec<u8>> = (0..25u8)
        .map(|i| {
            let mut v = vec![0xfc, i];
            v.extend(std::iter::repeat_n(i, 60));
            v
        })
        .collect();
    let start = Instant::now();
    let n = vp8.len().max(opus.len()).max(h264.len());
    for i in 0..n {
        if let Some(p) = opus.get(i) {
            peer.write("0", OPUS, 960 * i as u64, Frequency::FORTY_EIGHT_KHZ, p);
        }
        if let Some(f) = vp8.get(i) {
            peer.write("1", VP8, 3000 * i as u64, Frequency::NINETY_KHZ, f);
        }
        if let Some(f) = h264.get(i) {
            peer.write("2", H264, 3000 * i as u64, Frequency::NINETY_KHZ, f);
        }
        peer.pump(start + Duration::from_millis(20 * (i as u64 + 1)));
    }

    let collect = |peer: &mut TestPeer, ev: &Events, want: usize| -> Vec<MediaFrame> {
        let mut got = Vec::new();
        while got.len() < want {
            let f = ev.wait(peer, |e| match e {
                RtcEvent::Frame(f) => Some((**f).clone()),
                _ => None,
            });
            got.push(f);
        }
        got
    };
    let audio = collect(&mut peer, &subs[0].1, opus.len());
    for (i, f) in audio.iter().enumerate() {
        assert_eq!(f.codec, FrameCodec::Opus);
        assert_eq!(f.data, opus[i], "opus {i}");
        assert_eq!(f.clock, 48_000);
        assert_eq!(f.rtp_time - audio[0].rtp_time, 960 * i as u64);
        assert_eq!(f.ssrc, 1111);
        assert_eq!(f.channels, 2);
    }
    let video = collect(&mut peer, &subs[1].1, vp8.len());
    for (i, f) in video.iter().enumerate() {
        assert_eq!(f.codec, FrameCodec::Vp8);
        assert_eq!(f.data, vp8[i], "vp8 frame {i}");
        assert_eq!(f.keyframe, vp8[i][0] & 1 == 0, "vp8 key flag {i}");
        assert_eq!(f.rtp_time - video[0].rtp_time, 3000 * i as u64);
    }
    assert!(peer.dropped > 0, "no packet was dropped");
    let h = collect(&mut peer, &subs[2].1, h264.len());
    for (i, f) in h.iter().enumerate() {
        assert_eq!(f.codec, FrameCodec::H264);
        assert_eq!(f.data, h264[i], "h264 unit {i}");
        assert_eq!(f.keyframe, i == 0);
        assert_eq!(f.ssrc, 3333);
    }

    // The renderer heard that media flows, and of the sources.
    let mut flowing = Vec::new();
    let mut sources = false;
    events.wait(&mut peer, |e| {
        match e {
            RtcEvent::Flowing { mid } => flowing.push(mid.clone()),
            RtcEvent::Sources { mid, sources: s } if mid == "0" => {
                assert_eq!(s[0].source, 1111);
                sources = true;
            }
            _ => {}
        }
        (flowing.len() == 3 && sources).then_some(())
    });

    // A decoder's key frame request reaches the sender as a PLI.
    let before = peer.keyframe_requests;
    subs[1].0.send(RtcCommand::RequestKeyframe);
    let deadline = Instant::now() + Duration::from_secs(10);
    while peer.keyframe_requests == before {
        assert!(Instant::now() < deadline, "no key frame request");
        peer.pump(Instant::now() + Duration::from_millis(20));
    }

    // Statistics.
    subs[1].0.send(RtcCommand::ReportDecode(Box::new(
        rustomium_net::rtc_protocol::DecodeStats {
            frames_decoded: 29,
            ..Default::default()
        },
    )));
    // Until a sender report arrived (str0m sends them every second or so).
    let deadline = Instant::now() + Duration::from_secs(10);
    let stats = loop {
        peer.pump(Instant::now() + Duration::from_millis(300));
        pc.send(RtcCommand::GetStats { request: 1 });
        let stats = events.wait(&mut peer, |e| match e {
            RtcEvent::Stats { request: 1, stats } => Some(stats.clone()),
            _ => None,
        });
        if stats.inbound.iter().all(|s| s.remote.is_some()) || Instant::now() > deadline {
            break stats;
        }
    };
    assert_eq!(stats.inbound.len(), 3, "{:?}", stats.inbound);
    let v = &stats.inbound[1];
    assert_eq!(v.mid, "1");
    assert_eq!(v.ssrc, 2222);
    assert_eq!(v.frames_received, vp8.len() as u64);
    assert!(v.packets_received > 0 && v.bytes_received > 0, "{v:?}");
    assert!(v.nack_count > 0, "{v:?}");
    assert_eq!(v.decode.frames_decoded, 29);
    // remote-outbound-rtp from the sender reports.
    let r = stats.inbound[1].remote.clone().expect("sender report");
    assert!(r.packets_sent > 0 && r.reports_sent > 0, "{r:?}");

    // Closing the peer connection ends the subscriptions.
    drop(pc);
    subs[0].1.wait(&mut peer, |e| {
        matches!(e, RtcEvent::Closed { .. }).then_some(())
    });
}
