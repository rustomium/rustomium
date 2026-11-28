//! ICE candidates in SDP form (RFC 8839 §5.1), as `RTCIceCandidate`
//! exposes them.

use std::net::IpAddr;

use crate::error::{Error, ErrorKind};

/// Longest candidate line accepted.
pub const MAX_CANDIDATE_LEN: usize = 1024;

/// A candidate's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CandidateType {
    /// `host`.
    Host,
    /// `srflx`.
    ServerReflexive,
    /// `prflx`.
    PeerReflexive,
    /// `relay`.
    Relay,
}

impl CandidateType {
    /// Parses the `typ` value.
    pub fn parse(s: &str) -> Option<CandidateType> {
        Some(match s {
            "host" => CandidateType::Host,
            "srflx" => CandidateType::ServerReflexive,
            "prflx" => CandidateType::PeerReflexive,
            "relay" => CandidateType::Relay,
            _ => return None,
        })
    }

    /// The `typ` value (and `RTCIceCandidate.type`).
    pub fn as_str(self) -> &'static str {
        match self {
            CandidateType::Host => "host",
            CandidateType::ServerReflexive => "srflx",
            CandidateType::PeerReflexive => "prflx",
            CandidateType::Relay => "relay",
        }
    }
}

/// A transport protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protocol {
    /// UDP.
    Udp,
    /// TCP.
    Tcp,
}

impl Protocol {
    /// The value in a candidate (lower case).
    pub fn as_str(self) -> &'static str {
        match self {
            Protocol::Udp => "udp",
            Protocol::Tcp => "tcp",
        }
    }
}

/// A candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The foundation.
    pub foundation: String,
    /// The component (1: RTP, 2: RTCP).
    pub component: u16,
    /// The transport.
    pub protocol: Protocol,
    /// The priority.
    pub priority: u32,
    /// An IP address or a host name (`<uuid>.local` for mDNS).
    pub address: String,
    /// The port.
    pub port: u16,
    /// The type.
    pub kind: CandidateType,
    /// `raddr`.
    pub related_address: Option<String>,
    /// `rport`.
    pub related_port: Option<u16>,
    /// `tcptype`.
    pub tcp_type: Option<String>,
    /// `ufrag` (the ICE username fragment it belongs to).
    pub ufrag: Option<String>,
    /// Other extension attributes, in order (`generation`, `network-id`, …).
    pub extensions: Vec<(String, String)>,
}

/// What an address in a candidate is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressKind {
    /// An IP address.
    Ip(IpAddr),
    /// An mDNS name (`*.local`).
    Mdns,
    /// Another host name (not resolved: Chrome resolves only mDNS names
    /// for candidates of remote descriptions it did not ask for).
    Other,
}

impl Candidate {
    /// Parses a candidate (`candidate:…`, an optional `a=` before it).
    pub fn parse(text: &str) -> Result<Candidate, Error> {
        let bad = || {
            Error::new(
                ErrorKind::Operation,
                format!("Error processing ICE candidate: {}", truncate(text, 80)),
            )
        };
        if text.len() > MAX_CANDIDATE_LEN {
            return Err(bad());
        }
        let t = text.trim();
        let t = t.strip_prefix("a=").unwrap_or(t);
        let t = t.strip_prefix("candidate:").ok_or_else(bad)?;
        let mut it = t.split_ascii_whitespace();
        let foundation = it.next().ok_or_else(bad)?.to_owned();
        if foundation.len() > 32
            || !foundation
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
        {
            return Err(bad());
        }
        let component: u16 = it.next().and_then(|c| c.parse().ok()).ok_or_else(bad)?;
        if component == 0 || component > 256 {
            return Err(bad());
        }
        let protocol = match it.next().map(str::to_ascii_lowercase).as_deref() {
            Some("udp") => Protocol::Udp,
            Some("tcp") => Protocol::Tcp,
            _ => return Err(bad()),
        };
        let priority: u32 = it.next().and_then(|p| p.parse().ok()).ok_or_else(bad)?;
        let address = it.next().ok_or_else(bad)?.to_owned();
        if address.len() > 255 || !valid_address(&address) {
            return Err(bad());
        }
        let port: u16 = it.next().and_then(|p| p.parse().ok()).ok_or_else(bad)?;
        if it.next() != Some("typ") {
            return Err(bad());
        }
        let kind = it.next().and_then(CandidateType::parse).ok_or_else(bad)?;
        let mut c = Candidate {
            foundation,
            component,
            protocol,
            priority,
            address,
            port,
            kind,
            related_address: None,
            related_port: None,
            tcp_type: None,
            ufrag: None,
            extensions: Vec::new(),
        };
        while let Some(name) = it.next() {
            let value = it.next().ok_or_else(bad)?;
            match name {
                "raddr" => {
                    if !valid_address(value) {
                        return Err(bad());
                    }
                    c.related_address = Some(value.to_owned());
                }
                "rport" => c.related_port = Some(value.parse().map_err(|_| bad())?),
                "tcptype" => c.tcp_type = Some(value.to_owned()),
                "ufrag" => c.ufrag = Some(value.to_owned()),
                _ => {
                    if c.extensions.len() >= 16 {
                        return Err(bad());
                    }
                    c.extensions.push((name.to_owned(), value.to_owned()));
                }
            }
        }
        // RFC 8839: raddr and rport are required for all but host candidates
        // (Chrome refuses such lines too).
        if c.kind != CandidateType::Host
            && (c.related_address.is_none() || c.related_port.is_none())
        {
            return Err(bad());
        }
        Ok(c)
    }

    /// The SDP form (`candidate:…`, without `a=`), in Chrome's attribute
    /// order.
    pub fn to_sdp(&self) -> String {
        let mut s = format!(
            "candidate:{} {} {} {} {} {} typ {}",
            self.foundation,
            self.component,
            self.protocol.as_str(),
            self.priority,
            self.address,
            self.port,
            self.kind.as_str()
        );
        if let Some(a) = &self.related_address {
            s.push_str(&format!(
                " raddr {a} rport {}",
                self.related_port.unwrap_or(0)
            ));
        }
        if let Some(t) = &self.tcp_type {
            s.push_str(&format!(" tcptype {t}"));
        }
        let mut ext = self.extensions.iter();
        // Chrome: generation, ufrag, network-id, network-cost.
        if let Some((n, v)) = self.extensions.iter().find(|(n, _)| n == "generation") {
            s.push_str(&format!(" {n} {v}"));
        }
        if let Some(u) = &self.ufrag {
            s.push_str(&format!(" ufrag {u}"));
        }
        for (n, v) in ext.by_ref() {
            if n != "generation" {
                s.push_str(&format!(" {n} {v}"));
            }
        }
        s
    }

    /// What the address is.
    pub fn address_kind(&self) -> AddressKind {
        address_kind(&self.address)
    }
}

/// What `address` is.
pub fn address_kind(address: &str) -> AddressKind {
    if let Ok(ip) = address.trim_matches(['[', ']']).parse::<IpAddr>() {
        return AddressKind::Ip(ip);
    }
    if is_mdns_name(address) {
        AddressKind::Mdns
    } else {
        AddressKind::Other
    }
}

/// Whether `name` is an mDNS host name (one label, then `.local`).
pub fn is_mdns_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let Some(label) = lower
        .strip_suffix(".local.")
        .or_else(|| lower.strip_suffix(".local"))
    else {
        return false;
    };
    !label.is_empty()
        && label.len() <= 63
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn valid_address(a: &str) -> bool {
    !a.is_empty()
        && a.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'-' | b'[' | b']' | b'%')
        })
}

fn truncate(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrome_candidates_round_trip() {
        for line in [
            "candidate:2765183214 1 udp 2113937151 9e2b7fa6-1e5d-4b0b-9a0f-0d0c0a6b5e21.local 51515 typ host generation 0 ufrag akQk network-cost 999",
            "candidate:842163049 1 udp 1677729535 203.0.113.9 52044 typ srflx raddr 0.0.0.0 rport 0 generation 0 ufrag akQk network-cost 999",
            "candidate:1 1 tcp 1518280447 192.0.2.1 9 typ host tcptype active generation 0 ufrag x network-id 1",
        ] {
            let c = Candidate::parse(line).unwrap();
            assert_eq!(c.to_sdp(), line);
        }
        let c = Candidate::parse("a=candidate:1 1 UDP 5 ::1 9 typ host").unwrap();
        assert_eq!(c.protocol, Protocol::Udp);
        assert_eq!(c.address_kind(), AddressKind::Ip("::1".parse().unwrap()));
    }

    #[test]
    fn mdns_names() {
        assert!(is_mdns_name("9e2b7fa6-1e5d-4b0b-9a0f-0d0c0a6b5e21.local"));
        assert!(is_mdns_name("abc.LOCAL."));
        assert!(!is_mdns_name("a.b.local"));
        assert!(!is_mdns_name(".local"));
        assert!(!is_mdns_name("example.com"));
        assert_eq!(address_kind("example.com"), AddressKind::Other);
    }

    #[test]
    fn bad_candidates() {
        for bad in [
            "",
            "candidate:",
            "candidate:1 1 udp 1 1.2.3.4 99999 typ host",
            "candidate:1 1 sctp 1 1.2.3.4 9 typ host",
            "candidate:1 0 udp 1 1.2.3.4 9 typ host",
            "candidate:1 1 udp 1 1.2.3.4 9 typ magic",
            "candidate:1 1 udp 1 1.2.3.4 9 type host",
            "candidate:1 1 udp 1 1.2.3.4 9 typ host raddr",
            "candidate:1 1 udp 1 bad/addr 9 typ host",
        ] {
            assert!(Candidate::parse(bad).is_err(), "{bad}");
        }
    }
}
