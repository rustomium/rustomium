//! WebRTC transport for the renderer's pages: a peer connection (or a
//! generated certificate) of the bindings becomes one of the network
//! service's on this renderer's site-locked connection
//! ([`NetClient::open_rtc`]), which runs ICE, DTLS and SCTP and checks the
//! claimed origin against the lock. Events go straight to the page's
//! inbox from the client's dispatcher thread.

use rustomium_bindings::webrtc::{RtcPort, RtcSink};
use rustomium_net::rtc_protocol::{RtcCommand, RtcId};
use rustomium_net::{NetClient, RtcHandle};

#[derive(Debug)]
struct Port(RtcHandle);

impl RtcPort for Port {
    fn send(&self, command: RtcCommand) {
        self.0.send(command);
    }

    fn id(&self) -> Option<RtcId> {
        Some(self.0.id())
    }
}

/// Opens a peer connection or certificate slot for a page.
pub(crate) fn open(net: &NetClient, certificate: bool, sink: RtcSink) -> Box<dyn RtcPort> {
    Box::new(Port(net.open_rtc(sink, certificate)))
}
