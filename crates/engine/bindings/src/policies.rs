//! What the response of a document or worker script says about the security
//! of its content: the policies that go with it from the response to the
//! runtime.

use rustomium_csp::PolicyList;

use crate::integrity::{self, Owner};
use crate::state::Env;

/// The policies of a response.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Policies {
    /// `Integrity-Policy`.
    pub integrity: integrity::Policies,
    /// `Content-Security-Policy`.
    pub csp: PolicyList,
}

impl Policies {
    /// The policies of the response for `url` with these headers (the
    /// lines of each joined with `, `).
    pub fn from_headers(url: &str, header: &dyn Fn(&str) -> Option<String>) -> Policies {
        Policies {
            integrity: integrity::Policies::from_headers(url, header),
            csp: PolicyList::from_headers(url, header),
        }
    }

    /// Whether there are none (and no endpoints for one the document
    /// declares itself).
    pub fn is_empty(&self) -> bool {
        self.integrity.is_empty() && self.csp.is_empty() && self.csp.endpoints.is_empty()
    }
}

/// Sets the policies of `owner`, before any of its content is parsed or
/// run.
pub fn set_policies(env: &Env, owner: Owner, policies: Policies) {
    integrity::set_policies(env, owner, policies.integrity);
    crate::csp::set_policies(env, owner, policies.csp);
}

/// The policies something `owner` creates without a response (a worker from
/// a `blob:` URL) has.
pub fn inherited(env: &Env, owner: Owner) -> Policies {
    Policies {
        integrity: integrity::policies_of(env, owner)
            .map(|p| (*p).clone())
            .unwrap_or_default(),
        csp: crate::csp::policies_of(env, owner)
            .map(|p| (*p).clone())
            .unwrap_or_default(),
    }
}
