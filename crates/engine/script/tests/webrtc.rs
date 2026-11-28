//! The WebRTC API surface without a transport (no embedder connection):
//! constructors, argument checks and their messages, defaults, the
//! configuration's shape, capabilities, candidates, descriptions and
//! states, compared with what Chrome 158 does. Offers still work (the
//! Kasada-style probe); the real transport is tested in rustomium-net and
//! rustomium-renderer.

use rustomium_script::{Page, PageOptions};

fn run(script: &str) -> Vec<String> {
    let mut page = Page::new(PageOptions {
        url: "https://example.test/".into(),
        ..PageOptions::default()
    });
    page.feed(&format!(
        "<!doctype html><body><script>\n\
         const log = (...a) => console.log(a.join(' '));\n\
         const t = (name, f) => {{ try {{ log(name, f()); }} catch (e) {{ log(name, 'THROWS', e.name + ':', e.message); }} }};\n\
         (async () => {{ {script} }})().catch((e) => log('error', e.name, e.message));\n</script>"
    ));
    page.finish();
    page.run_virtual(2000.0);
    page.take_console()
        .into_iter()
        .filter(|m| m.level == "log")
        .map(|m| m.text)
        .collect()
}

#[test]
fn api_surface_matches_chrome() {
    let logs = run(r#"
      const pc = new RTCPeerConnection();
      const dc = pc.createDataChannel('x');
      t('dc', () => JSON.stringify({id: dc.id, binaryType: dc.binaryType, readyState: dc.readyState, ordered: dc.ordered, mpl: dc.maxPacketLifeTime, mr: dc.maxRetransmits, neg: dc.negotiated, reliable: dc.reliable, thr: dc.bufferedAmountLowThreshold, proto: dc.protocol}));
      t('send closed', () => dc.send('x'));
      t('pc props', () => JSON.stringify({sig: pc.signalingState, g: pc.iceGatheringState, ice: pc.iceConnectionState, c: pc.connectionState, trickle: pc.canTrickleIceCandidates, sctp: pc.sctp, ld: pc.localDescription}));
      t('bad url', () => new RTCPeerConnection({iceServers: [{urls: 'http://x'}]}));
      t('turn nocred', () => new RTCPeerConnection({iceServers: [{urls: 'turn:x.com'}]}));
      t('both', () => pc.createDataChannel('y', {maxPacketLifeTime: 1, maxRetransmits: 1}));
      t('neg noid', () => pc.createDataChannel('y', {negotiated: true}));
      t('id 65535', () => pc.createDataChannel('y', {negotiated: true, id: 65535}));
      t('cand no mid', () => new RTCIceCandidate({candidate: 'candidate:1 1 udp 1 1.2.3.4 9 typ host'}));
      const c = new RTCIceCandidate({candidate: 'candidate:1 1 udp 2113937151 1.2.3.4 9 typ srflx raddr 0.0.0.0 rport 0 ufrag ab', sdpMid: '0'});
      t('cand attrs', () => JSON.stringify([c.foundation, c.component, c.priority, c.address, c.protocol, c.port, c.type, c.tcpType, c.relatedAddress, c.relatedPort, c.usernameFragment]));
      t('cand json', () => JSON.stringify(c));
      t('desc', () => JSON.stringify(new RTCSessionDescription({type: 'offer', sdp: 'x'})));
      t('config', () => JSON.stringify(pc.getConfiguration()));
      t('add bad kind', () => pc.addTransceiver('foo'));
      const tr = pc.addTransceiver('audio');
      t('tr', () => JSON.stringify({mid: tr.mid, dir: tr.direction, cur: tr.currentDirection, track: [tr.receiver.track.kind, tr.receiver.track.readyState, tr.receiver.track.muted, tr.receiver.track.label], strack: tr.sender.track}));
      t('caps', () => RTCRtpSender.getCapabilities('audio').codecs.map((c) => c.mimeType).join(','));
      t('caps json', () => JSON.stringify(RTCRtpReceiver.getCapabilities('audio').codecs[0]));
      t('caps none', () => RTCRtpSender.getCapabilities('text'));
      try { await pc.setRemoteDescription({type: 'answer', sdp: 'x'}); } catch (e) { log('srd', e.name + ':', e.message); }
      try { await pc.addIceCandidate({candidate: 'candidate:1 1 udp 1 1.2.3.4 9 typ host', sdpMid: '0'}); } catch (e) { log('aic', e.name + ':', e.message); }
      try { await pc.createAnswer(); } catch (e) { log('answer', e.name + ':', e.message); }
      const offer = await pc.createOffer();
      log('offer', offer.type, offer.sdp.includes('m=audio 9 UDP/TLS/RTP/SAVPF 111 63 9 0 8 13 110 126'), offer.sdp.includes('m=application'));
      await pc.setLocalDescription(offer);
      log('after sld', pc.signalingState, pc.iceGatheringState, pc.localDescription.type);
      const cert = await RTCPeerConnection.generateCertificate({name: 'ECDSA', namedCurve: 'P-256'});
      log('cert', /^([0-9a-f]{2}:){31}[0-9a-f]{2}$/.test(cert.getFingerprints()[0].value), cert.getFingerprints()[0].algorithm);
      try { await RTCPeerConnection.generateCertificate({name: 'AES-GCM'}); } catch (e) { log('aes', e.name + ':', e.message); }
      const st = await pc.getStats();
      const types = []; st.forEach((v) => types.push(v.type)); log('stats', types.join(','));
      pc.close();
      t('closed', () => JSON.stringify({sig: pc.signalingState, c: pc.connectionState, ice: pc.iceConnectionState}));
      t('dc after close', () => pc.createDataChannel('z'));
      try { await pc.createOffer(); } catch (e) { log('offer closed', e.name + ':', e.message); }
      log('globals', typeof webkitRTCPeerConnection, typeof RTCDataChannelEvent, typeof MediaStream, String(new RTCPeerConnection()));
    "#);
    let expected = [
        r#"dc {"id":null,"binaryType":"arraybuffer","readyState":"connecting","ordered":true,"mpl":null,"mr":null,"neg":false,"reliable":true,"thr":0,"proto":""}"#,
        "send closed THROWS InvalidStateError: Failed to execute 'send' on 'RTCDataChannel': RTCDataChannel.readyState is not 'open'",
        r#"pc props {"sig":"stable","g":"new","ice":"new","c":"new","trickle":null,"sctp":null,"ld":null}"#,
        "bad url THROWS SyntaxError: Failed to construct 'RTCPeerConnection': 'http://x' is not a valid stun or turn URL.",
        "turn nocred THROWS InvalidAccessError: Failed to construct 'RTCPeerConnection': Both username and credential are required when the URL scheme is \"turn\" or \"turns\".",
        "both THROWS TypeError: Failed to execute 'createDataChannel' on 'RTCPeerConnection': RTCDataChannel cannot have both max retransmits and max lifetime",
        "neg noid THROWS TypeError: Failed to execute 'createDataChannel' on 'RTCPeerConnection': RTCDataChannel must have id set if negotiated is true",
        "id 65535 THROWS TypeError: Failed to execute 'createDataChannel' on 'RTCPeerConnection': RTCDataChannel cannot have id > 65534",
        "cand no mid THROWS TypeError: Failed to construct 'RTCIceCandidate': sdpMid and sdpMLineIndex are both null.",
        r#"cand attrs ["1","rtp",2113937151,"1.2.3.4","udp",9,"srflx",null,"0.0.0.0",0,null]"#,
        r#"cand json {"candidate":"candidate:1 1 udp 2113937151 1.2.3.4 9 typ srflx raddr 0.0.0.0 rport 0 ufrag ab","sdpMid":"0","sdpMLineIndex":null,"usernameFragment":""}"#,
        r#"desc {"type":"offer","sdp":"x"}"#,
        r#"config {"alwaysNegotiateDataChannels":false,"bundlePolicy":"balanced","certificates":[],"encodedInsertableStreams":false,"iceCandidatePoolSize":0,"iceServers":[],"iceTransportPolicy":"all","rtcpMuxPolicy":"require"}"#,
        "add bad kind THROWS TypeError: Failed to execute 'addTransceiver' on 'RTCPeerConnection': The argument provided as parameter 1 is not a valid MediaStreamTrack kind ('audio' or 'video').",
        r#"tr {"mid":null,"dir":"sendrecv","cur":null,"track":["audio","live",true,"remote audio"],"strack":null}"#,
        "caps audio/opus,audio/red,audio/G722,audio/PCMU,audio/PCMA,audio/CN,audio/telephone-event,audio/telephone-event",
        r#"caps json {"channels":2,"clockRate":48000,"mimeType":"audio/opus","sdpFmtpLine":"minptime=10;useinbandfec=1"}"#,
        "caps none ",
        "srd OperationError: Failed to execute 'setRemoteDescription' on 'RTCPeerConnection': Failed to parse SessionDescription. x Expect line: v=",
        "aic InvalidStateError: Failed to execute 'addIceCandidate' on 'RTCPeerConnection': The remote description was null",
        "answer InvalidStateError: Failed to execute 'createAnswer' on 'RTCPeerConnection': PeerConnection cannot create an answer in a state other than have-remote-offer or have-local-pranswer.",
        "offer offer true true",
        "after sld have-local-offer gathering offer",
        "cert true sha-256",
        "aes TypeError: Failed to execute 'generateCertificate' on 'RTCPeerConnection': AesKeyGenParams: length: Missing required property",
        "stats data-channel,peer-connection",
        r#"closed {"sig":"closed","c":"closed","ice":"closed"}"#,
        "dc after close THROWS InvalidStateError: Failed to execute 'createDataChannel' on 'RTCPeerConnection': The RTCPeerConnection's signalingState is 'closed'.",
        "offer closed InvalidStateError: Failed to execute 'createOffer' on 'RTCPeerConnection': The RTCPeerConnection's signalingState is 'closed'.",
        "globals function function function [object RTCPeerConnection]",
    ];
    assert_eq!(logs, expected, "{logs:#?}");
}
