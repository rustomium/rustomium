//! Web Authentication's client side in the browser process
//! (<https://w3c.github.io/webauthn/>): checking a ceremony's caller and
//! relying party ID, the client data, CBOR, the results pages get, and a
//! software authenticator for automation (WebDriver's virtual
//! authenticators, used by WPT runs).
//!
//! Renderers send the options they validated; everything here checks
//! them again, because a renderer is not trusted with the relying party
//! ID, the origin in the client data or which authenticator answers.

use ring::digest;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
use rustomium_url::{Host, Url};
use serde_json::{Value, json};

/// A `DOMException`: name and message.
pub type Error = (String, String);

fn error(name: &str, message: &str) -> Error {
    (name.to_owned(), message.to_owned())
}

/// `NotAllowedError`, as for a canceled or failed ceremony (the reason is
/// not told to pages, so that they cannot probe for credentials).
pub fn not_allowed() -> Error {
    error(
        "NotAllowedError",
        "The operation either timed out or was not allowed.",
    )
}

/// The largest options and results accepted from or given to a renderer.
const MAX_BYTES: usize = 64 * 1024;
/// The most credential descriptors in a list.
const MAX_DESCRIPTORS: usize = 256;
/// The most algorithms in `pubKeyCredParams`.
const MAX_ALGS: usize = 64;
/// COSE algorithm: ECDSA with SHA-256 on P-256.
pub const ES256: i64 = -7;
/// COSE algorithm: EdDSA.
pub const EDDSA: i64 = -8;
/// COSE algorithm: RSASSA-PKCS1-v1_5 with SHA-256.
pub const RS256: i64 = -257;

// ------------------------------------------------------------- base64url

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Base64url without padding.
pub fn b64url(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..=chunk.len() {
            out.push(B64[(n >> (18 - 6 * i)) as usize & 63] as char);
        }
    }
    out
}

/// Decodes base64url (padding optional); `None` if malformed.
pub fn from_b64url(s: &str) -> Option<Vec<u8>> {
    let s = s.trim_end_matches('=');
    if s.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        let v = B64.iter().position(|&b| b == c)? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

// ------------------------------------------------------------------ CBOR

/// A CBOR value (the subset WebAuthn uses).
#[derive(Debug, Clone, PartialEq)]
pub enum Cbor {
    /// An integer.
    Int(i64),
    /// A byte string.
    Bytes(Vec<u8>),
    /// A text string.
    Text(String),
    /// An array.
    Array(Vec<Cbor>),
    /// A map (in the order given; CTAP's canonical order is the
    /// caller's job).
    Map(Vec<(Cbor, Cbor)>),
    /// `true` or `false`.
    Bool(bool),
    /// `null`.
    Null,
}

impl Cbor {
    /// The encoding.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(&mut out);
        out
    }

    fn head(out: &mut Vec<u8>, major: u8, n: u64) {
        let m = major << 5;
        if n < 24 {
            out.push(m | n as u8);
        } else if n <= 0xff {
            out.extend_from_slice(&[m | 24, n as u8]);
        } else if n <= 0xffff {
            out.push(m | 25);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        } else if n <= 0xffff_ffff {
            out.push(m | 26);
            out.extend_from_slice(&(n as u32).to_be_bytes());
        } else {
            out.push(m | 27);
            out.extend_from_slice(&n.to_be_bytes());
        }
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Cbor::Int(n) if *n >= 0 => Self::head(out, 0, *n as u64),
            Cbor::Int(n) => Self::head(out, 1, (-1 - *n) as u64),
            Cbor::Bytes(b) => {
                Self::head(out, 2, b.len() as u64);
                out.extend_from_slice(b);
            }
            Cbor::Text(t) => {
                Self::head(out, 3, t.len() as u64);
                out.extend_from_slice(t.as_bytes());
            }
            Cbor::Array(a) => {
                Self::head(out, 4, a.len() as u64);
                for v in a {
                    v.encode_into(out);
                }
            }
            Cbor::Map(m) => {
                Self::head(out, 5, m.len() as u64);
                for (k, v) in m {
                    k.encode_into(out);
                    v.encode_into(out);
                }
            }
            Cbor::Bool(b) => out.push(if *b { 0xf5 } else { 0xf4 }),
            Cbor::Null => out.push(0xf6),
        }
    }

    /// Decodes one value at the start of `bytes`: the value and its
    /// length. `None` if malformed or nested too deeply.
    pub fn decode(bytes: &[u8]) -> Option<(Cbor, usize)> {
        let mut at = 0;
        let v = Self::decode_at(bytes, &mut at, 0)?;
        Some((v, at))
    }

    fn decode_at(b: &[u8], at: &mut usize, depth: u32) -> Option<Cbor> {
        if depth > 16 {
            return None;
        }
        let first = *b.get(*at)?;
        *at += 1;
        let major = first >> 5;
        let info = first & 31;
        let n: u64 = match info {
            0..=23 => u64::from(info),
            24..=27 => {
                let len = 1usize << (info - 24);
                let bytes = b.get(*at..*at + len)?;
                *at += len;
                bytes.iter().fold(0u64, |acc, &x| (acc << 8) | u64::from(x))
            }
            _ => return None,
        };
        let take = |at: &mut usize, n: u64| -> Option<Vec<u8>> {
            let n = usize::try_from(n).ok()?;
            let end = at.checked_add(n)?;
            let v = b.get(*at..end)?.to_vec();
            *at = end;
            Some(v)
        };
        Some(match major {
            0 => Cbor::Int(i64::try_from(n).ok()?),
            1 => Cbor::Int(-1 - i64::try_from(n).ok()?),
            2 => Cbor::Bytes(take(at, n)?),
            3 => Cbor::Text(String::from_utf8(take(at, n)?).ok()?),
            4 => {
                if n > b.len() as u64 {
                    return None;
                }
                let mut a = Vec::new();
                for _ in 0..n {
                    a.push(Self::decode_at(b, at, depth + 1)?);
                }
                Cbor::Array(a)
            }
            5 => {
                if n > b.len() as u64 {
                    return None;
                }
                let mut m = Vec::new();
                for _ in 0..n {
                    let k = Self::decode_at(b, at, depth + 1)?;
                    let v = Self::decode_at(b, at, depth + 1)?;
                    m.push((k, v));
                }
                Cbor::Map(m)
            }
            7 => match info {
                20 => Cbor::Bool(false),
                21 => Cbor::Bool(true),
                22 => Cbor::Null,
                _ => return None,
            },
            _ => return None,
        })
    }

    /// The value of map key `key`.
    pub fn get(&self, key: &Cbor) -> Option<&Cbor> {
        match self {
            Cbor::Map(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
}

// --------------------------------------------------------------- options

/// A requirement (`residentKey`, `userVerification`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Requirement {
    /// `discouraged`.
    Discouraged,
    /// `preferred`.
    Preferred,
    /// `required`.
    Required,
}

impl Requirement {
    fn parse(s: Option<&str>, default: Requirement) -> Requirement {
        match s {
            Some("discouraged") => Requirement::Discouraged,
            Some("preferred") => Requirement::Preferred,
            Some("required") => Requirement::Required,
            _ => default,
        }
    }
}

/// A `PublicKeyCredentialDescriptor`.
#[derive(Debug, Clone, PartialEq)]
pub struct Descriptor {
    /// The credential ID.
    pub id: Vec<u8>,
    /// Its transports (as the page gave them).
    pub transports: Vec<String>,
}

/// `PublicKeyCredentialCreationOptions`, as the renderer validated them.
#[derive(Debug, Clone)]
pub struct CreateOptions {
    /// The relying party ID (defaulted by the renderer).
    pub rp_id: String,
    /// `rp.name`.
    pub rp_name: String,
    /// `user.id` (1 to 64 bytes).
    pub user_id: Vec<u8>,
    /// `user.name`.
    pub user_name: String,
    /// `user.displayName`.
    pub user_display_name: String,
    /// The challenge.
    pub challenge: Vec<u8>,
    /// The acceptable algorithms, in order of preference.
    pub algs: Vec<i64>,
    /// The timeout (milliseconds; clamped).
    pub timeout_ms: u32,
    /// `excludeCredentials`.
    pub exclude: Vec<Descriptor>,
    /// `authenticatorAttachment`: `platform` or `cross-platform`.
    pub attachment: Option<String>,
    /// The resident key requirement.
    pub resident_key: Requirement,
    /// The user verification requirement.
    pub user_verification: Requirement,
    /// `attestation`: `none`, `indirect`, `direct` or `enterprise`.
    pub attestation: String,
    /// The `credProps` extension was asked for.
    pub cred_props: bool,
}

/// `PublicKeyCredentialRequestOptions`, as the renderer validated them.
#[derive(Debug, Clone)]
pub struct GetOptions {
    /// The relying party ID (defaulted by the renderer).
    pub rp_id: String,
    /// The challenge.
    pub challenge: Vec<u8>,
    /// The timeout (milliseconds; clamped).
    pub timeout_ms: u32,
    /// `allowCredentials`.
    pub allow: Vec<Descriptor>,
    /// The user verification requirement.
    pub user_verification: Requirement,
}

/// A ceremony a page asked for.
#[derive(Debug, Clone)]
pub enum Ceremony {
    /// `navigator.credentials.create({publicKey})`.
    Create(CreateOptions),
    /// `navigator.credentials.get({publicKey})`.
    Get(GetOptions),
}

impl Ceremony {
    /// The relying party ID.
    pub fn rp_id(&self) -> &str {
        match self {
            Ceremony::Create(o) => &o.rp_id,
            Ceremony::Get(o) => &o.rp_id,
        }
    }
}

/// Clamps a timeout as Chrome does (10 s to 10 min; 5 min by default).
fn clamp_timeout(t: Option<u64>) -> u32 {
    match t {
        Some(t) => t.clamp(10_000, 600_000) as u32,
        None => 300_000,
    }
}

fn bytes_field(v: &Value, key: &str, max: usize) -> Result<Vec<u8>, String> {
    let s = v
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing {key}"))?;
    let b = from_b64url(s).ok_or_else(|| format!("malformed {key}"))?;
    if b.len() > max {
        return Err(format!("{key} too long"));
    }
    Ok(b)
}

fn text_field(v: &Value, key: &str) -> Result<String, String> {
    let s = v.get(key).and_then(Value::as_str).unwrap_or("");
    if s.len() > MAX_BYTES {
        return Err(format!("{key} too long"));
    }
    Ok(s.to_owned())
}

fn descriptors(v: &Value, key: &str) -> Result<Vec<Descriptor>, String> {
    let Some(list) = v.get(key) else {
        return Ok(Vec::new());
    };
    let list = list.as_array().ok_or_else(|| format!("malformed {key}"))?;
    if list.len() > MAX_DESCRIPTORS {
        return Err(format!("too many {key}"));
    }
    list.iter()
        .map(|d| {
            let transports = d
                .get("transports")
                .and_then(Value::as_array)
                .map(|t| {
                    t.iter()
                        .filter_map(Value::as_str)
                        .take(16)
                        .map(|s| s.chars().take(64).collect())
                        .collect()
                })
                .unwrap_or_default();
            Ok(Descriptor {
                id: bytes_field(d, "id", 1023)?,
                transports,
            })
        })
        .collect()
}

/// Parses what a renderer sent for `op` (`create` or `get`); `Err` means
/// the renderer broke the protocol (it validates the same things).
pub fn parse(op: &str, json: &str) -> Result<Ceremony, String> {
    if json.len() > 4 * MAX_BYTES {
        return Err("options too large".into());
    }
    let v: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let rp_id = text_field(&v, "rpId")?;
    let challenge = bytes_field(&v, "challenge", MAX_BYTES)?;
    let timeout_ms = clamp_timeout(v.get("timeout").and_then(Value::as_u64));
    let uv = Requirement::parse(
        v.get("userVerification").and_then(Value::as_str),
        Requirement::Preferred,
    );
    match op {
        "create" => {
            let user_id = bytes_field(&v, "userId", 64)?;
            if user_id.is_empty() {
                return Err("empty user id".into());
            }
            let algs: Vec<i64> = v
                .get("algs")
                .and_then(Value::as_array)
                .ok_or("missing algs")?
                .iter()
                .map(|a| a.as_i64().ok_or("malformed alg"))
                .collect::<Result<_, _>>()?;
            if algs.is_empty() || algs.len() > MAX_ALGS {
                return Err("bad algs".into());
            }
            let attachment = v
                .get("attachment")
                .and_then(Value::as_str)
                .filter(|a| matches!(*a, "platform" | "cross-platform"))
                .map(str::to_owned);
            let attestation = match v.get("attestation").and_then(Value::as_str) {
                Some(a @ ("indirect" | "direct" | "enterprise")) => a.to_owned(),
                _ => "none".to_owned(),
            };
            Ok(Ceremony::Create(CreateOptions {
                rp_id,
                rp_name: text_field(&v, "rpName")?,
                user_id,
                user_name: text_field(&v, "userName")?,
                user_display_name: text_field(&v, "userDisplayName")?,
                challenge,
                algs,
                timeout_ms,
                exclude: descriptors(&v, "exclude")?,
                attachment,
                resident_key: Requirement::parse(
                    v.get("residentKey").and_then(Value::as_str),
                    Requirement::Discouraged,
                ),
                user_verification: uv,
                attestation,
                cred_props: v.get("credProps").and_then(Value::as_bool) == Some(true),
            }))
        }
        "get" => Ok(Ceremony::Get(GetOptions {
            rp_id,
            challenge,
            timeout_ms,
            allow: descriptors(&v, "allow")?,
            user_verification: uv,
        })),
        _ => Err(format!("unknown ceremony {op:?}")),
    }
}

// ---------------------------------------------------------------- caller

/// Who asks: the document's origin, the top-level origin, and whether
/// the document is not same-origin with all its ancestors.
#[derive(Debug, Clone)]
pub struct Caller {
    /// The document's origin (serialized).
    pub origin: String,
    /// The top-level document's origin.
    pub top_origin: String,
    /// Not same-origin with its ancestors.
    pub cross_origin: bool,
}

/// The origin's host, if the origin may use WebAuthn: a secure origin
/// (HTTPS, or `localhost`) whose host is a domain.
fn caller_host(origin: &str) -> Option<Host> {
    let url = Url::parse(origin).ok()?;
    let host = url.host()?.clone();
    let Host::Domain(name) = &host else {
        return None;
    };
    let local = name == "localhost" || name.ends_with(".localhost");
    match url.scheme() {
        "https" => Some(host),
        "http" if local => Some(host),
        _ => None,
    }
}

/// Checks that `caller` may run a ceremony for `rp_id`: a secure origin
/// whose host is a domain, and an RP ID that is that domain or a
/// registrable domain suffix of it (`SecurityError` otherwise).
pub fn check_caller(caller: &Caller, rp_id: &str) -> Result<(), Error> {
    let insecure = || error("SecurityError", "This origin may not use WebAuthn.");
    let host = caller_host(&caller.origin).ok_or_else(insecure)?;
    if !caller.cross_origin && caller.origin != caller.top_origin {
        return Err(insecure());
    }
    if caller.cross_origin && caller_host(&caller.top_origin).is_none() {
        return Err(insecure());
    }
    // A host with a port, an IP address or an invalid domain never
    // matches.
    if rp_id.is_empty() || rp_id.contains([':', '/', ' ']) {
        return Err(error("SecurityError", "The relying party ID is not valid."));
    }
    match host.registrable_domain_suffix(rp_id) {
        Some(Host::Domain(d)) if d == rp_id.to_ascii_lowercase() => Ok(()),
        _ => Err(error(
            "SecurityError",
            "The relying party ID is not a registrable domain suffix of, nor equal to the current domain.",
        )),
    }
}

/// The client data JSON (the spec's serialization, member order
/// included): `kind` is `webauthn.create` or `webauthn.get`.
pub fn client_data_json(kind: &str, challenge: &[u8], caller: &Caller) -> String {
    let s = |v: &str| serde_json::to_string(v).unwrap_or_else(|_| "\"\"".into());
    let mut out = format!(
        "{{\"type\":{},\"challenge\":{},\"origin\":{},\"crossOrigin\":{}",
        s(kind),
        s(&b64url(challenge)),
        s(&caller.origin),
        caller.cross_origin
    );
    if caller.cross_origin {
        out.push_str(&format!(",\"topOrigin\":{}", s(&caller.top_origin)));
    }
    out.push('}');
    out
}

/// SHA-256.
pub fn sha256(data: &[u8]) -> Vec<u8> {
    digest::digest(&digest::SHA256, data).as_ref().to_vec()
}

// --------------------------------------------------------------- results

/// What an authenticator made.
#[derive(Debug, Clone)]
pub struct Created {
    /// The credential ID.
    pub id: Vec<u8>,
    /// The client data JSON.
    pub client_data_json: String,
    /// The attestation object (CBOR).
    pub attestation_object: Vec<u8>,
    /// The transports of the authenticator.
    pub transports: Vec<String>,
    /// `platform` or `cross-platform`.
    pub attachment: Option<String>,
    /// Whether the credential is discoverable, if known (`credProps`).
    pub resident: Option<bool>,
}

/// What an authenticator asserted.
#[derive(Debug, Clone)]
pub struct Asserted {
    /// The credential ID.
    pub id: Vec<u8>,
    /// The client data JSON.
    pub client_data_json: String,
    /// The authenticator data.
    pub authenticator_data: Vec<u8>,
    /// The signature.
    pub signature: Vec<u8>,
    /// The user handle (discoverable credentials).
    pub user_handle: Option<Vec<u8>>,
    /// `platform` or `cross-platform`.
    pub attachment: Option<String>,
}

/// The public key of authenticator data with attested credential data:
/// the COSE key.
fn credential_public_key(auth_data: &[u8]) -> Option<Cbor> {
    // rpIdHash (32), flags (1), signCount (4), AAGUID (16), id length (2).
    let flags = *auth_data.get(32)?;
    if flags & 0x40 == 0 {
        return None;
    }
    let len = usize::from(u16::from_be_bytes([
        *auth_data.get(53)?,
        *auth_data.get(54)?,
    ]));
    let key_at = 55 + len;
    let (key, _) = Cbor::decode(auth_data.get(key_at..)?)?;
    Some(key)
}

fn der_len(out: &mut Vec<u8>, n: usize) {
    if n < 128 {
        out.push(n as u8);
    } else if n < 256 {
        out.extend_from_slice(&[0x81, n as u8]);
    } else {
        out.extend_from_slice(&[0x82, (n >> 8) as u8, n as u8]);
    }
}

fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    der_len(&mut out, content.len());
    out.extend_from_slice(content);
    out
}

fn der_uint(bytes: &[u8]) -> Vec<u8> {
    let trimmed: &[u8] = {
        let i = bytes
            .iter()
            .position(|&b| b != 0)
            .unwrap_or(bytes.len().saturating_sub(1));
        &bytes[i..]
    };
    let mut content = Vec::new();
    if trimmed.first().is_some_and(|b| b & 0x80 != 0) {
        content.push(0);
    }
    content.extend_from_slice(trimmed);
    der(0x02, &content)
}

/// The DER SubjectPublicKeyInfo of a COSE key and its algorithm
/// (`getPublicKey()`; `None` for algorithms it is not defined for).
pub fn spki(key: &Cbor) -> (Option<Vec<u8>>, i64) {
    let int = |k: i64| match key.get(&Cbor::Int(k)) {
        Some(Cbor::Int(v)) => Some(*v),
        _ => None,
    };
    let bytes = |k: i64| match key.get(&Cbor::Int(k)) {
        Some(Cbor::Bytes(v)) => Some(v.clone()),
        _ => None,
    };
    let alg = int(3).unwrap_or(0);
    let out = match alg {
        ES256 => (|| {
            let (x, y) = (bytes(-2)?, bytes(-3)?);
            if int(1)? != 2 || int(-1)? != 1 || x.len() != 32 || y.len() != 32 {
                return None;
            }
            let mut v = vec![
                0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06,
                0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04,
            ];
            v.extend_from_slice(&x);
            v.extend_from_slice(&y);
            Some(v)
        })(),
        EDDSA => (|| {
            let x = bytes(-2)?;
            if int(1)? != 1 || int(-1)? != 6 || x.len() != 32 {
                return None;
            }
            let mut v = vec![
                0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
            ];
            v.extend_from_slice(&x);
            Some(v)
        })(),
        RS256 => (|| {
            let (n, e) = (bytes(-1)?, bytes(-2)?);
            if int(1)? != 3 || n.is_empty() || e.is_empty() || n.len() > 1024 || e.len() > 8 {
                return None;
            }
            let mut rsa = der_uint(&n);
            rsa.extend(der_uint(&e));
            let mut bits = vec![0];
            bits.extend(der(0x30, &rsa));
            let mut content = vec![
                0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05,
                0x00,
            ];
            content.extend(der(0x03, &bits));
            Some(der(0x30, &content))
        })(),
        _ => None,
    };
    (out, alg)
}

impl Created {
    /// What the page gets (JSON, binary as base64url): `id`,
    /// `attachment`, `response` (`clientDataJSON`, `attestationObject`,
    /// `authenticatorData`, `publicKey`, `publicKeyAlgorithm`,
    /// `transports`) and `extensions`. `Err` if the attestation object
    /// is malformed.
    pub fn to_page_json(&self, cred_props: bool) -> Result<String, Error> {
        let bad = || {
            error(
                "NotAllowedError",
                "The authenticator answered with malformed data.",
            )
        };
        let (att, _) = Cbor::decode(&self.attestation_object).ok_or_else(bad)?;
        let Some(Cbor::Bytes(auth_data)) = att.get(&Cbor::Text("authData".into())) else {
            return Err(bad());
        };
        let key = credential_public_key(auth_data).ok_or_else(bad)?;
        let (public_key, alg) = spki(&key);
        let mut extensions = json!({});
        if cred_props {
            extensions["credProps"] = match self.resident {
                Some(rk) => json!({ "rk": rk }),
                None => json!({}),
            };
        }
        let mut transports = self.transports.clone();
        transports.sort();
        transports.dedup();
        Ok(json!({
            "id": b64url(&self.id),
            "attachment": self.attachment,
            "response": {
                "clientDataJSON": b64url(self.client_data_json.as_bytes()),
                "attestationObject": b64url(&self.attestation_object),
                "authenticatorData": b64url(auth_data),
                "publicKey": public_key.map(|k| b64url(&k)),
                "publicKeyAlgorithm": alg,
                "transports": transports,
            },
            "extensions": extensions,
        })
        .to_string())
    }
}

impl Asserted {
    /// What the page gets (JSON, binary as base64url).
    pub fn to_page_json(&self) -> String {
        json!({
            "id": b64url(&self.id),
            "attachment": self.attachment,
            "response": {
                "clientDataJSON": b64url(self.client_data_json.as_bytes()),
                "authenticatorData": b64url(&self.authenticator_data),
                "signature": b64url(&self.signature),
                "userHandle": self.user_handle.as_ref().map(|h| b64url(h)),
            },
            "extensions": {},
        })
        .to_string()
    }
}

// ------------------------------------------------- virtual authenticators

/// A credential of a virtual authenticator.
#[derive(Debug, Clone)]
struct VirtualCredential {
    id: Vec<u8>,
    rp_id: String,
    user_handle: Option<Vec<u8>>,
    pkcs8: Vec<u8>,
    sign_count: u32,
    resident: bool,
    user_name: String,
    user_display_name: String,
}

/// A signal from a relying party
/// (`PublicKeyCredential.signal*()`): hints authenticators may act on.
#[derive(Debug, Clone, PartialEq)]
pub enum Signal {
    /// `signalUnknownCredential()`: the credential is not known.
    Unknown {
        /// The RP ID.
        rp_id: String,
        /// The credential ID.
        id: Vec<u8>,
    },
    /// `signalAllAcceptedCredentials()`: the user's other credentials are
    /// not known.
    Accepted {
        /// The RP ID.
        rp_id: String,
        /// The user handle.
        user_id: Vec<u8>,
        /// The credentials that are.
        ids: Vec<Vec<u8>>,
    },
    /// `signalCurrentUserDetails()`: the user's names.
    Details {
        /// The RP ID.
        rp_id: String,
        /// The user handle.
        user_id: Vec<u8>,
        /// The user name.
        name: String,
        /// The display name.
        display_name: String,
    },
}

impl Signal {
    /// Parses a signal a renderer sent (`kind` and members as the page
    /// gave them, binary as base64url).
    pub fn parse(json: &str) -> Result<Signal, String> {
        if json.len() > 4 * MAX_BYTES {
            return Err("signal too large".into());
        }
        let v: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
        let rp_id = text_field(&v, "rpId")?;
        match v.get("kind").and_then(Value::as_str) {
            Some("unknown") => Ok(Signal::Unknown {
                rp_id,
                id: bytes_field(&v, "credentialId", 1023)?,
            }),
            Some("accepted") => {
                let ids = v
                    .get("ids")
                    .and_then(Value::as_array)
                    .ok_or("missing ids")?;
                if ids.len() > 4 * MAX_DESCRIPTORS {
                    return Err("too many ids".into());
                }
                Ok(Signal::Accepted {
                    rp_id,
                    user_id: bytes_field(&v, "userId", 64)?,
                    ids: ids
                        .iter()
                        .map(|i| i.as_str().and_then(from_b64url).ok_or("malformed id"))
                        .collect::<Result<_, _>>()?,
                })
            }
            Some("details") => Ok(Signal::Details {
                rp_id,
                user_id: bytes_field(&v, "userId", 64)?,
                name: text_field(&v, "name")?,
                display_name: text_field(&v, "displayName")?,
            }),
            _ => Err("unknown signal".into()),
        }
    }

    /// The RP ID.
    pub fn rp_id(&self) -> &str {
        match self {
            Signal::Unknown { rp_id, .. }
            | Signal::Accepted { rp_id, .. }
            | Signal::Details { rp_id, .. } => rp_id,
        }
    }
}

/// A virtual authenticator (WebDriver's `Add Virtual Authenticator`).
#[derive(Debug, Clone)]
struct Virtual {
    id: String,
    ctap2: bool,
    ctap21: bool,
    transport: String,
    has_resident_key: bool,
    has_user_verification: bool,
    is_user_verified: bool,
    credentials: Vec<VirtualCredential>,
}

impl Virtual {
    fn platform(&self) -> bool {
        self.transport == "internal"
    }

    fn attachment(&self) -> String {
        if self.platform() {
            "platform"
        } else {
            "cross-platform"
        }
        .to_owned()
    }

    fn resident_keys(&self) -> bool {
        self.ctap2 && self.has_resident_key
    }

    fn user_verification(&self) -> bool {
        self.ctap2 && self.has_user_verification
    }
}

/// The virtual authenticators of an automation session.
#[derive(Debug, Default)]
pub struct VirtualAuthenticators {
    next: u64,
    list: Vec<Virtual>,
}

fn random(n: usize) -> Vec<u8> {
    let mut v = vec![0; n];
    let _ = SystemRandom::new().fill(&mut v);
    v
}

fn key_pair(pkcs8: &[u8]) -> Option<EcdsaKeyPair> {
    EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8, &SystemRandom::new()).ok()
}

fn cose_es256(public: &[u8]) -> Cbor {
    // Uncompressed point: 0x04 || x || y.
    let (x, y) = public[1..].split_at(32);
    Cbor::Map(vec![
        (Cbor::Int(1), Cbor::Int(2)),
        (Cbor::Int(3), Cbor::Int(ES256)),
        (Cbor::Int(-1), Cbor::Int(1)),
        (Cbor::Int(-2), Cbor::Bytes(x.to_vec())),
        (Cbor::Int(-3), Cbor::Bytes(y.to_vec())),
    ])
}

impl VirtualAuthenticators {
    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// `Add Virtual Authenticator`: returns its ID.
    pub fn add(&mut self, options: &Value) -> Result<String, String> {
        let protocol = options
            .get("protocol")
            .and_then(Value::as_str)
            .ok_or("missing protocol")?;
        let ctap21 = protocol == "ctap2_1";
        let ctap2 = match protocol {
            "ctap1/u2f" => false,
            "ctap2" | "ctap2_1" => true,
            _ => return Err(format!("unsupported protocol {protocol:?}")),
        };
        let transport = options
            .get("transport")
            .and_then(Value::as_str)
            .ok_or("missing transport")?;
        if !matches!(transport, "usb" | "nfc" | "ble" | "internal" | "hybrid") {
            return Err(format!("unsupported transport {transport:?}"));
        }
        let flag = |k: &str| options.get(k).and_then(Value::as_bool).unwrap_or(false);
        self.next += 1;
        let id = format!("virtual-{}", self.next);
        self.list.push(Virtual {
            id: id.clone(),
            ctap2,
            ctap21,
            transport: transport.to_owned(),
            has_resident_key: flag("hasResidentKey"),
            has_user_verification: flag("hasUserVerification"),
            is_user_verified: flag("isUserVerified"),
            credentials: Vec::new(),
        });
        Ok(id)
    }

    /// `Remove Virtual Authenticator`.
    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.list.len();
        self.list.retain(|a| a.id != id);
        self.list.len() != before
    }

    fn find(&mut self, id: &str) -> Result<&mut Virtual, String> {
        self.list
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or_else(|| format!("no virtual authenticator {id:?}"))
    }

    /// `Add Credential`.
    pub fn add_credential(&mut self, id: &str, c: &Value) -> Result<(), String> {
        let a = self.find(id)?;
        let text = |k: &str| c.get(k).and_then(Value::as_str);
        let b64 = |k: &str| text(k).and_then(from_b64url);
        let resident = c.get("isResidentCredential").and_then(Value::as_bool) == Some(true);
        let pkcs8 = b64("privateKey").ok_or("malformed privateKey")?;
        if key_pair(&pkcs8).is_none() {
            return Err("unsupported privateKey".into());
        }
        let user_handle = b64("userHandle");
        if resident && (!a.resident_keys() || user_handle.is_none()) {
            return Err("resident credentials are not supported".into());
        }
        a.credentials.push(VirtualCredential {
            id: b64("credentialId").ok_or("malformed credentialId")?,
            rp_id: text("rpId").ok_or("missing rpId")?.to_owned(),
            user_handle,
            pkcs8,
            sign_count: c.get("signCount").and_then(Value::as_u64).unwrap_or(0) as u32,
            resident,
            user_name: text("userName").unwrap_or("").to_owned(),
            user_display_name: text("userDisplayName").unwrap_or("").to_owned(),
        });
        Ok(())
    }

    /// `Get Credentials`.
    pub fn credentials(&mut self, id: &str) -> Result<Value, String> {
        let a = self.find(id)?;
        Ok(Value::Array(
            a.credentials
                .iter()
                .map(|c| {
                    json!({
                        "credentialId": b64url(&c.id),
                        "isResidentCredential": c.resident,
                        "rpId": c.rp_id,
                        "privateKey": b64url(&c.pkcs8),
                        "userHandle": c.user_handle.as_ref().map(|h| b64url(h)),
                        "signCount": c.sign_count,
                        "userName": c.user_name,
                        "userDisplayName": c.user_display_name,
                    })
                })
                .collect(),
        ))
    }

    /// `Remove Credential`.
    pub fn remove_credential(&mut self, id: &str, credential: &str) -> Result<(), String> {
        let a = self.find(id)?;
        let cid = from_b64url(credential).ok_or("malformed credentialId")?;
        let before = a.credentials.len();
        a.credentials.retain(|c| c.id != cid);
        if a.credentials.len() == before {
            return Err("no such credential".into());
        }
        Ok(())
    }

    /// `Remove All Credentials`.
    pub fn remove_all_credentials(&mut self, id: &str) -> Result<(), String> {
        self.find(id)?.credentials.clear();
        Ok(())
    }

    /// `Set User Verified`.
    pub fn set_user_verified(&mut self, id: &str, verified: bool) -> Result<(), String> {
        self.find(id)?.is_user_verified = verified;
        Ok(())
    }

    /// Whether a user-verifying platform authenticator is present.
    pub fn user_verifying_platform(&self) -> bool {
        self.list
            .iter()
            .any(|a| a.platform() && a.user_verification())
    }

    /// `authenticatorMakeCredential` on the first authenticator that can
    /// (the caller and RP ID were checked).
    pub fn create(&mut self, caller: &Caller, o: &CreateOptions) -> Result<Created, Error> {
        check_caller(caller, &o.rp_id)?;
        let client_data_json = client_data_json("webauthn.create", &o.challenge, caller);
        let a = self
            .list
            .iter_mut()
            .find(|a| {
                o.attachment.as_deref().is_none_or(|w| w == a.attachment())
                    && (o.resident_key != Requirement::Required || a.resident_keys())
                    && (o.user_verification != Requirement::Required || a.user_verification())
            })
            .ok_or_else(not_allowed)?;
        if a.credentials
            .iter()
            .any(|c| c.rp_id == o.rp_id && o.exclude.iter().any(|d| d.id == c.id))
        {
            return Err(error(
                "InvalidStateError",
                "The user attempted to register an authenticator that contains one of the credentials already registered with the relying party.",
            ));
        }
        // An authenticator without a supported algorithm cannot take part.
        if !o.algs.contains(&ES256) {
            return Err(not_allowed());
        }
        let uv = a.user_verification() && o.user_verification != Requirement::Discouraged;
        if uv && !a.is_user_verified && o.user_verification == Requirement::Required {
            return Err(not_allowed());
        }
        let uv = uv && a.is_user_verified;
        let resident = a.resident_keys()
            && match o.resident_key {
                Requirement::Required | Requirement::Preferred => true,
                Requirement::Discouraged => false,
            };
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .map_err(|_| not_allowed())?
            .as_ref()
            .to_vec();
        let pair = key_pair(&pkcs8).ok_or_else(not_allowed)?;
        let id = random(16);
        let none = o.attestation == "none";
        let mut auth_data = sha256(o.rp_id.as_bytes());
        auth_data.push(0x01 | 0x40 | if uv { 0x04 } else { 0 });
        auth_data.extend_from_slice(&0u32.to_be_bytes());
        // AAGUID (zero for `none` attestation and U2F).
        auth_data.extend_from_slice(&[0; 16]);
        auth_data.extend_from_slice(&(id.len() as u16).to_be_bytes());
        auth_data.extend_from_slice(&id);
        auth_data.extend(cose_es256(pair.public_key().as_ref()).encode());
        let (fmt, stmt) = if none {
            ("none", Cbor::Map(Vec::new()))
        } else {
            // Self attestation ("packed", no certificate).
            let mut signed = auth_data.clone();
            signed.extend(sha256(client_data_json.as_bytes()));
            let sig = pair.sign(&rng, &signed).map_err(|_| not_allowed())?;
            (
                "packed",
                Cbor::Map(vec![
                    (Cbor::Text("alg".into()), Cbor::Int(ES256)),
                    (Cbor::Text("sig".into()), Cbor::Bytes(sig.as_ref().to_vec())),
                ]),
            )
        };
        let attestation_object = Cbor::Map(vec![
            (Cbor::Text("fmt".into()), Cbor::Text(fmt.into())),
            (Cbor::Text("attStmt".into()), stmt),
            (Cbor::Text("authData".into()), Cbor::Bytes(auth_data)),
        ])
        .encode();
        a.credentials.push(VirtualCredential {
            id: id.clone(),
            rp_id: o.rp_id.clone(),
            user_handle: resident.then(|| o.user_id.clone()),
            pkcs8,
            sign_count: 0,
            resident,
            user_name: o.user_name.clone(),
            user_display_name: o.user_display_name.clone(),
        });
        // A CTAP 2.0 authenticator that may make every credential
        // discoverable does not say whether this one is.
        let known = a.ctap21 || !a.resident_keys() || resident;
        Ok(Created {
            id,
            client_data_json,
            attestation_object,
            transports: vec![a.transport.clone()],
            attachment: Some(a.attachment()),
            resident: known.then_some(resident),
        })
    }

    /// Acts on a relying party's signal (the caller and RP ID are
    /// checked).
    pub fn signal(&mut self, caller: &Caller, s: &Signal) -> Result<(), Error> {
        check_caller(caller, s.rp_id())?;
        for a in &mut self.list {
            match s {
                Signal::Unknown { rp_id, id } => {
                    a.credentials
                        .retain(|c| !(c.rp_id == *rp_id && c.id == *id));
                }
                Signal::Accepted {
                    rp_id,
                    user_id,
                    ids,
                } => a.credentials.retain(|c| {
                    c.rp_id != *rp_id
                        || c.user_handle.as_deref() != Some(user_id.as_slice())
                        || ids.contains(&c.id)
                }),
                Signal::Details {
                    rp_id,
                    user_id,
                    name,
                    display_name,
                } => {
                    for c in &mut a.credentials {
                        if c.rp_id == *rp_id && c.user_handle.as_deref() == Some(user_id.as_slice())
                        {
                            c.user_name.clone_from(name);
                            c.user_display_name.clone_from(display_name);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// `authenticatorGetAssertion` on the first authenticator with a
    /// matching credential.
    pub fn get(&mut self, caller: &Caller, o: &GetOptions) -> Result<Asserted, Error> {
        check_caller(caller, &o.rp_id)?;
        let client_data_json = client_data_json("webauthn.get", &o.challenge, caller);
        for a in &mut self.list {
            if o.user_verification == Requirement::Required && !a.user_verification() {
                continue;
            }
            let uv = a.user_verification()
                && a.is_user_verified
                && o.user_verification != Requirement::Discouraged;
            if o.user_verification == Requirement::Required && !uv {
                continue;
            }
            let Some(c) = a.credentials.iter_mut().find(|c| {
                c.rp_id == o.rp_id
                    && if o.allow.is_empty() {
                        c.resident
                    } else {
                        o.allow.iter().any(|d| d.id == c.id)
                    }
            }) else {
                continue;
            };
            let pair = key_pair(&c.pkcs8).ok_or_else(not_allowed)?;
            c.sign_count = c.sign_count.wrapping_add(1);
            let mut auth_data = sha256(o.rp_id.as_bytes());
            auth_data.push(0x01 | if uv { 0x04 } else { 0 });
            auth_data.extend_from_slice(&c.sign_count.to_be_bytes());
            let mut signed = auth_data.clone();
            signed.extend(sha256(client_data_json.as_bytes()));
            let signature = pair
                .sign(&SystemRandom::new(), &signed)
                .map_err(|_| not_allowed())?
                .as_ref()
                .to_vec();
            let attachment = Some(if a.transport == "internal" {
                "platform".to_owned()
            } else {
                "cross-platform".to_owned()
            });
            return Ok(Asserted {
                id: c.id.clone(),
                client_data_json,
                authenticator_data: auth_data,
                signature,
                user_handle: c.user_handle.clone().filter(|_| c.resident),
                attachment,
            });
        }
        Err(not_allowed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(origin: &str) -> Caller {
        Caller {
            origin: origin.into(),
            top_origin: origin.into(),
            cross_origin: false,
        }
    }

    #[test]
    fn base64url_round_trips() {
        for n in 0..10 {
            let v: Vec<u8> = (0..n).map(|i| (i * 37) as u8).collect();
            assert_eq!(from_b64url(&b64url(&v)).unwrap(), v);
        }
        assert_eq!(b64url(b"test"), "dGVzdA");
        assert_eq!(from_b64url("not valid"), None);
    }

    #[test]
    fn cbor_round_trips() {
        let v = Cbor::Map(vec![
            (Cbor::Int(1), Cbor::Int(-300)),
            (Cbor::Text("a".into()), Cbor::Bytes(vec![1; 300])),
            (
                Cbor::Int(-1),
                Cbor::Array(vec![Cbor::Bool(true), Cbor::Null]),
            ),
        ]);
        let bytes = v.encode();
        assert_eq!(Cbor::decode(&bytes), Some((v, bytes.len())));
        // Truncated and absurd lengths.
        assert_eq!(Cbor::decode(&bytes[..bytes.len() - 1]), None);
        assert_eq!(
            Cbor::decode(&[0x9b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]),
            None
        );
    }

    #[test]
    fn rp_ids_are_checked_against_the_origin() {
        let c = caller("https://login.example.com");
        assert!(check_caller(&c, "login.example.com").is_ok());
        assert!(check_caller(&c, "example.com").is_ok());
        for bad in [
            "com",
            "other.com",
            "xample.com",
            "login.example.com:443",
            "",
            "a.login.example.com",
        ] {
            assert_eq!(
                check_caller(&c, bad).unwrap_err().0,
                "SecurityError",
                "{bad}"
            );
        }
        // Insecure origins, IP addresses.
        assert!(check_caller(&caller("http://example.com"), "example.com").is_err());
        assert!(check_caller(&caller("https://127.0.0.1"), "127.0.0.1").is_err());
        assert!(check_caller(&caller("http://localhost:8080"), "localhost").is_ok());
        // A same-origin caller must be the top-level origin.
        let mut c = caller("https://a.example.com");
        c.top_origin = "https://b.example.com".into();
        assert!(check_caller(&c, "a.example.com").is_err());
        c.cross_origin = true;
        assert!(check_caller(&c, "a.example.com").is_ok());
    }

    #[test]
    fn client_data_is_serialized_in_order() {
        let mut c = caller("https://example.com");
        assert_eq!(
            client_data_json("webauthn.get", b"test", &c),
            r#"{"type":"webauthn.get","challenge":"dGVzdA","origin":"https://example.com","crossOrigin":false}"#
        );
        c.cross_origin = true;
        c.top_origin = "https://top.\"com".into();
        assert!(
            client_data_json("webauthn.create", b"", &c)
                .ends_with(r#","crossOrigin":true,"topOrigin":"https://top.\"com"}"#)
        );
    }

    #[test]
    fn virtual_authenticator_registers_and_signs() {
        let mut v = VirtualAuthenticators::default();
        let id = v
            .add(&json!({"protocol": "ctap2", "transport": "usb", "hasResidentKey": true, "hasUserVerification": true, "isUserVerified": true}))
            .unwrap();
        let c = caller("https://example.com");
        let create = |exclude: Vec<Descriptor>| CreateOptions {
            rp_id: "example.com".into(),
            rp_name: "Example".into(),
            user_id: vec![1, 2, 3],
            user_name: "u".into(),
            user_display_name: "U".into(),
            challenge: vec![9; 16],
            algs: vec![ES256],
            timeout_ms: 60_000,
            exclude,
            attachment: None,
            resident_key: Requirement::Required,
            user_verification: Requirement::Preferred,
            attestation: "none".into(),
            cred_props: true,
        };
        let made = v.create(&c, &create(Vec::new())).unwrap();
        let page: Value = serde_json::from_str(&made.to_page_json(true).unwrap()).unwrap();
        assert_eq!(page["response"]["publicKeyAlgorithm"], ES256);
        assert_eq!(page["extensions"]["credProps"]["rk"], true);
        let spki = from_b64url(page["response"]["publicKey"].as_str().unwrap()).unwrap();
        assert_eq!(spki.len(), 91);
        // Excluded.
        let again = v.create(
            &c,
            &create(vec![Descriptor {
                id: made.id.clone(),
                transports: Vec::new(),
            }]),
        );
        assert_eq!(again.unwrap_err().0, "InvalidStateError");
        // Discoverable assertion, verified with the public key.
        let get = GetOptions {
            rp_id: "example.com".into(),
            challenge: vec![7; 16],
            timeout_ms: 60_000,
            allow: Vec::new(),
            user_verification: Requirement::Required,
        };
        let got = v.get(&c, &get).unwrap();
        assert_eq!(got.id, made.id);
        assert_eq!(got.user_handle.as_deref(), Some(&[1u8, 2, 3][..]));
        let mut signed = got.authenticator_data.clone();
        signed.extend(sha256(got.client_data_json.as_bytes()));
        let point = &spki[26..];
        ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_ASN1, point)
            .verify(&signed, &got.signature)
            .unwrap();
        assert_eq!(got.authenticator_data[32], 0x05);
        assert_eq!(&got.authenticator_data[33..37], &[0, 0, 0, 1]);
        // Another RP, a removed authenticator: not allowed.
        let mut other = get.clone();
        other.rp_id = "other.com".into();
        assert_eq!(
            v.get(&caller("https://other.com"), &other).unwrap_err().0,
            "NotAllowedError"
        );
        assert!(v.remove(&id));
        assert_eq!(v.get(&c, &get).unwrap_err().0, "NotAllowedError");
    }

    #[test]
    fn renderer_options_are_bounded() {
        assert!(
            parse(
                "create",
                r#"{"rpId":"a.com","challenge":"AA","userId":"","algs":[-7]}"#
            )
            .is_err()
        );
        assert!(
            parse(
                "create",
                r#"{"rpId":"a.com","challenge":"AA","userId":"AA","algs":[]}"#
            )
            .is_err()
        );
        assert!(parse("get", r#"{"rpId":"a.com","challenge":"!!"}"#).is_err());
        assert!(parse("sign", r#"{"rpId":"a.com","challenge":"AA"}"#).is_err());
        let Ceremony::Get(g) =
            parse("get", r#"{"rpId":"a.com","challenge":"AA","timeout":1}"#).unwrap()
        else {
            panic!()
        };
        assert_eq!(g.timeout_ms, 10_000);
    }
}
