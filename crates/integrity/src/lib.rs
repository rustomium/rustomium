//! Subresource Integrity, without the network or a document: what the
//! network service, the script engine and the loader share.
//!
//! - [`Metadata`]: the `integrity` metadata of a request, digests
//!   (`sha256-…`) and public keys (`ed25519-…`).
//! - [`digest`]: the `Unencoded-Digest` header of a response.
//! - [`signature`]: HTTP message signatures of responses and the
//!   `Accept-Signature` request header.
//! - [`policy`]: the `Integrity-Policy` headers and `Reporting-Endpoints`.
//! - [`fields`]: structured field values, which all these headers are.
//!
//! <https://w3c.github.io/webappsec-subresource-integrity/>,
//! <https://wicg.github.io/signature-based-sri/>

pub mod base64;
pub mod digest;
pub mod fields;
pub mod policy;
pub mod signature;

use sha2::Digest as _;

/// The supported hash functions, from the weakest to the strongest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Algorithm {
    /// SHA-256.
    Sha256,
    /// SHA-384.
    Sha384,
    /// SHA-512.
    Sha512,
}

impl Algorithm {
    fn parse(token: &str) -> Option<Algorithm> {
        match token.to_ascii_lowercase().as_str() {
            "sha256" => Some(Algorithm::Sha256),
            "sha384" => Some(Algorithm::Sha384),
            "sha512" => Some(Algorithm::Sha512),
            _ => None,
        }
    }

    /// The digest of `bytes`.
    pub fn digest(self, bytes: &[u8]) -> Vec<u8> {
        match self {
            Algorithm::Sha256 => sha2::Sha256::digest(bytes).to_vec(),
            Algorithm::Sha384 => sha2::Sha384::digest(bytes).to_vec(),
            Algorithm::Sha512 => sha2::Sha512::digest(bytes).to_vec(),
        }
    }
}

/// An Ed25519 public key.
pub type PublicKey = [u8; 32];

/// The items of integrity metadata: the algorithm token and the value of
/// each, without its options (`?…`).
fn items(metadata: &str) -> impl Iterator<Item = (&str, &str)> {
    metadata.split_ascii_whitespace().map(|item| {
        let expression = item.split('?').next().unwrap_or(item);
        expression.split_once('-').unwrap_or((expression, ""))
    })
}

/// Parsed integrity metadata.
///
/// Items of an unknown algorithm and items whose value is not one (no
/// base64 digits, a key of another length) are ignored, as the other
/// browsers do and WPT asks for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Metadata {
    /// The digests; `None` is base64 that decodes to nothing: it matches
    /// no resource.
    hashes: Vec<(Algorithm, Option<Vec<u8>>)>,
    keys: Vec<PublicKey>,
}

impl Metadata {
    /// Parses the value of an `integrity` attribute.
    pub fn parse(metadata: &str) -> Metadata {
        let mut out = Metadata::default();
        for (token, value) in items(metadata) {
            if let Some(algorithm) = Algorithm::parse(token) {
                let digits = value.trim_end_matches('=');
                let base64 = |b: u8| b.is_ascii_alphanumeric() || b"+/-_".contains(&b);
                if !digits.is_empty() && digits.bytes().all(base64) {
                    out.hashes.push((algorithm, base64::decode(value)));
                }
            } else if token.eq_ignore_ascii_case("ed25519")
                && let Some(key) = base64::decode(value).and_then(|k| k.try_into().ok())
                && !out.keys.contains(&key)
            {
                out.keys.push(key);
            }
        }
        out
    }

    /// Whether nothing usable was found: every response matches.
    pub fn is_empty(&self) -> bool {
        self.hashes.is_empty() && self.keys.is_empty()
    }

    /// The public keys, each once, in order.
    pub fn keys(&self) -> &[PublicKey] {
        &self.keys
    }

    /// Whether a resource matches: `bytes` have one of the digests of the
    /// strongest algorithm listed, and one of the keys listed is in
    /// `signed_by`, the keys the response is known to be signed with. A
    /// kind that is not listed asks for nothing.
    pub fn matches(&self, bytes: &[u8], signed_by: &[PublicKey]) -> bool {
        self.digests_match(bytes)
            && (self.keys.is_empty() || self.keys.iter().any(|k| signed_by.contains(k)))
    }

    /// Whether `bytes` have one of the digests of the strongest algorithm
    /// listed (or none is listed), whatever keys are listed.
    pub fn digests_match(&self, bytes: &[u8]) -> bool {
        self.hashes
            .iter()
            .map(|(a, _)| *a)
            .max()
            .is_none_or(|strongest| {
                let actual = strongest.digest(bytes);
                self.hashes
                    .iter()
                    .any(|(a, d)| *a == strongest && d.as_deref() == Some(&actual))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Digests of "alert('Hello, world.');" (the specification's example).
    const BODY: &[u8] = b"alert('Hello, world.');";
    const SHA384: &str = "sha384-H8BRh8j48O9oYatfu5AZzq6A9RINhZO5H16dQZngK7T62em8MUt1FLm52t+eX6xO";

    fn matches(metadata: &str, bytes: &[u8]) -> bool {
        Metadata::parse(metadata).matches(bytes, &[])
    }

    #[test]
    fn the_strongest_algorithm_decides() {
        assert!(matches(SHA384, BODY));
        assert!(!matches(SHA384, b"alert('Hello, world!');"));
        // A wrong digest of the same strength does not matter...
        assert!(matches(&format!("sha384-AAAA {SHA384}"), BODY));
        // ...nor does a weaker one, but a stronger one decides.
        assert!(matches(&format!("sha256-AAAA {SHA384}"), BODY));
        assert!(!matches(&format!("{SHA384} sha512-AAAA"), BODY));
        // (Base64 that decodes to nothing is a wrong digest too.)
        assert!(!matches(&format!("{SHA384} sha512-AAAAA"), BODY));
    }

    #[test]
    fn spellings_of_the_metadata() {
        // base64url, options, letter case and surrounding white space.
        let url = SHA384.replacen("sha384-", "", 1).replace('+', "-");
        assert!(matches(&format!("sha384-{url}"), BODY));
        assert!(matches(&format!("\n {SHA384}?ct=text/javascript\t"), BODY));
        assert!(matches(&SHA384.replace("sha384", "SHA384"), BODY));
        assert!(!matches(&SHA384.replace("sha384", "SHA384"), b""));
    }

    #[test]
    fn what_is_no_metadata_is_ignored() {
        for nothing in [
            "",
            "md5-AAAA foobar",
            "sha256",
            "sha256-",
            "sha256-...",
            "?-=",
            "-hash",
            "-",
            "-?",
            "ed25519-!!!",
            "ed25519-???",
            "ed25519-AAAA",
        ] {
            assert!(Metadata::parse(nothing).is_empty(), "{nothing}");
            assert!(matches(nothing, BODY), "{nothing}");
        }
    }

    #[test]
    fn keys_and_digests_must_both_match() {
        let (a, b) = ([1u8; 32], [2u8; 32]);
        let key = |k: &PublicKey| format!("ed25519-{}", base64::encode(k));
        let one = Metadata::parse(&format!("{} {}", key(&a), key(&a)));
        assert_eq!(one.keys(), [a]);
        assert!(one.matches(BODY, &[b, a]));
        assert!(!one.matches(BODY, &[b]));
        assert!(!one.matches(BODY, &[]));
        let both = Metadata::parse(&format!("{} {SHA384}", key(&a)));
        assert!(both.matches(BODY, &[a]));
        assert!(!both.matches(b"x", &[a]));
        assert!(!both.matches(BODY, &[]));
    }
}
