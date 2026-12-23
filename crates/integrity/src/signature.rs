//! Signed responses: HTTP message signatures (RFC 9421) with the profile
//! of signature-based integrity, which signs the `Unencoded-Digest` of the
//! response with an Ed25519 key.
//!
//! A response is checked whether or not the page asked for a signature:
//! one it carries must be good, or the response is a network error.

use rustomium_url::Url;

use crate::fields::{
    self, Item, Member, Params, get, parse_dictionary, serialize_dictionary, serialize_member,
    serialize_params,
};
use crate::{Metadata, PublicKey, base64, digest};

/// The `tag` of the signatures checked: the specification's, and the one
/// it had before, which servers (and WPT) use.
const TAGS: [&str; 2] = ["ed25519-integrity", "sri"];

/// The components a signature covers.
type Components = [(Item, Params)];

/// A response as received, with the request it answers.
pub struct Exchange<'a> {
    /// The request's method.
    pub method: &'a str,
    /// The URL requested (after redirects: the last one).
    pub url: &'a Url,
    /// The response's status.
    pub status: u16,
    /// The value of a response header (lines joined with `, `).
    pub header: &'a dyn Fn(&str) -> Option<String>,
    /// The body, decoded.
    pub body: &'a [u8],
    /// The time, in seconds since the Unix epoch.
    pub now: i64,
}

impl std::fmt::Debug for Exchange<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Exchange")
            .field("url", &self.url.href())
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

/// Whether the headers of a response ask for checks, which need its whole
/// body ([`check`]).
pub fn asks_for_checks(header: &dyn Fn(&str) -> Option<String>) -> bool {
    header("unencoded-digest").is_some()
        || (header("signature").is_some() && header("signature-input").is_some())
}

/// Checks the digest and the signatures a response carries: the keys it is
/// signed with, or why it must be refused.
pub fn check(exchange: &Exchange<'_>) -> Result<Vec<PublicKey>, String> {
    let digests = digest::enforceable((exchange.header)("unencoded-digest").as_deref());
    if let Some(digests) = &digests {
        digest::check(digests, exchange.body)?;
    }
    let dictionary = |name| (exchange.header)(name).and_then(|v| parse_dictionary(&v));
    let (Some(inputs), Some(signatures)) = (dictionary("signature-input"), dictionary("signature"))
    else {
        return Ok(Vec::new());
    };
    let mut keys = Vec::new();
    for (label, input) in &inputs {
        let Some(Member::Item(Item::Bytes(signature), _)) = get(&signatures, label) else {
            continue;
        };
        let Some((components, params, key)) = profile(input) else {
            continue;
        };
        let refuse = |why: &str| Err(format!("its signature '{label}' {why}"));
        if digests.is_none() {
            return refuse("covers no usable Unencoded-Digest header");
        }
        if let Some(Item::Integer(expires)) = get(params, "expires")
            && *expires < exchange.now
        {
            return refuse("has expired");
        }
        let Some(mut base) = signature_base(components, exchange) else {
            return refuse("covers a component the response does not have");
        };
        base.push_str("\"@signature-params\": ");
        base.push_str(&serialize_member(input));
        if !verify_message(&key, base.as_bytes(), signature) {
            return refuse("is not valid");
        }
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    Ok(keys)
}

/// The components, parameters and key of a signature of this profile;
/// other signatures are none of the browser's business.
fn profile(input: &Member) -> Option<(&Components, &Params, PublicKey)> {
    let Member::List(components, params) = input else {
        return None;
    };
    let digest = (
        Item::String("unencoded-digest".into()),
        vec![("sf".into(), Item::Boolean(true))],
    );
    if !components.contains(&digest) || get(params, "alg").is_some() {
        return None;
    }
    let Some(Item::String(tag)) = get(params, "tag") else {
        return None;
    };
    let Some(Item::String(key)) = get(params, "keyid") else {
        return None;
    };
    let key = base64::decode(key)?.try_into().ok()?;
    TAGS.contains(&tag.as_str())
        .then_some((components.as_slice(), params, key))
}

/// The lines of the signature base (RFC 9421 §2.5) for `components`;
/// `None` if one is missing, repeated or not supported.
fn signature_base(components: &Components, exchange: &Exchange<'_>) -> Option<String> {
    let mut out = String::new();
    for (i, (name, params)) in components.iter().enumerate() {
        if components[..i].contains(&(name.clone(), params.clone())) {
            return None;
        }
        let Item::String(component) = name else {
            return None;
        };
        let only =
            |flag: &str| matches!(params.as_slice(), [(n, Item::Boolean(true))] if n == flag);
        let value = match component.as_str() {
            "@status" if params.is_empty() => exchange.status.to_string(),
            derived if derived.starts_with('@') => {
                if !only("req") {
                    return None;
                }
                request_component(derived, exchange)?
            }
            header if header.bytes().any(|b| b.is_ascii_uppercase()) => return None,
            header => {
                let value = (exchange.header)(header)?;
                if header == "unencoded-digest" && only("sf") {
                    serialize_dictionary(&parse_dictionary(&value)?)
                } else if params.is_empty() {
                    value.trim_matches([' ', '\t']).to_owned()
                } else {
                    return None;
                }
            }
        };
        out.push_str(&fields::serialize_item(name));
        out.push_str(&serialize_params(params));
        out.push_str(": ");
        out.push_str(&value);
        out.push('\n');
    }
    Some(out)
}

/// A derived component of the request (RFC 9421 §2.2).
fn request_component(name: &str, exchange: &Exchange<'_>) -> Option<String> {
    let href = exchange.url.without_fragment().href();
    // (`URL.search` does not tell `/?` from `/`.)
    let query = href.split_once('?').map(|(_, q)| q);
    Some(match name {
        "@method" => exchange.method.to_owned(),
        "@target-uri" => href,
        "@authority" => exchange.url.host_with_port(),
        "@scheme" => exchange.url.scheme().to_owned(),
        "@path" => exchange.url.pathname(),
        "@query" => format!("?{}", query.unwrap_or_default()),
        "@request-target" => match query {
            Some(q) => format!("{}?{q}", exchange.url.pathname()),
            None => exchange.url.pathname(),
        },
        _ => return None,
    })
}

fn verify_message(key: &PublicKey, message: &[u8], signature: &[u8]) -> bool {
    let Ok(signature) = ed25519_dalek::Signature::from_slice(signature) else {
        return false;
    };
    ed25519_dalek::VerifyingKey::from_bytes(key)
        .is_ok_and(|key| key.verify_strict(message, &signature).is_ok())
}

/// [`check`], for a request that needs a signature of one of `keys` (empty:
/// none needed). `Err` is why the response is a network error.
pub fn check_signed_by(exchange: &Exchange<'_>, keys: &[PublicKey]) -> Result<(), String> {
    let refuse = |why: &str| {
        Err(format!(
            "the response of '{}' failed its integrity check: {why}",
            exchange.url.href()
        ))
    };
    match check(exchange) {
        Err(why) => refuse(&why),
        Ok(signed_by) if !keys.is_empty() && !keys.iter().any(|k| signed_by.contains(k)) => {
            refuse("it is not signed with a key of the request's integrity metadata")
        }
        Ok(_) => Ok(()),
    }
}

/// The `Accept-Signature` header of a request whose integrity metadata
/// lists `keys`: the signatures asked for, one for each (`None`: no keys).
pub fn accept_signature(keys: &[PublicKey]) -> Option<String> {
    let wanted: Vec<String> = keys
        .iter()
        .enumerate()
        .map(|(i, key)| {
            format!(
                "sig{i}=(\"unencoded-digest\";sf);keyid=\"{}\";tag=\"{}\"",
                base64::encode(key),
                TAGS[0]
            )
        })
        .collect();
    (!wanted.is_empty()).then(|| wanted.join(", "))
}

/// Whether an inline script may run, given its `signature` attribute
/// (signatures of its text, `ed25519-…`) and its integrity metadata: a
/// signed script needs a key listed there that made one of the signatures.
pub fn inline_allowed(signature: &str, metadata: &str, text: &str) -> bool {
    let signatures: Vec<Vec<u8>> = crate::items(signature)
        .filter(|(token, _)| token.eq_ignore_ascii_case("ed25519"))
        .filter_map(|(_, value)| base64::decode(value))
        .filter(|s| s.len() == 64)
        .collect();
    signatures.is_empty()
        || Metadata::parse(metadata).keys().iter().any(|key| {
            signatures
                .iter()
                .any(|s| verify_message(key, text.as_bytes(), s))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    // The Ed25519 test key of RFC 9421, and responses signed with it
    // (WPT `subresource-integrity/signatures`).
    const KEY: &str = "JrQLj5P/89iXES9+vFgrIy29clF9CC/oPPsw3c5D0bs=";
    const BODY: &str = "window.hello = `world`;";
    const DIGEST: &str = "sha-256=:PZJ+9CdAAIacg7wfUe4t/RkDQJVKM0mCZ2K7qiRhHFc=:";

    fn run(
        body: &str,
        url: &str,
        status: u16,
        headers: &[(&str, String)],
    ) -> Result<usize, String> {
        let find = |name: &str| {
            headers
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.clone())
        };
        check(&Exchange {
            method: "GET",
            url: &Url::parse(url).expect("parses"),
            status,
            header: &find,
            body: body.as_bytes(),
            now: 1_800_000_000,
        })
        .map(|keys| keys.len())
    }

    fn signed(components: &str, extra: &str, signature: &str) -> Vec<(&'static str, String)> {
        vec![
            ("content-type", "application/javascript".into()),
            ("unencoded-digest", DIGEST.into()),
            (
                "signature-input",
                format!("s=({components});keyid=\"{KEY}\";tag=\"sri\"{extra}"),
            ),
            ("signature", format!("s=:{signature}:")),
        ]
    }

    const PLAIN: &str =
        "A1wOGCGrcfN34uMe2Umt7hJ6Su1MQFUL1QuT5nmk1R8I761eXUt2Zv4D5fOt1h1+4DlHPiA1FVwfJLbwlWnpBw==";
    const URL: &str = "https://a.test/subresource-integrity/signatures/resource.py?x=1";

    #[test]
    fn good_signatures_name_their_key() {
        let digest = r#""unencoded-digest";sf"#;
        for (components, extra, signature) in [
            (digest.to_owned(), "", PLAIN),
            (
                digest.to_owned(),
                ";unknown=1",
                "eZ2DGIHUsTNMxFReOMkbOrTmn+CqDckCZ5/635x1Apl2ws0nA+qZcHqZFMdjBvcGw0WElh3zYD0ynkQ+cHiWCA==",
            ),
            (
                format!(r#"{digest} "content-type""#),
                "",
                "OuJoPVjT+cucaPpFGs3hyhdOGcEEgCAaLefYWCwEGdsBFunmFAT6hbMTg/vmhLM3raZKKzWqjFkzinWtia8fAA==",
            ),
            (
                format!(r#"{digest} "@path";req"#),
                "",
                "+sRkplliS3TanqASHirBTokxhOn6fRTodc7i6Q6PUMsSPP0RJ2Xdb/woWz0+JXaBXAfa55qj+N9paXP5j7DFCw==",
            ),
            (
                format!(r#"{digest} "@scheme";req"#),
                "",
                "lMzR8lIXYG0Iz0MmTXcRTcBfNw6TgBAPfaNLAU1LzsxWC5dlez8SNe7aCW7avHTWKgaqTGBCMW1LgxkHlijgDA==",
            ),
            (
                format!(r#"{digest} "@status""#),
                "",
                "BRhRykdW61eK1iEf+ZU+Skf1ErVh8DhogWlPISe3iR7ITX4eryLZwaTAzjsoijRo79gGWnvC8ZIPJoZkByNeBw==",
            ),
        ] {
            let headers = signed(&components, extra, signature);
            assert_eq!(run(BODY, URL, 200, &headers), Ok(1), "{components}{extra}");
            // The same signature does not cover anything else.
            assert!(run("other", URL, 200, &headers).is_err(), "{components}");
        }
    }

    #[test]
    fn the_query_as_requested_is_signed() {
        let components = r#""unencoded-digest";sf "@query";req"#;
        let body = r#"{"hello": "world"}"#;
        for (query, signature) in [
            (
                "?",
                "nddn9dgy3sPXvxoBcV5jxwCgejS3FOIuzXRmQ05V321MnArHDd1BydFm5Na3Q0gUNQFsBJus4+x8+VkTIjlFBA==",
            ),
            (
                "?test=ü",
                "TMyMXXE6Pw0wBzeuBpaEOr9RI3WaZLNB7Rhu1euibMqTcp35y7JM3bWZICb7keSGZBvWbidbxrWfWFSsw+J0CA==",
            ),
        ] {
            let mut headers = signed(components, "", signature);
            headers[1].1 = "sha-256=:X48E9qOokqqrvdts8nOJRJN3OWDUoyWxBf7kbu9DBPE=:".into();
            assert_eq!(
                run(body, &format!("https://a.test/q{query}"), 200, &headers),
                Ok(1),
                "{query}"
            );
        }
    }

    #[test]
    fn bad_signatures_refuse_the_response() {
        let digest = r#""unencoded-digest";sf"#;
        let zero = base64::encode(&[0; 64]);
        assert!(run(BODY, URL, 200, &signed(digest, "", &zero)).is_err());
        assert!(run(BODY, URL, 200, &signed(digest, "", "AAAA")).is_err());
        assert!(
            run(
                BODY,
                URL,
                200,
                &signed(digest, ";expires=1700000000", PLAIN)
            )
            .is_err()
        );
        for components in [r#""x-missing""#, r#""@path""#, r#""@nothing";req"#, digest] {
            let headers = signed(&format!("{digest} {components}"), "", PLAIN);
            assert!(run(BODY, URL, 200, &headers).is_err(), "{components}");
        }
        // Without a digest nothing ties the signature to the content.
        let mut headers = signed(digest, "", PLAIN);
        headers.remove(1);
        assert!(run(BODY, URL, 200, &headers).is_err());
    }

    #[test]
    fn other_signatures_are_ignored() {
        let digest = r#""unencoded-digest";sf"#;
        let zero = base64::encode(&[0; 64]);
        for (components, extra) in [("\"content-type\"", ""), (digest, ";alg=\"ed25519\"")] {
            assert_eq!(
                run(BODY, URL, 200, &signed(components, extra, &zero)),
                Ok(0)
            );
        }
        let mut headers = signed(digest, "", &zero);
        headers[2].1 = headers[2].1.replace("\"sri\"", "\"other\"");
        assert_eq!(run(BODY, URL, 200, &headers), Ok(0));
        headers[2].1 = "not a dictionary".into();
        assert_eq!(run(BODY, URL, 200, &headers), Ok(0));
    }

    #[test]
    fn digests_are_enforced_alone() {
        let with = |v: &str| vec![("unencoded-digest", v.to_owned())];
        let zero = base64::encode(&[0; 32]);
        assert_eq!(run(BODY, URL, 200, &with(DIGEST)), Ok(0));
        assert!(run("other", URL, 200, &with(DIGEST)).is_err());
        assert!(
            run(
                BODY,
                URL,
                200,
                &with(&format!("{DIGEST}, sha-512=:{zero}:"))
            )
            .is_err()
        );
        // Unknown digests and malformed headers say nothing.
        assert_eq!(run(BODY, URL, 200, &with("md5=:AAAA:")), Ok(0));
        assert_eq!(run(BODY, URL, 200, &with("sha-256=AAAA=")), Ok(0));
    }

    #[test]
    fn signatures_are_asked_for_by_key() {
        let accept = |m: &str| accept_signature(Metadata::parse(m).keys());
        assert_eq!(accept("sha256-AAAA ed25519-AAAA"), None);
        assert_eq!(
            accept(&format!("ed25519-{KEY} x ed25519-{KEY}")).expect("a key"),
            format!("sig0=(\"unencoded-digest\";sf);keyid=\"{KEY}\";tag=\"ed25519-integrity\"")
        );
    }

    #[test]
    fn signed_inline_scripts_need_their_key() {
        let key = format!("ed25519-{KEY}");
        assert!(inline_allowed("", "", "x"));
        assert!(inline_allowed("invalid-signature", &key, "x"));
        // (WPT `signatures/tentative/inline.html`.)
        let text = "\n    tests[\"valid signature, valid integrity\"].done();\n  ";
        let signature = "ed25519-O5fHCyO+T2JZZ91UUFFkkAtKW9mAOQRN2PpSUTXksBBNdX7uYE5d+bupx96arn+6SVRGm2PD8kSsbd6FNHG3AQ==";
        assert!(inline_allowed(signature, &key, text));
        assert!(!inline_allowed(signature, &key, "x"));
        assert!(!inline_allowed(signature, "", text));
    }
}
