//! STUN Binding requests to STUN servers (RFC 8489), for server-reflexive
//! candidates. ICE connectivity checks are str0m's; only the requests we
//! send to the page's STUN servers, and their responses, are handled here.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

const MAGIC: u32 = 0x2112_A442;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const MAPPED_ADDRESS: u16 = 0x0001;
const XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// A Binding request with transaction id `tid`.
pub(crate) fn binding_request(tid: [u8; 12]) -> Vec<u8> {
    let mut p = Vec::with_capacity(20);
    p.extend_from_slice(&BINDING_REQUEST.to_be_bytes());
    p.extend_from_slice(&0u16.to_be_bytes());
    p.extend_from_slice(&MAGIC.to_be_bytes());
    p.extend_from_slice(&tid);
    p
}

/// The transaction id of a STUN message (any class), if `p` is one.
pub(crate) fn transaction_id(p: &[u8]) -> Option<[u8; 12]> {
    if p.len() < 20 || p[0] & 0xC0 != 0 || u32::from_be_bytes([p[4], p[5], p[6], p[7]]) != MAGIC {
        return None;
    }
    let mut t = [0u8; 12];
    t.copy_from_slice(&p[8..20]);
    Some(t)
}

/// The mapped address of a Binding success response.
pub(crate) fn mapped_address(p: &[u8]) -> Option<SocketAddr> {
    let tid = transaction_id(p)?;
    if u16::from_be_bytes([p[0], p[1]]) != BINDING_SUCCESS {
        return None;
    }
    let len = usize::from(u16::from_be_bytes([p[2], p[3]]));
    let body = p.get(20..20 + len)?;
    let mut i = 0;
    let mut plain = None;
    while i + 4 <= body.len() {
        let kind = u16::from_be_bytes([body[i], body[i + 1]]);
        let alen = usize::from(u16::from_be_bytes([body[i + 2], body[i + 3]]));
        let value = body.get(i + 4..i + 4 + alen)?;
        match kind {
            XOR_MAPPED_ADDRESS => return parse_address(value, Some(&tid)),
            MAPPED_ADDRESS => plain = parse_address(value, None),
            _ => {}
        }
        i += 4 + alen.div_ceil(4) * 4;
    }
    plain
}

fn parse_address(v: &[u8], xor: Option<&[u8; 12]>) -> Option<SocketAddr> {
    if v.len() < 8 {
        return None;
    }
    let mut port = u16::from_be_bytes([v[2], v[3]]);
    let magic = MAGIC.to_be_bytes();
    if xor.is_some() {
        port ^= u16::from_be_bytes([magic[0], magic[1]]);
    }
    let ip = match v[1] {
        1 => {
            let mut a = [v[4], v[5], v[6], v[7]];
            if xor.is_some() {
                for (b, m) in a.iter_mut().zip(magic) {
                    *b ^= m;
                }
            }
            IpAddr::V4(Ipv4Addr::from(a))
        }
        2 if v.len() >= 20 => {
            let mut a = [0u8; 16];
            a.copy_from_slice(&v[4..20]);
            if let Some(tid) = xor {
                let key: Vec<u8> = magic.iter().chain(tid.iter()).copied().collect();
                for (b, k) in a.iter_mut().zip(key) {
                    *b ^= k;
                }
            }
            IpAddr::V6(Ipv6Addr::from(a))
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xor_mapped_address() {
        // RFC 5769 §2.2: sample IPv4 response.
        let tid = [
            0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34, 0xd6, 0x86, 0xfa, 0x87, 0xdf, 0xae,
        ];
        let mut p = Vec::new();
        p.extend_from_slice(&[0x01, 0x01, 0x00, 0x0c]);
        p.extend_from_slice(&MAGIC.to_be_bytes());
        p.extend_from_slice(&tid);
        p.extend_from_slice(&[
            0x00, 0x20, 0x00, 0x08, 0x00, 0x01, 0xa1, 0x47, 0xe1, 0x12, 0xa6, 0x43,
        ]);
        assert_eq!(mapped_address(&p), Some("192.0.2.1:32853".parse().unwrap()));
        assert_eq!(transaction_id(&p), Some(tid));
        let req = binding_request(tid);
        assert_eq!(req.len(), 20);
        assert_eq!(transaction_id(&req), Some(tid));
        assert_eq!(mapped_address(&req), None);
        assert_eq!(mapped_address(&p[..25]), None);
    }
}
