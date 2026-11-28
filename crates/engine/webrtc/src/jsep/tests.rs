use super::*;
use crate::candidate::CandidateType;

const CHROME_AV: &str = include_str!("../../tests/data/chrome158-av-offer.sdp");
const CHROME_DC: &str = include_str!("../../tests/data/chrome158-dc-offer.sdp");

fn transport(ufrag: &str, fp: u8) -> LocalTransport {
    LocalTransport {
        ufrag: ufrag.into(),
        pwd: format!("{ufrag}pwdpwdpwdpwdpwdpwdpwd"),
        fingerprint: Fingerprint {
            algorithm: "sha-256".into(),
            value: vec![fp; 32],
        },
    }
}

fn session(ufrag: &str, fp: u8, id: u64) -> Session {
    let mut s = Session::new(Capabilities { h264: true }, id);
    s.set_transport(transport(ufrag, fp));
    s
}

/// `text` with the creds, fingerprint and session id of `other`.
fn with_identity_of(text: &str, other: &str) -> String {
    let find = |t: &str, p: &str| {
        t.lines()
            .find(|l| l.starts_with(p))
            .map(|l| l.trim_end().to_owned())
            .unwrap()
    };
    let mut out = text.replace("\r\n", "\n");
    for p in ["o=", "a=ice-ufrag:", "a=ice-pwd:", "a=fingerprint:"] {
        out = out.replace(&find(text, p), &find(other, p));
    }
    out
}

#[test]
fn data_channel_offer_is_chromes() {
    let mut s = session("akQk", 0xAB, 3271953612535869776);
    s.want_data();
    let offer = s.create_offer(OfferOptions::default()).unwrap();
    assert_eq!(
        with_identity_of(&offer, CHROME_DC),
        CHROME_DC.replace("\r\n", "\n")
    );
    assert!(offer.ends_with("a=max-message-size:262144\r\n"));
}

#[test]
fn legacy_receive_offer_is_chromes() {
    let mut s = session("koN6", 0xCD, 1020461151687308165);
    let offer = s
        .create_offer(OfferOptions {
            receive_audio: Some(true),
            receive_video: Some(true),
            ..OfferOptions::default()
        })
        .unwrap();
    assert_eq!(
        with_identity_of(&offer, CHROME_AV),
        CHROME_AV.replace("\r\n", "\n")
    );
    assert_eq!(s.transceivers().len(), 2);
}

#[test]
fn without_h264_the_codecs_are_left_out() {
    let mut s = Session::new(Capabilities { h264: false }, 1);
    s.set_transport(transport("abcd", 1));
    s.add_transceiver(Kind::Video, Direction::RecvOnly).unwrap();
    let offer = s.create_offer(OfferOptions::default()).unwrap();
    assert!(!offer.contains("H264"));
    assert!(offer.contains("a=rtpmap:45 AV1/90000"));
}

/// Runs a full offer/answer between two sessions.
fn negotiate(a: &mut Session, b: &mut Session) -> (Applied, Applied) {
    let offer = a.create_offer(OfferOptions::default()).unwrap();
    let la = a.set_local(SdpType::Offer, &offer).unwrap();
    assert!(la.start_gathering || a.current_local().is_some());
    assert_eq!(a.signaling(), SignalingState::HaveLocalOffer);
    b.set_remote(SdpType::Offer, &offer).unwrap();
    assert_eq!(b.signaling(), SignalingState::HaveRemoteOffer);
    let answer = b.create_answer().unwrap();
    let lb = b.set_local(SdpType::Answer, &answer).unwrap();
    let ra = a.set_remote(SdpType::Answer, &answer).unwrap();
    assert_eq!(a.signaling(), SignalingState::Stable);
    assert_eq!(b.signaling(), SignalingState::Stable);
    (ra, lb)
}

#[test]
fn loopback_negotiates_the_data_transport() {
    let mut a = session("aaaa", 1, 1);
    let mut b = session("bbbb", 2, 2);
    a.want_data();
    assert!(a.negotiation_needed());
    let (ra, lb) = negotiate(&mut a, &mut b);
    let na = ra.negotiated.unwrap();
    let nb = lb.negotiated.unwrap();
    assert_eq!(na.remote_ufrag, "bbbb");
    assert_eq!(nb.remote_ufrag, "aaaa");
    assert_eq!(na.remote_fingerprint.value, vec![2; 32]);
    // The answerer is the DTLS client (setup:active), the offerer controls ICE.
    assert!(!na.dtls_client && nb.dtls_client);
    assert!(na.ice_controlling && !nb.ice_controlling);
    assert_eq!(na.sctp, Some((5000, 262_144)));
    assert_eq!(nb.sctp, Some((5000, 262_144)));
    assert!(a.data_negotiated() && b.data_negotiated());
    assert!(!a.negotiation_needed());
    assert!(!b.negotiation_needed());
    // The answer is Chrome-shaped.
    let answer = b.local_description().unwrap().text();
    assert!(answer.contains("a=setup:active\r\n"));
    assert!(answer.contains("a=group:BUNDLE 0\r\n"));
    // A second negotiation with nothing new changes no transport.
    let (ra, lb) = negotiate(&mut a, &mut b);
    assert!(ra.negotiated.is_none() && lb.negotiated.is_none());
}

#[test]
fn media_sections_are_answered_with_common_codecs() {
    let mut b = session("bbbb", 2, 2);
    b.set_remote(SdpType::Offer, CHROME_AV).unwrap();
    assert_eq!(b.transceivers().len(), 2);
    let answer = b.create_answer().unwrap();
    let sdp = Sdp::parse(&answer).unwrap();
    assert_eq!(sdp.media.len(), 2);
    // Chrome offered recvonly: we can only answer inactive (nothing to send).
    assert_eq!(sdp.media[0].direction(), Direction::Inactive);
    assert!(
        sdp.media[0]
            .line
            .formats
            .starts_with(&["111".into(), "63".into()])
    );
    assert!(answer.contains("a=fmtp:63 111/111"));
    assert!(answer.contains("a=rtpmap:97 rtx/90000\r\na=fmtp:97 apt=96"));
    assert_eq!(sdp.bundle(), vec!["0".to_owned(), "1".to_owned()]);
    b.set_local(SdpType::Answer, &answer).unwrap();
    assert_eq!(
        b.transceivers()[0].current_direction,
        Some(Direction::Inactive)
    );
    assert_eq!(b.transceivers()[1].codecs[0].mime, "video/VP8");
}

#[test]
fn sendrecv_offers_are_received() {
    let mut a = session("aaaa", 1, 1);
    let mut b = session("bbbb", 2, 2);
    a.add_transceiver(Kind::Audio, Direction::SendRecv).unwrap();
    let (ra, lb) = negotiate(&mut a, &mut b);
    assert_eq!(
        b.transceivers()[0].current_direction,
        Some(Direction::RecvOnly)
    );
    assert_eq!(lb.tracks, vec![0]);
    assert_eq!(
        a.transceivers()[0].current_direction,
        Some(Direction::SendOnly)
    );
    assert!(ra.tracks.is_empty());
    // No data section: no SCTP.
    assert_eq!(ra.negotiated.unwrap().sctp, None);
}

#[test]
fn wrong_states_and_bad_descriptions_fail() {
    let mut a = session("aaaa", 1, 1);
    let e = a.set_remote(SdpType::Answer, CHROME_DC).unwrap_err();
    assert_eq!(e.kind, ErrorKind::InvalidState);
    assert_eq!(
        e.message,
        "Failed to set remote answer sdp: Called in wrong state: stable"
    );
    assert_eq!(a.create_answer().unwrap_err().kind, ErrorKind::InvalidState);
    let e = a.set_remote(SdpType::Offer, "garbage").unwrap_err();
    assert_eq!(e.kind, ErrorKind::Operation);
    let no_fp: String = CHROME_DC
        .lines()
        .filter(|l| !l.starts_with("a=fingerprint"))
        .map(|l| format!("{l}\n"))
        .collect();
    assert_eq!(
        a.set_remote(SdpType::Offer, &no_fp).unwrap_err().kind,
        ErrorKind::InvalidAccess
    );
    // A local offer we did not create.
    let e = a.set_local(SdpType::Offer, CHROME_DC).unwrap_err();
    assert_eq!(e.kind, ErrorKind::InvalidModification);
    a.close();
    assert_eq!(
        a.create_offer(OfferOptions::default()).unwrap_err().kind,
        ErrorKind::InvalidState
    );
}

#[test]
fn answers_must_match_the_offer() {
    let mut a = session("aaaa", 1, 1);
    a.want_data();
    let offer = a.create_offer(OfferOptions::default()).unwrap();
    a.set_local(SdpType::Offer, &offer).unwrap();
    let e = a.set_remote(SdpType::Answer, CHROME_AV).unwrap_err();
    assert_eq!(e.kind, ErrorKind::InvalidAccess);
    assert!(
        e.message
            .contains("The order of m-lines in answer doesn't match order in offer")
    );
    // Rollback returns to stable and forgets the data section's mid.
    a.set_local(SdpType::Rollback, "").unwrap();
    assert_eq!(a.signaling(), SignalingState::Stable);
    assert!(a.local_description().is_none());
}

#[test]
fn candidates_go_into_descriptions() {
    let mut a = session("aaaa", 1, 1);
    let mut b = session("bbbb", 2, 2);
    a.want_data();
    let offer = a.create_offer(OfferOptions::default()).unwrap();
    a.set_local(SdpType::Offer, &offer).unwrap();
    let host = Candidate::parse("candidate:1 1 udp 2113937151 0b1c7bba-0000-4000-8000-000000000001.local 50000 typ host generation 0 ufrag aaaa network-cost 999").unwrap();
    let srflx = Candidate::parse("candidate:2 1 udp 1677729535 203.0.113.9 50001 typ srflx raddr 0.0.0.0 rport 0 generation 0 ufrag aaaa network-cost 999").unwrap();
    assert_eq!(a.add_local_candidate(host.clone()), Some(("0".into(), 0)));
    a.add_local_candidate(srflx.clone());
    let text = a.local_description().unwrap().text();
    assert!(text.contains("m=application 50001 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 203.0.113.9\r\na=candidate:1 1 udp"));
    assert!(text.contains("a=candidate:2 1 udp 1677729535 203.0.113.9 50001 typ srflx"));
    // The remote side takes them.
    assert_eq!(
        b.add_remote_candidate(&host, Some("0"), None, None)
            .unwrap_err()
            .kind,
        ErrorKind::InvalidState
    );
    b.set_remote(SdpType::Offer, &text).unwrap();
    let applied_remote = b.remote_description().unwrap().text();
    assert!(applied_remote.contains("typ srflx"));
    let place = b
        .add_remote_candidate(&host, Some("0"), None, Some("aaaa"))
        .unwrap();
    assert_eq!(place.mline, 0);
    assert_eq!(
        b.add_remote_candidate(&host, Some("7"), None, None)
            .unwrap_err()
            .kind,
        ErrorKind::Operation
    );
    assert_eq!(
        b.add_remote_candidate(&host, Some("0"), None, Some("zzzz"))
            .unwrap_err()
            .kind,
        ErrorKind::Operation
    );
    assert_eq!(host.kind, CandidateType::Host);
    // A remote offer's own candidates are reported.
    let mut c = session("cccc", 3, 3);
    let applied = c.set_remote(SdpType::Offer, &text).unwrap();
    assert_eq!(applied.remote_candidates.len(), 2);
}

#[test]
fn offers_made_twice_name_sections_alike() {
    let mut a = session("aaaa", 1, 1);
    a.want_data();
    a.add_transceiver(Kind::Audio, Direction::SendRecv).unwrap();
    let one = a.create_offer(OfferOptions::default()).unwrap();
    let two = a.create_offer(OfferOptions::default()).unwrap();
    assert_eq!(one, two);
    assert!(one.contains("a=group:BUNDLE 0 1\r\n"));
    // The audio transceiver comes first (transceivers, then data).
    let sdp = Sdp::parse(&one).unwrap();
    assert_eq!(sdp.media[0].line.kind, "audio");
    assert_eq!(sdp.media[1].mid(), Some("1"));
}

#[test]
fn capability_entries_for_get_capabilities() {
    let caps = Capabilities { h264: true };
    let audio = capability_entries(&caps, Kind::Audio, false);
    assert_eq!(
        audio[0],
        (
            "audio/opus".into(),
            48_000,
            Some(2),
            Some("minptime=10;useinbandfec=1")
        )
    );
    assert_eq!(audio[2], ("audio/G722".into(), 8_000, Some(1), None));
    let video = capability_entries(&caps, Kind::Video, true);
    assert_eq!(video[0], ("video/VP8".into(), 90_000, None, None));
}
