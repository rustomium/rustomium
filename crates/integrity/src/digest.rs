//! The `Unencoded-Digest` response header: digests of the content before
//! any content coding.

use crate::Algorithm;
use crate::fields::{Dictionary, Item, Member, get, parse_dictionary};

/// The digests of the header a browser enforces.
const ENFORCED: [(&str, Algorithm); 2] = [
    ("sha-256", Algorithm::Sha256),
    ("sha-512", Algorithm::Sha512),
];

/// Parses the header, if it has a digest that is enforced (a malformed
/// header has none).
pub(crate) fn enforceable(header: Option<&str>) -> Option<Dictionary> {
    let digests = parse_dictionary(header?)?;
    ENFORCED
        .iter()
        .any(|(name, _)| matches!(get(&digests, name), Some(Member::Item(Item::Bytes(_), _))))
        .then_some(digests)
}

/// Checks `body` against every enforced digest of the header; `Err` is why
/// the response must be refused.
pub(crate) fn check(digests: &Dictionary, body: &[u8]) -> Result<(), String> {
    for (name, algorithm) in ENFORCED {
        if let Some(Member::Item(Item::Bytes(expected), _)) = get(digests, name)
            && *expected != algorithm.digest(body)
        {
            return Err(format!(
                "its content does not match the {name} digest of its Unencoded-Digest header"
            ));
        }
    }
    Ok(())
}
