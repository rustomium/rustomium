//! Hosts: domains, IP addresses, opaque hosts and the empty host.
//!
//! Spec: <https://url.spec.whatwg.org/#hosts-(domains-and-ip-addresses)>.

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

use crate::percent::{self, EncodeSet};

/// A URL's host. <https://url.spec.whatwg.org/#concept-host>
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Host {
    /// An ASCII domain (special schemes), already lowercased and IDNA-processed.
    Domain(String),
    /// An IPv4 address.
    Ipv4(Ipv4Addr),
    /// An IPv6 address.
    Ipv6(Ipv6Addr),
    /// A host of a non-special URL, percent-encoded.
    Opaque(String),
    /// The empty host (e.g. `file:///` or `sc://`).
    Empty,
}

/// Host parsing failed. <https://url.spec.whatwg.org/#host-parsing>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HostError;

/// Forbidden host code points. <https://url.spec.whatwg.org/#forbidden-host-code-point>
pub(crate) fn is_forbidden_host_code_point(c: char) -> bool {
    matches!(
        c,
        '\0' | '\t'
            | '\n'
            | '\r'
            | ' '
            | '#'
            | '/'
            | ':'
            | '<'
            | '>'
            | '?'
            | '@'
            | '['
            | '\\'
            | ']'
            | '^'
            | '|'
    )
}

/// Forbidden domain code points. <https://url.spec.whatwg.org/#forbidden-domain-code-point>
pub(crate) fn is_forbidden_domain_code_point(c: char) -> bool {
    is_forbidden_host_code_point(c) || c.is_ascii_control() || c == '%' || c == '\u{7F}'
}

impl Host {
    /// The host parser. `is_opaque` is true for non-special URLs.
    ///
    /// <https://url.spec.whatwg.org/#concept-host-parser>
    pub(crate) fn parse(input: &str, is_opaque: bool) -> Result<Host, HostError> {
        if let Some(rest) = input.strip_prefix('[') {
            let inner = rest.strip_suffix(']').ok_or(HostError)?;
            return parse_ipv6(inner).map(Host::Ipv6);
        }
        if is_opaque {
            return parse_opaque(input);
        }
        debug_assert!(!input.is_empty());
        let decoded = percent::percent_decode(input.as_bytes());
        let ascii = domain_to_ascii(&decoded)?;
        if ends_in_a_number(&ascii) {
            return parse_ipv4(&ascii).map(Host::Ipv4);
        }
        Ok(Host::Domain(ascii))
    }

    /// Whether this is the empty host.
    pub fn is_empty(&self) -> bool {
        matches!(self, Host::Empty)
    }
}

/// <https://url.spec.whatwg.org/#concept-domain-to-ascii> with `beStrict` = false.
///
/// UTS #46 processing is done by the `idna` crate (see `docs/05-decisions.md`
/// D-12: the URL parser is ours, but IDNA mapping tables, normalization, the
/// bidi and joiner rules and Punycode are a separate, data-heavy standard
/// that `idna` implements on ICU4X, which we already depend on). Its
/// `AsciiDenyList::URL` is exactly the forbidden domain code points.
pub(crate) fn domain_to_ascii(domain: &[u8]) -> Result<String, HostError> {
    // An ASCII domain is only lowercased: UTS #46 processing (including
    // validation of `xn--` labels) applies to non-ASCII input only.
    let result: std::borrow::Cow<'_, str> = if domain.is_ascii() {
        String::from_utf8_lossy(domain).to_ascii_lowercase().into()
    } else {
        idna::domain_to_ascii_cow(domain, idna::AsciiDenyList::URL).map_err(|_| HostError)?
    };
    if result.is_empty() || result.chars().any(is_forbidden_domain_code_point) {
        return Err(HostError);
    }
    Ok(result.into_owned())
}

/// <https://url.spec.whatwg.org/#ends-in-a-number-checker>
fn ends_in_a_number(input: &str) -> bool {
    let mut parts: Vec<&str> = input.split('.').collect();
    if parts.last() == Some(&"") {
        if parts.len() == 1 {
            return false;
        }
        parts.pop();
    }
    let last = parts.last().copied().unwrap_or("");
    if !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    parse_ipv4_number(last).is_ok()
}

/// <https://url.spec.whatwg.org/#ipv4-number-parser>. Values that overflow
/// saturate to `u64::MAX`, which is out of range for every caller.
fn parse_ipv4_number(mut input: &str) -> Result<u64, HostError> {
    if input.is_empty() {
        return Err(HostError);
    }
    let mut radix = 10;
    if let Some(rest) = input
        .strip_prefix("0x")
        .or_else(|| input.strip_prefix("0X"))
    {
        input = rest;
        radix = 16;
    } else if input.len() >= 2 && input.starts_with('0') {
        input = &input[1..];
        radix = 8;
    }
    if input.is_empty() {
        return Ok(0);
    }
    let mut value: u64 = 0;
    for c in input.chars() {
        let digit = c.to_digit(radix).ok_or(HostError)?;
        value = value
            .saturating_mul(u64::from(radix))
            .saturating_add(u64::from(digit));
    }
    Ok(value)
}

/// <https://url.spec.whatwg.org/#concept-ipv4-parser>
fn parse_ipv4(input: &str) -> Result<Ipv4Addr, HostError> {
    let mut parts: Vec<&str> = input.split('.').collect();
    if parts.last() == Some(&"") && parts.len() > 1 {
        parts.pop();
    }
    if parts.len() > 4 {
        return Err(HostError);
    }
    let numbers = parts
        .iter()
        .map(|p| parse_ipv4_number(p))
        .collect::<Result<Vec<u64>, _>>()?;
    let (last, rest) = numbers.split_last().ok_or(HostError)?;
    if rest.iter().any(|&n| n > 255) {
        return Err(HostError);
    }
    // 256^(5 - n) for n in 1..=4.
    let limit = 1u64 << (8 * (5 - numbers.len()));
    if *last >= limit {
        return Err(HostError);
    }
    let mut ipv4 = *last;
    for (counter, &n) in rest.iter().enumerate() {
        ipv4 += n << (8 * (3 - counter));
    }
    u32::try_from(ipv4)
        .map(Ipv4Addr::from)
        .map_err(|_| HostError)
}

/// <https://url.spec.whatwg.org/#concept-ipv6-parser>
fn parse_ipv6(input: &str) -> Result<Ipv6Addr, HostError> {
    let input: Vec<char> = input.chars().collect();
    let at = |p: usize| input.get(p).copied();
    let mut address = [0u16; 8];
    let mut piece_index = 0usize;
    let mut compress: Option<usize> = None;
    let mut pointer = 0usize;

    if at(pointer) == Some(':') {
        if at(pointer + 1) != Some(':') {
            return Err(HostError);
        }
        pointer += 2;
        piece_index += 1;
        compress = Some(piece_index);
    }
    while let Some(c) = at(pointer) {
        if piece_index == 8 {
            return Err(HostError);
        }
        if c == ':' {
            if compress.is_some() {
                return Err(HostError);
            }
            pointer += 1;
            piece_index += 1;
            compress = Some(piece_index);
            continue;
        }
        let mut value: u16 = 0;
        let mut length = 0;
        while length < 4
            && let Some(d) = at(pointer).and_then(|c| c.to_digit(16))
        {
            value = value * 0x10 + d as u16;
            pointer += 1;
            length += 1;
        }
        match at(pointer) {
            Some('.') => {
                if length == 0 {
                    return Err(HostError);
                }
                pointer -= length;
                if piece_index > 6 {
                    return Err(HostError);
                }
                let mut numbers_seen = 0;
                while at(pointer).is_some() {
                    let mut ipv4_piece: Option<u16> = None;
                    if numbers_seen > 0 {
                        if at(pointer) == Some('.') && numbers_seen < 4 {
                            pointer += 1;
                        } else {
                            return Err(HostError);
                        }
                    }
                    if !at(pointer).is_some_and(|c| c.is_ascii_digit()) {
                        return Err(HostError);
                    }
                    while let Some(number) = at(pointer).and_then(|c| c.to_digit(10)) {
                        let number = number as u16;
                        ipv4_piece = match ipv4_piece {
                            None => Some(number),
                            Some(0) => return Err(HostError),
                            Some(p) => Some(p * 10 + number),
                        };
                        if ipv4_piece.is_some_and(|p| p > 255) {
                            return Err(HostError);
                        }
                        pointer += 1;
                    }
                    let piece = ipv4_piece.unwrap_or(0);
                    address[piece_index] =
                        address[piece_index].wrapping_mul(0x100).wrapping_add(piece);
                    numbers_seen += 1;
                    if numbers_seen == 2 || numbers_seen == 4 {
                        piece_index += 1;
                    }
                }
                if numbers_seen != 4 {
                    return Err(HostError);
                }
                break;
            }
            Some(':') => {
                pointer += 1;
                if at(pointer).is_none() {
                    return Err(HostError);
                }
            }
            Some(_) => return Err(HostError),
            None => {}
        }
        address[piece_index] = value;
        piece_index += 1;
    }
    if let Some(compress) = compress {
        let mut swaps = piece_index - compress;
        piece_index = 7;
        while piece_index != 0 && swaps > 0 {
            address.swap(piece_index, compress + swaps - 1);
            piece_index -= 1;
            swaps -= 1;
        }
    } else if piece_index != 8 {
        return Err(HostError);
    }
    Ok(Ipv6Addr::from(address))
}

/// <https://url.spec.whatwg.org/#concept-opaque-host-parser>
fn parse_opaque(input: &str) -> Result<Host, HostError> {
    if input.chars().any(is_forbidden_host_code_point) {
        return Err(HostError);
    }
    Ok(Host::Opaque(percent::utf8_percent_encode(
        input,
        EncodeSet::C0Control,
    )))
}

/// <https://url.spec.whatwg.org/#concept-ipv6-serializer>
fn write_ipv6(f: &mut fmt::Formatter<'_>, addr: &Ipv6Addr) -> fmt::Result {
    let pieces = addr.segments();
    // First longest run of two or more zero pieces.
    let mut compress: Option<(usize, usize)> = None;
    let mut i = 0;
    while i < 8 {
        if pieces[i] == 0 {
            let start = i;
            while i < 8 && pieces[i] == 0 {
                i += 1;
            }
            let len = i - start;
            if len > 1 && compress.is_none_or(|(_, l)| len > l) {
                compress = Some((start, len));
            }
        } else {
            i += 1;
        }
    }
    let mut i = 0;
    while i < 8 {
        if let Some((start, len)) = compress
            && i == start
        {
            f.write_str(if i == 0 { "::" } else { ":" })?;
            i += len;
            continue;
        }
        write!(f, "{:x}", pieces[i])?;
        if i != 7 {
            f.write_str(":")?;
        }
        i += 1;
    }
    Ok(())
}

/// The host serializer. <https://url.spec.whatwg.org/#concept-host-serializer>
impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Host::Domain(s) | Host::Opaque(s) => f.write_str(s),
            Host::Ipv4(a) => write!(f, "{a}"),
            Host::Ipv6(a) => {
                f.write_str("[")?;
                write_ipv6(f, a)?;
                f.write_str("]")
            }
            Host::Empty => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn special(s: &str) -> Option<String> {
        Host::parse(s, false).ok().map(|h| h.to_string())
    }

    #[test]
    fn ipv4_forms() {
        assert_eq!(special("192.168.0.1").as_deref(), Some("192.168.0.1"));
        assert_eq!(special("0x7f.1").as_deref(), Some("127.0.0.1"));
        assert_eq!(special("4294967295").as_deref(), Some("255.255.255.255"));
        assert_eq!(special("0300.0250.0.1").as_deref(), Some("192.168.0.1"));
        assert_eq!(special("4294967296"), None);
        assert_eq!(special("1.2.3.4.5"), None);
        assert_eq!(special("1.256.3.4"), None);
        assert_eq!(special("0x"), Some("0.0.0.0".into()));
        assert_eq!(special("foo.09"), None);
    }

    #[test]
    fn ipv6_forms() {
        assert_eq!(special("[::1]").as_deref(), Some("[::1]"));
        assert_eq!(special("[0:0:0:0:0:0:0:0]").as_deref(), Some("[::]"));
        assert_eq!(special("[1:0:0:2::3:0]").as_deref(), Some("[1::2:0:0:3:0]"));
        assert_eq!(
            special("[::ffff:1.2.3.4]").as_deref(),
            Some("[::ffff:102:304]")
        );
        assert_eq!(special("[::1.2.3.]"), None);
        assert_eq!(special("[1:2:3:4:5:6:7:8:9]"), None);
        assert_eq!(special("[::1"), None);
    }

    #[test]
    fn domains_and_opaque() {
        assert_eq!(special("ExAmPle.COM").as_deref(), Some("example.com"));
        assert_eq!(special("faß.de").as_deref(), Some("xn--fa-hia.de"));
        assert_eq!(special("a%41b").as_deref(), Some("aab"));
        assert_eq!(special("a b"), None);
        assert_eq!(special("%"), None);
        assert_eq!(
            Host::parse("Ex%41é", true).unwrap().to_string(),
            "Ex%41%C3%A9"
        );
        assert!(Host::parse("a<b", true).is_err());
    }
}
