//! WebRTC peer connections in the network service over loopback UDP: two
//! peers of one service (on site-locked renderer connections) exchange
//! their transport parameters and candidates, connect (ICE, DTLS, SCTP)
//! and pass messages over in-band and negotiated data channels. Also: host
//! candidates are mDNS names, certificates, limits and lock checks.

#![cfg(feature = "webrtc")]

use std::sync::mpsc;
use std::time::{Duration, Instant};

use rustomium_net::rtc_protocol::{
    CandidateKind, ChannelOptions, PeerConfig, RemoteCandidate, RemoteParams, RtcCommand, RtcEvent,
};
use rustomium_net::{NetClient, NetConfig, RtcHandle, SiteLock};
use rustomium_url::Url;

struct Peer {
    handle: RtcHandle,
    events: mpsc::Receiver<RtcEvent>,
    ufrag: String,
    pwd: String,
    fingerprint: Vec<u8>,
}

fn renderer(service: &NetClient, url: &str) -> NetClient {
    service
        .connect(SiteLock::for_url(&Url::parse(url).unwrap()))
        .unwrap()
        .1
}

fn open(client: &NetClient, config: PeerConfig) -> Peer {
    let (tx, rx) = mpsc::channel();
    let handle = client.open_rtc(
        std::sync::Arc::new(move |e| {
            let _ = tx.send(e);
        }),
        false,
    );
    handle.send(RtcCommand::Create(Box::new(config)));
    match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
        RtcEvent::Created {
            ufrag,
            pwd,
            fingerprint,
        } => Peer {
            handle,
            events: rx,
            ufrag,
            pwd,
            fingerprint,
        },
        other => panic!("unexpected {other:?}"),
    }
}

impl Peer {
    /// The next event matching `f` (others are returned in `seen`).
    fn wait<T>(&self, seen: &mut Vec<RtcEvent>, mut f: impl FnMut(&RtcEvent) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let e = self
                .events
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("timed out; saw {seen:?}"));
            if let Some(t) = f(&e) {
                return t;
            }
            seen.push(e);
        }
    }

    fn params(&self, dtls_client: bool, controlling: bool) -> RemoteParams {
        RemoteParams {
            ufrag: self.ufrag.clone(),
            pwd: self.pwd.clone(),
            fingerprint_algorithm: "sha-256".into(),
            fingerprint: self.fingerprint.clone(),
            dtls_client,
            ice_controlling: controlling,
            ice_lite: false,
            sctp_port: Some(5000),
            max_message_size: 262_144,
        }
    }

    /// Gathers and returns the local candidates.
    fn gather(&self) -> Vec<RemoteCandidate> {
        self.handle.send(RtcCommand::Gather);
        let mut out = Vec::new();
        let mut seen = Vec::new();
        loop {
            let done = self.wait(&mut seen, |e| match e {
                RtcEvent::Candidate(c) => Some(Some((**c).clone())),
                RtcEvent::GatheringDone => Some(None),
                _ => None,
            });
            match done {
                Some(c) => {
                    assert_eq!(c.kind, CandidateKind::Host);
                    assert!(c.address.ends_with(".local"), "{}", c.address);
                    assert!(c.related.is_none());
                    out.push(RemoteCandidate {
                        address: c.address,
                        port: c.port,
                        tcp: false,
                        kind: c.kind,
                        priority: c.priority,
                        component: 1,
                    });
                }
                None => return out,
            }
        }
    }
}

/// Two connected peers (`a` offered: ICE controlling, DTLS server).
fn connected_pair(a_client: &NetClient, b_client: &NetClient) -> (Peer, Peer) {
    let a = open(a_client, PeerConfig::default());
    let b = open(b_client, PeerConfig::default());
    let ca = a.gather();
    let cb = b.gather();
    assert!(!ca.is_empty() && !cb.is_empty());
    a.handle
        .send(RtcCommand::SetRemote(Box::new(b.params(false, true))));
    b.handle
        .send(RtcCommand::SetRemote(Box::new(a.params(true, false))));
    for c in cb {
        a.handle.send(RtcCommand::AddCandidate(Box::new(c)));
    }
    for c in ca {
        b.handle.send(RtcCommand::AddCandidate(Box::new(c)));
    }
    let mut seen = Vec::new();
    a.wait(&mut seen, |e| {
        matches!(e, RtcEvent::Connected).then_some(())
    });
    b.wait(&mut seen, |e| {
        matches!(e, RtcEvent::Connected).then_some(())
    });
    (a, b)
}

#[test]
fn two_peers_connect_and_exchange_messages() {
    let service = NetClient::launch_in_process(NetConfig::default()).unwrap();
    let r1 = renderer(&service, "https://a.test/");
    let r2 = renderer(&service, "https://b.test/");
    let (a, b) = connected_pair(&r1, &r2);

    // An in-band channel opened by `a`; `b` hears of it.
    a.handle.send(RtcCommand::CreateChannel {
        channel: 1,
        options: Box::new(ChannelOptions {
            label: "chat".into(),
            ordered: true,
            ..ChannelOptions::default()
        }),
    });
    let mut seen = Vec::new();
    let stream = a.wait(&mut seen, |e| match e {
        RtcEvent::ChannelOpen {
            channel: 1, stream, ..
        } => Some(*stream),
        _ => None,
    });
    // `a` is the DTLS server: odd stream ids.
    assert_eq!(stream % 2, 1);
    let (remote, label) = b.wait(&mut seen, |e| match e {
        RtcEvent::ChannelOpen {
            channel, options, ..
        } => Some((*channel, options.label.clone())),
        _ => None,
    });
    assert!(remote >= rustomium_net::rtc_protocol::REMOTE_CHANNEL_BASE);
    assert_eq!(label, "chat");

    a.handle.send(RtcCommand::Send {
        channel: 1,
        binary: false,
        data: b"hello".to_vec(),
    });
    let got = b.wait(&mut seen, |e| match e {
        RtcEvent::Message { data, binary, .. } => Some((data.clone(), *binary)),
        _ => None,
    });
    assert_eq!(got, (b"hello".to_vec(), false));
    a.wait(&mut seen, |e| {
        matches!(
            e,
            RtcEvent::Sent {
                channel: 1,
                bytes: 5
            }
        )
        .then_some(())
    });

    // An empty message (RFC 8831 §6.6: one byte with the "empty" PPID).
    a.handle.send(RtcCommand::Send {
        channel: 1,
        binary: false,
        data: Vec::new(),
    });
    let got = b.wait(&mut seen, |e| match e {
        RtcEvent::Message { data, binary, .. } => Some((data.clone(), *binary)),
        _ => None,
    });
    assert_eq!(got, (Vec::new(), false));

    // A large binary message back: the remote's max-message-size (262144)
    // applies, not str0m's 64 KiB default.
    let big: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
    b.handle.send(RtcCommand::Send {
        channel: remote,
        binary: true,
        data: big.clone(),
    });
    let got = a.wait(&mut seen, |e| match e {
        RtcEvent::Message {
            channel: 1,
            data,
            binary: true,
        } => Some(data.clone()),
        _ => None,
    });
    assert_eq!(got, big);
    a.handle.send(RtcCommand::Consumed {
        bytes: got.len() as u64,
    });

    // A negotiated channel on both sides.
    for (p, id) in [(&a, 10), (&b, 10)] {
        p.handle.send(RtcCommand::CreateChannel {
            channel: id,
            options: Box::new(ChannelOptions {
                label: "neg".into(),
                ordered: false,
                max_retransmits: Some(0),
                negotiated: Some(7),
                ..ChannelOptions::default()
            }),
        });
    }
    a.wait(&mut seen, |e| {
        matches!(
            e,
            RtcEvent::ChannelOpen {
                channel: 10,
                stream: 7,
                ..
            }
        )
        .then_some(())
    });
    b.wait(&mut seen, |e| {
        matches!(
            e,
            RtcEvent::ChannelOpen {
                channel: 10,
                stream: 7,
                ..
            }
        )
        .then_some(())
    });
    b.handle.send(RtcCommand::Send {
        channel: 10,
        binary: true,
        data: vec![1, 2, 3],
    });
    let got = a.wait(&mut seen, |e| match e {
        RtcEvent::Message {
            channel: 10, data, ..
        } => Some(data.clone()),
        _ => None,
    });
    assert_eq!(got, vec![1, 2, 3]);

    // Closing a channel reaches the other side.
    a.handle.send(RtcCommand::CloseChannel { channel: 1 });
    b.wait(&mut seen, |e| {
        matches!(e, RtcEvent::ChannelClosed { channel } if *channel == remote).then_some(())
    });

    // Stats count the traffic without local addresses.
    a.handle.send(RtcCommand::GetStats { request: 3 });
    let stats = a.wait(&mut seen, |e| match e {
        RtcEvent::Stats { request: 3, stats } => Some(stats.clone()),
        _ => None,
    });
    assert!(stats.bytes_received > 200_000 && stats.messages_sent >= 1);
    assert!(stats.local.unwrap().address.ends_with(".local"));
    assert_eq!(stats.dtls_state, "connected");
}

#[test]
fn certificates_are_kept_per_connection() {
    let service = NetClient::launch_in_process(NetConfig::default()).unwrap();
    let r = renderer(&service, "https://a.test/");
    let (tx, rx) = mpsc::channel();
    let cert = r.open_rtc(
        std::sync::Arc::new(move |e| {
            let _ = tx.send(e);
        }),
        true,
    );
    cert.send(RtcCommand::GenerateCertificate { days: 30 });
    let fp = match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
        RtcEvent::Certificate {
            fingerprint: Some(f),
            expires_ms,
        } => {
            assert!(expires_ms > 0);
            f
        }
        other => panic!("{other:?}"),
    };
    let p = open(
        &r,
        PeerConfig {
            certificate: Some(cert.id()),
            ..PeerConfig::default()
        },
    );
    assert_eq!(p.fingerprint, fp);
    // Another renderer cannot use it.
    let other = renderer(&service, "https://b.test/");
    let (tx, rx) = mpsc::channel();
    let h = other.open_rtc(
        std::sync::Arc::new(move |e| {
            let _ = tx.send(e);
        }),
        false,
    );
    h.send(RtcCommand::Create(Box::new(PeerConfig {
        certificate: Some(cert.id()),
        ..PeerConfig::default()
    })));
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(10)).unwrap(),
        RtcEvent::Closed { error: Some(_) }
    ));
}

#[test]
fn a_foreign_origin_is_a_violation() {
    let service = NetClient::launch_in_process(NetConfig::default()).unwrap();
    let r = renderer(&service, "https://a.test/");
    let (tx, rx) = mpsc::channel();
    let h = r.open_rtc(
        std::sync::Arc::new(move |e| {
            let _ = tx.send(e);
        }),
        false,
    );
    h.send(RtcCommand::Create(Box::new(PeerConfig {
        origin: Some("https://evil.test".into()),
        ..PeerConfig::default()
    })));
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(10)).unwrap(),
        RtcEvent::Closed { error: Some(e) } if e.contains("site lock")
    ));
}

/// A cross-site frame that stays in its embedder's process (beyond the
/// limit of frame processes) may open connections: a renderer's client,
/// which knows its lock, leaves the frame's origin out, and the renderer
/// is not taken for one that lies.
#[test]
fn a_frame_in_its_embedders_process_is_no_violation() {
    let service = NetClient::launch_in_process(NetConfig::default()).unwrap();
    let r = renderer(&service, "https://a.test/");
    r.set_site_lock(rustomium_net::SiteLock::for_url_str("https://a.test/"));
    for origin in ["https://frame.test", "https://a.test"] {
        let p = open(
            &r,
            PeerConfig {
                origin: Some(origin.into()),
                ..PeerConfig::default()
            },
        );
        assert!(!p.fingerprint.is_empty(), "{origin}");
    }
}

#[test]
fn unreachable_stun_servers_report_errors() {
    let service = NetClient::launch_in_process(NetConfig::default()).unwrap();
    let r = renderer(&service, "https://a.test/");
    // A local UDP port nobody answers on, and a blocked port.
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = silent.local_addr().unwrap().port();
    let p = open(
        &r,
        PeerConfig {
            ice_servers: vec![
                rustomium_net::rtc_protocol::IceServer {
                    url: format!("stun:127.0.0.1:{port}"),
                    username: String::new(),
                    credential: String::new(),
                },
                rustomium_net::rtc_protocol::IceServer {
                    url: "stun:127.0.0.1:25".into(),
                    username: String::new(),
                    credential: String::new(),
                },
            ],
            ..PeerConfig::default()
        },
    );
    p.handle.send(RtcCommand::Gather);
    let mut errors = Vec::new();
    let mut seen = Vec::new();
    p.wait(&mut seen, |e| match e {
        RtcEvent::CandidateError { text, .. } => {
            errors.push(text.clone());
            None
        }
        RtcEvent::GatheringDone => Some(()),
        _ => None,
    });
    assert!(
        errors.iter().any(|e| e.contains("blocked port")),
        "{errors:?}"
    );
}
