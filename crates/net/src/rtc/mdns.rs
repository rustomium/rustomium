//! mDNS host candidates (draft-ietf-mmusic-mdns-ice-candidates, as Chrome
//! does by default): each local address a peer connection gathers is
//! announced to the page as a random `<uuid>.local` name; the service
//! answers multicast DNS queries for its names (so remote browsers on the
//! LAN can connect) and resolves the `.local` names of remote candidates.
//!
//! - **Registry**: names of this service's peer connections (one per
//!   address per connection), released when the connection closes. Names
//!   of the service's own connections resolve without the network (two
//!   connections of the same browser).
//! - **Responder**: one UDP socket on port 5353 (`SO_REUSEADDR`, shared
//!   with the OS's own responder), joined to 224.0.0.251, started with the
//!   first name. It answers `A`/`AAAA`/`ANY` questions for registered
//!   names only; loopback addresses are never announced.
//! - **Resolver**: a query to 224.0.0.251:5353 from the responder socket
//!   (multicast answers) and from an ephemeral socket (unicast answers to
//!   legacy queries), waiting at most [`RESOLVE_TIMEOUT`].

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::oneshot;

/// How long a remote name may take to resolve.
pub(crate) const RESOLVE_TIMEOUT: Duration = Duration::from_secs(3);
/// Most names registered at once (per service).
const MAX_NAMES: usize = 4096;
const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const PORT: u16 = 5353;
const TYPE_A: u16 = 1;
const TYPE_AAAA: u16 = 28;
const TYPE_ANY: u16 = 255;
const CLASS_IN: u16 = 1;

#[derive(Default)]
struct State {
    names: HashMap<String, IpAddr>,
    waiters: HashMap<String, Vec<oneshot::Sender<IpAddr>>>,
    socket: Option<Arc<UdpSocket>>,
    started: bool,
}

fn state() -> &'static Mutex<State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(Mutex::default)
}

fn lock() -> std::sync::MutexGuard<'static, State> {
    state().lock().unwrap_or_else(PoisonError::into_inner)
}

/// A random name (`<uuid v4>.local`).
fn random_name() -> String {
    let mut b = [0u8; 16];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}.local",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// Registers a name for `ip` (starting the responder on first use, inside
/// a Tokio runtime). `None` past [`MAX_NAMES`].
pub(crate) fn register(ip: IpAddr) -> Option<String> {
    let name = random_name();
    let start = {
        let mut s = lock();
        if s.names.len() >= MAX_NAMES {
            return None;
        }
        s.names.insert(name.clone(), ip);
        !std::mem::replace(&mut s.started, true)
    };
    if start && tokio::runtime::Handle::try_current().is_ok() {
        tokio::spawn(respond());
    }
    Some(name)
}

/// Releases a name.
pub(crate) fn unregister(name: &str) {
    lock().names.remove(&name.to_ascii_lowercase());
}

/// Resolves an mDNS name: one of ours at once, else by a query.
pub(crate) async fn resolve(name: &str) -> Option<IpAddr> {
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    let (rx, socket) = {
        let mut s = lock();
        if let Some(ip) = s.names.get(&name) {
            return Some(*ip);
        }
        let (tx, rx) = oneshot::channel();
        s.waiters.entry(name.clone()).or_default().push(tx);
        (rx, s.socket.clone())
    };
    let query = encode_query(&name);
    let group = SocketAddr::new(IpAddr::V4(GROUP), PORT);
    if let Some(sock) = &socket {
        let _ = sock.send_to(&query, group).await;
    }
    // A legacy unicast query too: responders answer it to our port.
    let unicast = async {
        let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok()?;
        let _ = sock.set_multicast_loop_v4(true);
        sock.send_to(&query, group).await.ok()?;
        let mut buf = vec![0u8; 1500];
        loop {
            let (n, _) = sock.recv_from(&mut buf).await.ok()?;
            for (n_, ip) in parse_answers(&buf[..n]) {
                if n_ == name {
                    return Some(ip);
                }
            }
        }
    };
    let result = tokio::time::timeout(RESOLVE_TIMEOUT, async {
        tokio::select! {
            r = rx => r.ok(),
            r = unicast => r,
        }
    })
    .await
    .ok()
    .flatten();
    if result.is_none() {
        lock().waiters.remove(&name);
    }
    result
}

/// Binds the shared 5353 socket.
fn bind_responder() -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    s.set_nonblocking(true)?;
    s.bind(&SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), PORT).into())?;
    s.join_multicast_v4(&GROUP, &Ipv4Addr::UNSPECIFIED)?;
    s.set_multicast_loop_v4(true)?;
    s.set_multicast_ttl_v4(255)?;
    UdpSocket::from_std(s.into())
}

/// The responder: answers questions for our names, hands answers to
/// waiting resolutions.
async fn respond() {
    let sock = match bind_responder() {
        Ok(s) => Arc::new(s),
        Err(_) => return,
    };
    lock().socket = Some(sock.clone());
    let mut buf = vec![0u8; 9000];
    loop {
        let Ok((n, from)) = sock.recv_from(&mut buf).await else {
            continue;
        };
        let packet = &buf[..n];
        if packet.len() < 12 {
            continue;
        }
        let flags = u16::from_be_bytes([packet[2], packet[3]]);
        if flags & 0x8000 != 0 {
            // A response: does anyone wait for these names?
            let answers = parse_answers(packet);
            let mut s = lock();
            for (name, ip) in answers {
                if let Some(ws) = s.waiters.remove(&name) {
                    for w in ws {
                        let _ = w.send(ip);
                    }
                }
            }
            continue;
        }
        let questions = parse_questions(packet);
        let answers: Vec<(String, IpAddr)> = {
            let s = lock();
            questions
                .iter()
                .filter_map(|(name, qtype)| {
                    let ip = *s.names.get(name)?;
                    let wanted = match ip {
                        IpAddr::V4(_) => matches!(*qtype, TYPE_A | TYPE_ANY),
                        IpAddr::V6(_) => matches!(*qtype, TYPE_AAAA | TYPE_ANY),
                    };
                    (wanted && !ip.is_loopback()).then(|| (name.clone(), ip))
                })
                .collect()
        };
        if answers.is_empty() {
            continue;
        }
        let id = u16::from_be_bytes([packet[0], packet[1]]);
        let legacy = from.port() != PORT;
        let reply = encode_response(if legacy { id } else { 0 }, &answers, legacy);
        let to = if legacy {
            from
        } else {
            SocketAddr::new(IpAddr::V4(GROUP), PORT)
        };
        let _ = sock.send_to(&reply, to).await;
    }
}

fn push_name(out: &mut Vec<u8>, name: &str) {
    for label in name.split('.').filter(|l| !l.is_empty()) {
        let l = &label.as_bytes()[..label.len().min(63)];
        out.push(l.len() as u8);
        out.extend_from_slice(l);
    }
    out.push(0);
}

/// A query for `name` (`A` and `AAAA` questions).
pub(crate) fn encode_query(name: &str) -> Vec<u8> {
    let mut p = vec![0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0];
    for t in [TYPE_A, TYPE_AAAA] {
        push_name(&mut p, name);
        p.extend_from_slice(&t.to_be_bytes());
        p.extend_from_slice(&CLASS_IN.to_be_bytes());
    }
    p
}

/// A response with `answers` (legacy unicast responses repeat the
/// question and carry no cache-flush bit, RFC 6762 §6.7).
pub(crate) fn encode_response(id: u16, answers: &[(String, IpAddr)], legacy: bool) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&id.to_be_bytes());
    p.extend_from_slice(&0x8400u16.to_be_bytes());
    let qd: u16 = if legacy { answers.len() as u16 } else { 0 };
    p.extend_from_slice(&qd.to_be_bytes());
    p.extend_from_slice(&(answers.len() as u16).to_be_bytes());
    p.extend_from_slice(&[0, 0, 0, 0]);
    let kind = |ip: &IpAddr| if ip.is_ipv4() { TYPE_A } else { TYPE_AAAA };
    if legacy {
        for (name, ip) in answers {
            push_name(&mut p, name);
            p.extend_from_slice(&kind(ip).to_be_bytes());
            p.extend_from_slice(&CLASS_IN.to_be_bytes());
        }
    }
    for (name, ip) in answers {
        push_name(&mut p, name);
        p.extend_from_slice(&kind(ip).to_be_bytes());
        let class = if legacy { CLASS_IN } else { CLASS_IN | 0x8000 };
        p.extend_from_slice(&class.to_be_bytes());
        let ttl: u32 = if legacy { 10 } else { 120 };
        p.extend_from_slice(&ttl.to_be_bytes());
        match ip {
            IpAddr::V4(a) => {
                p.extend_from_slice(&4u16.to_be_bytes());
                p.extend_from_slice(&a.octets());
            }
            IpAddr::V6(a) => {
                p.extend_from_slice(&16u16.to_be_bytes());
                p.extend_from_slice(&a.octets());
            }
        }
    }
    p
}

/// Reads a (possibly compressed) name at `*at`; lower case, no final dot.
fn read_name(p: &[u8], at: &mut usize) -> Option<String> {
    let mut labels: Vec<String> = Vec::new();
    let mut pos = *at;
    let mut jumped = false;
    for _ in 0..64 {
        let len = *p.get(pos)? as usize;
        if len == 0 {
            if !jumped {
                *at = pos + 1;
            }
            return Some(labels.join("."));
        }
        if len & 0xC0 == 0xC0 {
            let off = ((len & 0x3F) << 8) | *p.get(pos + 1)? as usize;
            if !jumped {
                *at = pos + 2;
            }
            jumped = true;
            pos = off;
            continue;
        }
        let label = p.get(pos + 1..pos + 1 + len)?;
        labels.push(String::from_utf8_lossy(label).to_ascii_lowercase());
        pos += 1 + len;
    }
    None
}

fn u16_at(p: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*p.get(at)?, *p.get(at + 1)?]))
}

/// The (name, type) questions of a query.
pub(crate) fn parse_questions(p: &[u8]) -> Vec<(String, u16)> {
    let mut out = Vec::new();
    let Some(qd) = u16_at(p, 4) else { return out };
    let mut at = 12;
    for _ in 0..qd.min(64) {
        let Some(name) = read_name(p, &mut at) else {
            break;
        };
        let (Some(t), Some(_class)) = (u16_at(p, at), u16_at(p, at + 2)) else {
            break;
        };
        at += 4;
        out.push((name, t));
    }
    out
}

/// The (name, address) `A`/`AAAA` records of a response's answers and
/// additional records.
pub(crate) fn parse_answers(p: &[u8]) -> Vec<(String, IpAddr)> {
    let mut out = Vec::new();
    let (Some(qd), Some(an), Some(ns), Some(ar)) =
        (u16_at(p, 4), u16_at(p, 6), u16_at(p, 8), u16_at(p, 10))
    else {
        return out;
    };
    let mut at = 12;
    for _ in 0..qd.min(64) {
        if read_name(p, &mut at).is_none() {
            return out;
        }
        at += 4;
    }
    let records = (u32::from(an) + u32::from(ns) + u32::from(ar)).min(128);
    for _ in 0..records {
        let Some(name) = read_name(p, &mut at) else {
            break;
        };
        let (Some(t), Some(len)) = (u16_at(p, at), u16_at(p, at + 8)) else {
            break;
        };
        let data = at + 10;
        let Some(rdata) = p.get(data..data + usize::from(len)) else {
            break;
        };
        match (t, rdata.len()) {
            (TYPE_A, 4) => out.push((
                name,
                IpAddr::V4(Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3])),
            )),
            (TYPE_AAAA, 16) => {
                let mut a = [0u8; 16];
                a.copy_from_slice(rdata);
                out.push((name, IpAddr::from(a)));
            }
            _ => {}
        }
        at = data + usize::from(len);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_uuids() {
        let n = random_name();
        assert_eq!(n.len(), 36 + 6);
        assert!(n.ends_with(".local"));
        assert_eq!(&n[14..15], "4");
        assert!(rustomium_ipc_name_ok(&n));
    }

    fn rustomium_ipc_name_ok(n: &str) -> bool {
        crate::rtc_protocol::is_candidate_address(n)
    }

    #[test]
    fn queries_and_responses_round_trip() {
        let name = "0b1c7bba-0000-4000-8000-000000000001.local";
        let q = encode_query(name);
        assert_eq!(
            parse_questions(&q),
            vec![(name.to_owned(), TYPE_A), (name.to_owned(), TYPE_AAAA)]
        );
        let ip: IpAddr = "192.168.1.20".parse().unwrap();
        for legacy in [false, true] {
            let r = encode_response(7, &[(name.to_owned(), ip)], legacy);
            assert_eq!(parse_answers(&r), vec![(name.to_owned(), ip)]);
        }
        // Compressed names (pointer to the question's name).
        let mut r = vec![0, 0, 0x84, 0, 0, 1, 0, 1, 0, 0, 0, 0];
        push_name(&mut r, name);
        r.extend_from_slice(&[0, 1, 0, 1]);
        r.extend_from_slice(&[0xC0, 12, 0, 1, 0x80, 1, 0, 0, 0, 120, 0, 4, 10, 0, 0, 7]);
        assert_eq!(
            parse_answers(&r),
            vec![(name.to_owned(), "10.0.0.7".parse().unwrap())]
        );
        // Garbage and loops do not hang or panic.
        assert!(parse_answers(&[0xff; 40]).is_empty());
        let mut looped = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        looped.extend_from_slice(&[0xC0, 12]);
        assert!(parse_answers(&looped).is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn own_names_resolve_locally() {
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let name = register(ip).unwrap();
        assert_eq!(resolve(&name.to_uppercase()).await, Some(ip));
        unregister(&name);
    }
}
