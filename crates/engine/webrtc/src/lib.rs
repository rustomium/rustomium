//! WebRTC signalling for the renderer (`docs/design-webrtc.md`): what an
//! `RTCPeerConnection` decides without the network.
//!
//! - [`sdp`]: a strict-enough SDP model (parse, write, typed attributes).
//! - [`candidate`]: ICE candidates in SDP form, mDNS names.
//! - [`caps`]: codecs and header extensions as Chrome advertises them,
//!   filtered by what this system decodes.
//! - [`jsep`]: the offer/answer state machine — transceivers, the data
//!   section, descriptions, signaling state — producing the transport
//!   parameters ([`jsep::Negotiated`]) that the network service's ICE,
//!   DTLS and SCTP stack (str0m) needs.
//!
//! Sockets, ICE, DTLS and SCTP run in the network service; this crate
//! never sees a packet. Descriptions come from pages, so parsing bounds
//! sizes and counts.

#![forbid(unsafe_code)]

pub mod candidate;
pub mod caps;
pub mod error;
pub mod jsep;
pub mod sdp;
pub mod transport;

pub use candidate::{Candidate, CandidateType};
pub use caps::{Capabilities, Kind};
pub use error::{Error, ErrorKind};
pub use jsep::{
    Applied, LocalTransport, Negotiated, OfferOptions, SdpType, Session, SignalingState,
};
pub use sdp::{Direction, Fingerprint, Sdp};
