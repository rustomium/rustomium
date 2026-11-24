//! HTTP authentication (<https://www.rfc-editor.org/rfc/rfc9110#section-11>):
//! parsing `WWW-Authenticate` challenges, and the session's credential
//! cache used by the service to answer them with `Basic`
//! (<https://www.rfc-editor.org/rfc/rfc7617>) or `Digest`
//! (<https://www.rfc-editor.org/rfc/rfc7616>, MD5 / SHA-256, `qop=auth`)
//! credentials.
//!
//! Credentials come only from the browser (control connection), which asks
//! the user after a top-level navigation got a `401`; renderers never see
//! them. They are kept for the session, per origin and realm, and sent
//! with requests to that origin that carry credentials (first-party
//! requests; the site lock rules for cookies apply).

/// An authentication scheme the service can answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    /// `Basic`.
    Basic,
    /// `Digest`.
    Digest,
}

/// One challenge of a `WWW-Authenticate` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    /// The scheme (others are skipped by [`parse_challenges`]).
    pub scheme: Scheme,
    /// The `realm` parameter.
    pub realm: String,
    /// All parameters (lower-cased names).
    pub params: Vec<(String, String)>,
}

impl Challenge {
    /// A parameter by (lower-case) name.
    pub fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Parses `WWW-Authenticate` header values (several challenges may share
/// one value, separated by commas) into the challenges this service can
/// answer, Digest first (it is preferred over Basic).
pub fn parse_challenges(header: &str) -> Vec<Challenge> {
    let mut out = Vec::new();
    let mut rest = header;
    let mut current: Option<(String, Vec<(String, String)>)> = None;
    let finish = |c: Option<(String, Vec<(String, String)>)>, out: &mut Vec<Challenge>| {
        if let Some((scheme, params)) = c {
            let scheme = match scheme.to_ascii_lowercase().as_str() {
                "basic" => Scheme::Basic,
                "digest" => Scheme::Digest,
                _ => return,
            };
            let realm = params
                .iter()
                .find(|(n, _)| n == "realm")
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            out.push(Challenge {
                scheme,
                realm,
                params,
            });
        }
    };
    loop {
        rest = rest.trim_start_matches(|c: char| c == ',' || c.is_ascii_whitespace());
        if rest.is_empty() {
            break;
        }
        let token_end = rest
            .find(|c: char| c == '=' || c == ',' || c.is_ascii_whitespace())
            .unwrap_or(rest.len());
        let token = &rest[..token_end];
        let after = rest[token_end..].trim_start_matches([' ', '\t']);
        if let Some(value_part) = after.strip_prefix('=')
            && !value_part.starts_with('=')
        {
            // name=value (a parameter of the current challenge).
            let value_part = value_part.trim_start();
            let (value, remaining) = if let Some(q) = value_part.strip_prefix('"') {
                let mut v = String::new();
                let mut chars = q.char_indices();
                let mut end = q.len();
                while let Some((i, c)) = chars.next() {
                    match c {
                        '\\' => {
                            if let Some((_, n)) = chars.next() {
                                v.push(n);
                            }
                        }
                        '"' => {
                            end = i + 1;
                            break;
                        }
                        c => v.push(c),
                    }
                }
                (v, &q[end.min(q.len())..])
            } else {
                let end = value_part.find(',').unwrap_or(value_part.len());
                (value_part[..end].trim().to_owned(), &value_part[end..])
            };
            if let Some((_, params)) = current.as_mut() {
                params.push((token.to_ascii_lowercase(), value));
            }
            rest = remaining;
        } else {
            // A scheme name starts a new challenge (a token68 after it is
            // ignored).
            finish(current.take(), &mut out);
            current = Some((token.to_owned(), Vec::new()));
            rest = &rest[token_end..];
            let trimmed = rest.trim_start();
            if !trimmed.is_empty() && !trimmed.starts_with(',') {
                let next = trimmed
                    .find(|c: char| c == '=' || c == ',' || c.is_ascii_whitespace())
                    .unwrap_or(trimmed.len());
                let after_tok = trimmed[next..].trim_start();
                // `token68` (base64-like) with no `=` parameter syntax.
                if !after_tok.starts_with('=') || after_tok.starts_with("==") {
                    let end = trimmed.find(',').unwrap_or(trimmed.len());
                    rest = &trimmed[end..];
                }
            }
        }
    }
    finish(current.take(), &mut out);
    out.sort_by_key(|c| c.scheme != Scheme::Digest);
    out
}

/// Standard base64 (RFC 4648 §4) with padding.
pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// MD5 (RFC 1321), for Digest authentication only.
fn md5(input: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let k: Vec<u32> = (0..64)
        .map(|i| ((i as f64 + 1.0).sin().abs() * 4_294_967_296.0) as u32)
        .collect();
    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());
    let (mut a0, mut b0, mut c0, mut d0) = (
        0x6745_2301u32,
        0xefcd_ab89u32,
        0x98ba_dcfeu32,
        0x1032_5476u32,
    );
    for block in msg.chunks(64) {
        let m: Vec<u32> = block
            .chunks(4)
            .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
            .collect();
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    for (i, v) in [a0, b0, c0, d0].iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The Digest hash function of an `algorithm` parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Algorithm {
    Md5,
    Sha256,
}

impl Algorithm {
    fn parse(s: Option<&str>) -> Option<(Algorithm, bool)> {
        let s = s.unwrap_or("MD5").to_ascii_uppercase();
        let (base, sess) = match s.strip_suffix("-SESS") {
            Some(b) => (b.to_owned(), true),
            None => (s, false),
        };
        let alg = match base.as_str() {
            "MD5" => Algorithm::Md5,
            "SHA-256" => Algorithm::Sha256,
            _ => return None,
        };
        Some((alg, sess))
    }

    fn hash(self, s: &str) -> String {
        match self {
            Algorithm::Md5 => hex(&md5(s.as_bytes())),
            #[cfg(feature = "http")]
            Algorithm::Sha256 => {
                hex(ring::digest::digest(&ring::digest::SHA256, s.as_bytes()).as_ref())
            }
            #[cfg(not(feature = "http"))]
            Algorithm::Sha256 => hex(&md5(s.as_bytes())),
        }
    }
}

/// A Digest challenge being answered (nonce reuse with a counter).
#[derive(Debug, Clone, PartialEq, Eq)]
struct DigestState {
    nonce: String,
    opaque: Option<String>,
    algorithm: Option<String>,
    qop: bool,
    nc: u32,
}

#[derive(Debug, Clone)]
struct Entry {
    origin: String,
    realm: String,
    username: String,
    password: String,
    /// How the server last challenged this entry (Basic is assumed until
    /// a Digest challenge arrives).
    digest: Option<DigestState>,
    /// The entry was answered with Basic (preemptive sending is safe).
    basic: bool,
    used: u64,
}

/// The session's HTTP credentials, per origin and realm.
#[derive(Debug, Default)]
pub struct AuthCache {
    entries: Vec<Entry>,
    clock: u64,
}

/// Most entries kept.
const MAX_ENTRIES: usize = 256;

impl AuthCache {
    /// Stores credentials for `origin` (ASCII serialization) and `realm`.
    pub fn set(&mut self, origin: &str, realm: &str, username: &str, password: &str) {
        self.clock += 1;
        self.entries
            .retain(|e| !(e.origin == origin && e.realm == realm));
        if self.entries.len() >= MAX_ENTRIES {
            self.entries.sort_by_key(|e| e.used);
            self.entries.remove(0);
        }
        self.entries.push(Entry {
            origin: origin.to_owned(),
            realm: realm.to_owned(),
            username: username.to_owned(),
            password: password.to_owned(),
            digest: None,
            basic: false,
            used: self.clock,
        });
    }

    /// Forgets every credential.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Whether credentials are stored for `origin` and `realm`.
    pub fn has(&self, origin: &str, realm: &str) -> bool {
        self.entries
            .iter()
            .any(|e| e.origin == origin && e.realm == realm)
    }

    /// The `Authorization` header to send with a request to `origin`
    /// before any challenge (the protection space was answered before),
    /// if any.
    pub fn preemptive(&mut self, origin: &str, method: &str, uri: &str) -> Option<String> {
        self.clock += 1;
        let clock = self.clock;
        let e = self
            .entries
            .iter_mut()
            .filter(|e| e.origin == origin && (e.basic || e.digest.is_some()))
            .max_by_key(|e| e.used)?;
        e.used = clock;
        if let Some(d) = e.digest.as_mut() {
            d.nc += 1;
            let d = d.clone();
            return digest_header(&e.username, &e.password, &e.realm, &d, method, uri, clock);
        }
        Some(basic_header(&e.username, &e.password))
    }

    /// The `Authorization` header answering `challenges` from `origin`
    /// (`None`: no stored credentials for their realms, or the header
    /// would be the one that was just refused).
    pub fn respond(
        &mut self,
        origin: &str,
        method: &str,
        uri: &str,
        challenges: &[Challenge],
        sent: Option<&str>,
    ) -> Option<String> {
        self.clock += 1;
        let clock = self.clock;
        for c in challenges {
            let Some(e) = self
                .entries
                .iter_mut()
                .find(|e| e.origin == origin && e.realm == c.realm)
            else {
                continue;
            };
            e.used = clock;
            let header = match c.scheme {
                Scheme::Basic => {
                    e.basic = true;
                    e.digest = None;
                    basic_header(&e.username, &e.password)
                }
                Scheme::Digest => {
                    let stale = c
                        .param("stale")
                        .is_some_and(|s| s.eq_ignore_ascii_case("true"));
                    let qop = c
                        .param("qop")
                        .is_some_and(|q| q.split(',').any(|t| t.trim() == "auth"));
                    let state = DigestState {
                        nonce: c.param("nonce")?.to_owned(),
                        opaque: c.param("opaque").map(str::to_owned),
                        algorithm: c.param("algorithm").map(str::to_owned),
                        qop,
                        nc: 1,
                    };
                    // A refused Digest answer with a fresh nonce is only
                    // retried when the server said the nonce was stale.
                    if sent.is_some_and(|s| s.starts_with("Digest")) && !stale {
                        return None;
                    }
                    e.basic = false;
                    e.digest = Some(state.clone());
                    digest_header(
                        &e.username,
                        &e.password,
                        &e.realm,
                        &state,
                        method,
                        uri,
                        clock,
                    )?
                }
            };
            if sent == Some(header.as_str()) {
                return None;
            }
            return Some(header);
        }
        None
    }
}

fn basic_header(username: &str, password: &str) -> String {
    format!(
        "Basic {}",
        base64(format!("{username}:{password}").as_bytes())
    )
}

fn quote(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn digest_header(
    username: &str,
    password: &str,
    realm: &str,
    d: &DigestState,
    method: &str,
    uri: &str,
    salt: u64,
) -> Option<String> {
    let (alg, sess) = Algorithm::parse(d.algorithm.as_deref())?;
    let nc = format!("{:08x}", d.nc);
    let cnonce = {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |t| t.as_nanos());
        alg.hash(&format!("{t}:{salt}:{}", std::process::id()))[..16].to_owned()
    };
    let mut ha1 = alg.hash(&format!("{username}:{realm}:{password}"));
    if sess {
        ha1 = alg.hash(&format!("{ha1}:{}:{cnonce}", d.nonce));
    }
    let ha2 = alg.hash(&format!("{method}:{uri}"));
    let response = if d.qop {
        alg.hash(&format!("{ha1}:{}:{nc}:{cnonce}:auth:{ha2}", d.nonce))
    } else {
        alg.hash(&format!("{ha1}:{}:{ha2}", d.nonce))
    };
    let mut h = format!(
        "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{}\", response=\"{response}\"",
        quote(username),
        quote(realm),
        quote(&d.nonce),
        quote(uri)
    );
    if let Some(a) = &d.algorithm {
        h.push_str(&format!(", algorithm={a}"));
    }
    if let Some(o) = &d.opaque {
        h.push_str(&format!(", opaque=\"{}\"", quote(o)));
    }
    if d.qop {
        h.push_str(&format!(", qop=auth, nc={nc}, cnonce=\"{cnonce}\""));
    }
    Some(h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_and_base64_vectors() {
        assert_eq!(hex(&md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(
            hex(&md5(b"The quick brown fox jumps over the lazy dog")),
            "9e107d9d372bb6826bd81d3542a419d6"
        );
        assert_eq!(
            base64(b"Aladdin:open sesame"),
            "QWxhZGRpbjpvcGVuIHNlc2FtZQ=="
        );
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b""), "");
    }

    #[test]
    fn challenges_are_parsed() {
        let c = parse_challenges("Basic realm=\"WallyWorld\"");
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].scheme, Scheme::Basic);
        assert_eq!(c[0].realm, "WallyWorld");
        let c = parse_challenges(
            "Newauth realm=\"apps\", type=1, title=\"Login to \\\"apps\\\"\", Basic realm=\"simple\", \
             Digest realm=\"http-auth@example.org\", qop=\"auth, auth-int\", algorithm=SHA-256, \
             nonce=\"7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v\", opaque=\"FQhe/qaU925kfnzjCev0ciny7QMkPqMAFRtzCUYo5tdS\"",
        );
        assert_eq!(c.len(), 2, "{c:?}");
        assert_eq!(c[0].scheme, Scheme::Digest);
        assert_eq!(c[0].realm, "http-auth@example.org");
        assert_eq!(c[0].param("algorithm"), Some("SHA-256"));
        assert_eq!(c[0].param("qop"), Some("auth, auth-int"));
        assert_eq!(c[1].scheme, Scheme::Basic);
        assert_eq!(c[1].realm, "simple");
        // A token68 scheme and odd spacing.
        let c = parse_challenges("Bearer abc==, Basic   realm = \"x y\" ,charset=\"UTF-8\"");
        assert_eq!(c.len(), 1, "{c:?}");
        assert_eq!(c[0].realm, "x y");
        assert!(parse_challenges("").is_empty());
    }

    #[test]
    fn rfc7616_digest_example() {
        // RFC 7616 §3.9.1 (SHA-256 and MD5), with the example's cnonce.
        let d = DigestState {
            nonce: "7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v".into(),
            opaque: Some("FQhe/qaU925kfnzjCev0ciny7QMkPqMAFRtzCUYo5tdS".into()),
            algorithm: Some("MD5".into()),
            qop: true,
            nc: 1,
        };
        let (alg, _) = Algorithm::parse(d.algorithm.as_deref()).unwrap();
        let ha1 = alg.hash("Mufasa:http-auth@example.org:Circle of Life");
        let ha2 = alg.hash("GET:/dir/index.html");
        let response = alg.hash(&format!(
            "{ha1}:{}:00000001:f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ:auth:{ha2}",
            d.nonce
        ));
        assert_eq!(response, "8ca523f5e9506fed4657c9700eebdbec");
        let h = digest_header(
            "Mufasa",
            "Circle of Life",
            "http-auth@example.org",
            &d,
            "GET",
            "/dir/index.html",
            1,
        )
        .unwrap();
        assert!(h.starts_with("Digest username=\"Mufasa\", realm=\"http-auth@example.org\""));
        assert!(h.contains("qop=auth, nc=00000001, cnonce=\""));
    }

    #[test]
    fn cache_answers_challenges_per_origin_and_realm() {
        let mut cache = AuthCache::default();
        let origin = "https://a.example";
        assert_eq!(cache.preemptive(origin, "GET", "/"), None);
        let basic = parse_challenges("Basic realm=\"R\"");
        assert_eq!(cache.respond(origin, "GET", "/", &basic, None), None);
        cache.set(origin, "R", "user", "pw");
        assert!(cache.has(origin, "R"));
        let h = cache.respond(origin, "GET", "/", &basic, None).unwrap();
        assert_eq!(h, format!("Basic {}", base64(b"user:pw")));
        // Refused with the same header: no loop.
        assert_eq!(cache.respond(origin, "GET", "/", &basic, Some(&h)), None);
        // Now sent before any challenge, only to that origin.
        assert_eq!(
            cache.preemptive(origin, "GET", "/x").as_deref(),
            Some(h.as_str())
        );
        assert_eq!(cache.preemptive("https://b.example", "GET", "/"), None);
        // Another realm needs its own credentials.
        let other = parse_challenges("Basic realm=\"Other\"");
        assert_eq!(cache.respond(origin, "GET", "/", &other, None), None);
        // Digest replaces Basic for the realm and counts nonces.
        let digest = parse_challenges("Digest realm=\"R\", nonce=\"n1\", qop=\"auth\"");
        let d1 = cache.respond(origin, "GET", "/", &digest, None).unwrap();
        assert!(d1.starts_with("Digest ") && d1.contains("nc=00000001"));
        let d2 = cache.preemptive(origin, "GET", "/y").unwrap();
        assert!(d2.contains("nc=00000002") && d2.contains("uri=\"/y\""));
        // A refused Digest answer is retried only for a stale nonce.
        assert_eq!(cache.respond(origin, "GET", "/", &digest, Some(&d1)), None);
        let stale = parse_challenges("Digest realm=\"R\", nonce=\"n2\", stale=true");
        assert!(
            cache
                .respond(origin, "GET", "/", &stale, Some(&d1))
                .is_some()
        );
        cache.clear();
        assert!(!cache.has(origin, "R"));
    }
}
