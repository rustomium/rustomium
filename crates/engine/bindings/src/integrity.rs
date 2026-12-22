//! Subresource Integrity: the `integrity` metadata of `fetch()`, `<script>`,
//! `<link rel=stylesheet>` and import maps, checked against the bytes of a
//! response before anything uses them.
//!
//! A response is refused when it does not match, and when it is opaque: a
//! page may not learn about a cross-origin resource by guessing its digest,
//! so the check needs CORS.
//!
//! <https://w3c.github.io/webappsec-subresource-integrity/>

use oxide_js::vm::{CallCtx, JsResult, Value, Vm};
use sha2::Digest as _;

/// The supported hash functions, from the weakest to the strongest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Algorithm {
    Sha256,
    Sha384,
    Sha512,
}

impl Algorithm {
    fn parse(token: &str) -> Option<Algorithm> {
        [
            ("sha256", Algorithm::Sha256),
            ("sha384", Algorithm::Sha384),
            ("sha512", Algorithm::Sha512),
        ]
        .into_iter()
        .find(|(name, _)| token.eq_ignore_ascii_case(name))
        .map(|(_, a)| a)
    }

    fn digest(self, bytes: &[u8]) -> Vec<u8> {
        match self {
            Algorithm::Sha256 => sha2::Sha256::digest(bytes).to_vec(),
            Algorithm::Sha384 => sha2::Sha384::digest(bytes).to_vec(),
            Algorithm::Sha512 => sha2::Sha512::digest(bytes).to_vec(),
        }
    }
}

/// The digest a base64 or base64url value stands for (padding optional, as
/// in the other browsers); `None` if it is neither.
fn decode(value: &str) -> Option<Vec<u8>> {
    if value.contains(|c: char| c.is_ascii_whitespace()) {
        return None;
    }
    let standard: Vec<u8> = value
        .bytes()
        .map(|b| match b {
            b'-' => b'+',
            b'_' => b'/',
            b => b,
        })
        .collect();
    crate::workers::forgiving_base64(&standard)
}

/// "Do bytes match metadataList?": whether `bytes` have one of the digests
/// `metadata` lists for the strongest algorithm it names. Metadata without
/// any supported algorithm matches everything; a digest that is not base64
/// matches nothing.
pub fn matches(metadata: &str, bytes: &[u8]) -> bool {
    let expected: Vec<(Algorithm, &str)> = metadata
        .split_ascii_whitespace()
        .filter_map(|item| {
            let expression = item.split('?').next().unwrap_or(item);
            let (token, value) = expression.split_once('-').unwrap_or((expression, ""));
            Some((Algorithm::parse(token)?, value))
        })
        .collect();
    let Some(strongest) = expected.iter().map(|(a, _)| *a).max() else {
        return true;
    };
    let actual = strongest.digest(bytes);
    expected
        .iter()
        .filter(|(a, _)| *a == strongest)
        .any(|(_, value)| decode(value).is_some_and(|d| d == actual))
}

/// Checks the response of a request with integrity `metadata` (Fetch "main
/// fetch"): `Err` is why it must be treated as a network error, for the
/// console. Empty metadata accepts every response.
pub fn check(metadata: &str, url: &str, opaque: bool, body: &[u8]) -> Result<(), String> {
    if metadata.is_empty() {
        Ok(())
    } else if opaque {
        Err(format!(
            "Subresource Integrity: the resource '{url}' has an integrity attribute, but the \
             request was not made with CORS. The resource has been blocked because its integrity \
             cannot be checked."
        ))
    } else if matches(metadata, body) {
        Ok(())
    } else {
        Err(format!(
            "Subresource Integrity: none of the digests in the integrity metadata of '{url}' \
             match its content. The resource has been blocked."
        ))
    }
}

/// `N.integrityError(metadata, url, body)`: why the response of a `fetch()`
/// must be refused, or `undefined`. `body` is an `ArrayBuffer`, or `null` for
/// a response without a readable body.
pub(crate) fn n_integrity_error(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let metadata = vm.to_string(&c.arg(0))?.to_rust_string();
    let url = vm.to_string(&c.arg(1))?.to_rust_string();
    let body = c.arg(2);
    let opaque = matches!(body, Value::Null | Value::Undefined);
    let bytes = crate::view::bytes_of(vm, &body)?.unwrap_or_default();
    Ok(match check(&metadata, &url, opaque, &bytes) {
        Ok(()) => Value::Undefined,
        Err(why) => Value::str(&why),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Digests of "alert('Hello, world.');" (the specification's example).
    const BODY: &[u8] = b"alert('Hello, world.');";
    const SHA384: &str = "sha384-H8BRh8j48O9oYatfu5AZzq6A9RINhZO5H16dQZngK7T62em8MUt1FLm52t+eX6xO";

    #[test]
    fn the_strongest_algorithm_decides() {
        assert!(matches(SHA384, BODY));
        assert!(!matches(SHA384, b"alert('Hello, world!');"));
        // A wrong digest of the same strength does not matter...
        let wrong = "sha384-AAAA";
        assert!(matches(&format!("{wrong} {SHA384}"), BODY));
        // ...nor does a weaker one, but a stronger one decides.
        assert!(matches(&format!("sha256-AAAA {SHA384}"), BODY));
        assert!(!matches(&format!("{SHA384} sha512-AAAA"), BODY));
    }

    #[test]
    fn spellings_of_the_metadata() {
        // base64url, options, letter case and surrounding white space.
        let url = SHA384.replacen("sha384-", "", 1).replace('+', "-");
        assert!(matches(&format!("sha384-{url}"), BODY));
        assert!(matches(&format!("\n {SHA384}?ct=text/javascript\t"), BODY));
        assert!(matches(&SHA384.replace("sha384", "SHA384"), BODY));
    }

    #[test]
    fn unknown_algorithms_are_ignored_and_bad_digests_never_match() {
        assert!(matches("", BODY));
        assert!(matches("md5-AAAA foobar", BODY));
        for bad in ["sha256-", "sha256", "sha256-%%%%"] {
            assert!(!matches(bad, BODY), "{bad}");
            assert!(!matches(bad, b""), "{bad}");
        }
    }

    #[test]
    fn opaque_responses_are_refused() {
        assert!(check("", "u", true, b"").is_ok());
        assert!(check(SHA384, "u", false, BODY).is_ok());
        assert!(check(SHA384, "u", true, BODY).is_err());
        assert!(check(SHA384, "u", false, b"x").is_err());
    }
}
