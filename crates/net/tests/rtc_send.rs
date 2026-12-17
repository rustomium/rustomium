//! Sending media (WebRTC v3) from the network service: a peer connection
//! of the service sends to a str0m peer of the test's own (the receiver)
//! over loopback UDP. A publisher on a second connection with the same
//! site lock (the media process's, in the browser) sends encoded frames;
//! the service packetizes them. Checks: frames arrive byte-exact with RTP
//! times, the receiver's PLI reaches the publisher as a key frame request,
//! the publisher hears a bitrate, `outbound-rtp` counts, and another site
//! cannot publish.

#![cfg(feature = "webrtc")]

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rustomium_net::rtc_protocol::{
    CandidateKind, EncodeStats, MediaCodec, MediaKind, MediaSection, OutFrame, RemoteCandidate,
    RemoteParams, RtcCommand, RtcEvent, SendSection, TrackToken,
};
use rustomium_net::{NetClient, NetConfig, RtcHandle, SiteLock};
use rustomium_url::Url;
use str0m::format::{Codec, CodecConfig, CodecSpec, FormatParams, PayloadParams};
use str0m::media::{Frequency, KeyframeRequestKind, MediaData, MediaKind as SMediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::rtp::{Extension, ExtensionMap};
use str0m::{Candidate, Event, IceCreds, Input, Output, Rtc, RtcConfig};

fn connection(service: &NetClient, url: &str) -> NetClient {
    service
        .connect(SiteLock::for_url(&Url::parse(url).unwrap()))
        .unwrap()
        .1
}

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

const OPUS: u8 = 111;
const VP8: u8 = 96;
const VP8_RTX: u8 = 97;

fn sections() -> Vec<MediaSection> {
    let codec = |pt, name: &str, clock, channels, rtx, fb: &[&str]| MediaCodec {
        pt,
        name: name.into(),
        clock,
        channels,
        fmtp: None,
        rtx,
        red: None,
        feedback: fb.iter().map(|s| s.to_string()).collect(),
    };
    let exts = vec![
        (1, "urn:ietf:params:rtp-hdrext:ssrc-audio-level".to_string()),
        (
            3,
            "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01".to_string(),
        ),
        (4, "urn:ietf:params:rtp-hdrext:sdes:mid".to_string()),
    ];
    vec![
        MediaSection {
            mid: "0".into(),
            kind: MediaKind::Audio,
            receive: false,
            codecs: vec![codec(
                OPUS,
                "opus",
                48_000,
                Some(2),
                None,
                &["transport-cc"],
            )],
            extensions: exts.clone(),
            ssrcs: Vec::new(),
            send: Some(SendSection {
                ssrc: 5555,
                rtx: None,
                cname: "testcname".into(),
            }),
        },
        MediaSection {
            mid: "1".into(),
            kind: MediaKind::Video,
            receive: false,
            codecs: vec![codec(
                VP8,
                "VP8",
                90_000,
                None,
                Some(VP8_RTX),
                &["transport-cc", "ccm fir", "nack", "nack pli"],
            )],
            extensions: exts,
            ssrcs: Vec::new(),
            send: Some(SendSection {
                ssrc: 6666,
                rtx: Some(6667),
                cname: "testcname".into(),
            }),
        },
    ]
}

/// The receiving peer: str0m on a UDP socket of its own.
struct TestPeer {
    rtc: Rtc,
    sock: UdpSocket,
    local: SocketAddr,
    got: Vec<MediaData>,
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
            ufrag: "rEcV".into(),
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
        let spec = |codec, clock, channels| CodecSpec {
            codec,
            clock_rate: clock,
            channels,
            format: FormatParams::default(),
        };
        let mut vp8 = PayloadParams::new(
            VP8.into(),
            Some(VP8_RTX.into()),
            spec(Codec::Vp8, Frequency::NINETY_KHZ, None),
        );
        vp8.set_fb_nack(true);
        vp8.set_fb_pli(true);
        vp8.set_fb_transport_cc(true);
        let params = vec![
            PayloadParams::new(
                OPUS.into(),
                None,
                spec(Codec::Opus, Frequency::FORTY_EIGHT_KHZ, Some(2)),
            ),
            vp8,
        ];
        let mut api = rtc.direct_api();
        api.set_codec_config(CodecConfig::new_from_payload_params(params));
        let mut exts = ExtensionMap::empty();
        exts.set(1, Extension::AudioLevel);
        exts.set(3, Extension::TransportSequenceNumber);
        exts.set(4, Extension::RtpMid);
        api.set_extension_map(exts);
        api.enable_twcc_feedback();
        for (mid, kind, pt, ssrc, rtx) in [
            ("0", SMediaKind::Audio, OPUS, 5555u32, None),
            ("1", SMediaKind::Video, VP8, 6666, Some(6667u32)),
        ] {
            let mid: Mid = mid.into();
            api.declare_media(mid, kind);
            api.set_remote_pts(mid, vec![pt.into()]);
            api.expect_stream_rx(ssrc.into(), rtx.map(Into::into), mid, None);
        }
        (
            TestPeer {
                rtc,
                sock,
                local,
                got: Vec::new(),
            },
            creds,
            fingerprint,
        )
    }

    fn pump(&mut self, until: Instant) {
        let mut buf = vec![0u8; 2048];
        loop {
            match self.rtc.poll_output().unwrap() {
                Output::Transmit(t) => {
                    let _ = self.sock.send_to(&t.contents, t.destination);
                }
                Output::Event(Event::MediaData(d)) => self.got.push(d),
                Output::Event(_) => {}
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
fn a_publisher_of_the_same_site_sends_through_the_peer_connection() {
    let service = NetClient::launch_in_process(NetConfig::default()).unwrap();
    let r = connection(&service, "https://a.test/");
    let m = connection(&service, "https://a.test/");
    let other = connection(&service, "https://b.test/");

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
    while tokens.len() < 2 {
        let t = events.wait(&mut peer, |e| match e {
            RtcEvent::Sender { mid, token } => Some((mid.clone(), *token)),
            RtcEvent::Receiver { .. } => panic!("no section receives"),
            _ => None,
        });
        tokens.push(t);
    }
    tokens.sort_by(|a, b| a.0.cmp(&b.0));
    events.wait(&mut peer, |e| {
        matches!(e, RtcEvent::Connected).then_some(())
    });

    // Another site cannot publish; a send token is no receive token.
    let (foreign, fe) = open(&other);
    foreign.send(RtcCommand::Publish { token: tokens[1].1 });
    fe.wait(&mut peer, |e| {
        matches!(e, RtcEvent::Closed { error: Some(_) }).then_some(())
    });
    let (wrong, we) = open(&m);
    wrong.send(RtcCommand::Subscribe { token: tokens[1].1 });
    we.wait(&mut peer, |e| {
        matches!(e, RtcEvent::Closed { error: Some(_) }).then_some(())
    });

    // Publishers on the media connection; each hears a bitrate (video
    // with a key frame request: a new sender starts with one).
    let mut pubs = Vec::new();
    for (i, (_, token)) in tokens.iter().enumerate() {
        let (h, ev) = open(&m);
        h.send(RtcCommand::Publish { token: *token });
        let mut subscribed = false;
        let (bitrate, keyframe) = ev.wait(&mut peer, |e| match e {
            RtcEvent::Subscribed { .. } => {
                subscribed = true;
                None
            }
            RtcEvent::EncoderControl { bitrate, keyframe } => Some((*bitrate, *keyframe)),
            RtcEvent::Closed { error } => panic!("publication {i} refused: {error:?}"),
            _ => None,
        });
        assert!(subscribed);
        assert!(keyframe);
        assert!(bitrate >= 6_000, "{bitrate}");
        pubs.push((h, ev));
    }

    // Frames: 20 Opus packets, 10 VP8 frames of several packets each.
    let opus: Vec<Vec<u8>> = (0..20u8)
        .map(|i| {
            let mut v = vec![0xfc, i];
            v.extend(std::iter::repeat_n(i, 60));
            v
        })
        .collect();
    let vp8: Vec<Vec<u8>> = (0..10u8)
        .map(|i| {
            // A VP8 payload's first byte: bit 0 clear marks a key frame.
            let mut v = vec![if i == 0 { 0x10 } else { 0x11 }, 0, 0];
            v.extend((0..3000u32).map(|j| (j as u8).wrapping_add(i)));
            v
        })
        .collect();
    let start = Instant::now();
    for (i, packet) in opus.iter().enumerate() {
        pubs[0].0.send(RtcCommand::SendFrame(Box::new(OutFrame {
            pt: OPUS,
            rtp_time: 960 * i as u32,
            keyframe: false,
            audio_level: Some(30),
            data: packet.clone(),
        })));
        if let Some(f) = vp8.get(i) {
            pubs[1].0.send(RtcCommand::SendFrame(Box::new(OutFrame {
                pt: VP8,
                rtp_time: 3000 * i as u32,
                keyframe: i == 0,
                audio_level: None,
                data: f.clone(),
            })));
        }
        peer.pump(start + Duration::from_millis(20 * (i as u64 + 1)));
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while peer.got.len() < opus.len() + vp8.len() && Instant::now() < deadline {
        peer.pump(Instant::now() + Duration::from_millis(20));
    }
    let audio: Vec<&MediaData> = peer.got.iter().filter(|d| *d.pt == OPUS).collect();
    let video: Vec<&MediaData> = peer.got.iter().filter(|d| *d.pt == VP8).collect();
    assert_eq!(audio.len(), opus.len(), "opus frames");
    assert_eq!(video.len(), vp8.len(), "vp8 frames");
    for (i, d) in audio.iter().enumerate() {
        assert_eq!(*d.data, *opus[i], "opus {i}");
        assert_eq!(
            d.time.numer().wrapping_sub(audio[0].time.numer()),
            960 * i as u64
        );
    }
    for (i, d) in video.iter().enumerate() {
        assert_eq!(*d.data, *vp8[i], "vp8 {i}");
        assert_eq!(
            d.time.numer().wrapping_sub(video[0].time.numer()),
            3000 * i as u64
        );
    }

    // The receiver's PLI reaches the video publisher.
    peer.rtc
        .direct_api()
        .stream_rx_by_mid("1".into(), None)
        .expect("video stream")
        .request_keyframe(KeyframeRequestKind::Pli);
    pubs[1].1.wait(&mut peer, |e| {
        matches!(e, RtcEvent::EncoderControl { keyframe: true, .. }).then_some(())
    });

    // Statistics: outbound-rtp with the publisher's counters.
    pubs[1]
        .0
        .send(RtcCommand::ReportEncode(Box::new(EncodeStats {
            frames_encoded: 10,
            encoder_implementation: "libvpx".into(),
            ..Default::default()
        })));
    let deadline = Instant::now() + Duration::from_secs(10);
    let stats = loop {
        peer.pump(Instant::now() + Duration::from_millis(300));
        pc.send(RtcCommand::GetStats { request: 7 });
        let stats = events.wait(&mut peer, |e| match e {
            RtcEvent::Stats { request: 7, stats } => Some(stats.clone()),
            _ => None,
        });
        let ready = stats.outbound.len() == 2
            && stats.outbound.iter().all(|s| s.packets_sent > 0)
            && stats.outbound[1].pli_count > 0
            && stats.outbound[1].encode.frames_encoded == 10;
        if ready || Instant::now() > deadline {
            break stats;
        }
    };
    assert_eq!(stats.outbound.len(), 2, "{:?}", stats.outbound);
    let v = &stats.outbound[1];
    assert_eq!(
        (v.mid.as_str(), v.ssrc, v.rtx_ssrc),
        ("1", 6666, Some(6667))
    );
    assert_eq!(v.frames_sent, vp8.len() as u64);
    assert!(
        v.packets_sent >= vp8.len() as u64 && v.bytes_sent > 0,
        "{v:?}"
    );
    assert!(v.pli_count > 0, "{v:?}");
    assert_eq!(v.encode.frames_encoded, 10);
    assert_eq!(v.encode.encoder_implementation, "libvpx");
    assert_eq!(stats.outbound[0].frames_sent, opus.len() as u64);

    // Closing the peer connection ends the publications.
    drop(pc);
    pubs[0].1.wait(&mut peer, |e| {
        matches!(e, RtcEvent::Closed { .. }).then_some(())
    });
}
