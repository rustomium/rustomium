//! Fetch Metadata Request Headers (<https://w3c.github.io/webappsec-fetch-metadata/>):
//! `Sec-Fetch-Site`, `-Mode`, `-Dest` and `-User` tell a server where a
//! request comes from and what it is for. The service computes them for
//! every hop; pages cannot set them (`Sec-` headers are forbidden).
//!
//! For a renderer's subresources the origin is the one its site lock
//! allows. For its navigations the renderer passes on what the browser said
//! of who started them, like the rest of the navigation.

use rustomium_ipc::ValidationError;
use rustomium_url::{Origin, Url};
use serde::{Deserialize, Serialize};

use crate::cookies::is_secure_scheme;
use crate::protocol::{Destination, FetchRequest, RequestMode};

/// Who started a navigation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Initiator {
    /// The origin of the document that did (ASCII serialization), or `None`:
    /// the user, with the browser's own interface.
    pub origin: Option<String>,
    /// The user had a part in it (a click on a link; not a script or an
    /// `<iframe>` by itself).
    pub user: bool,
}

impl Default for Initiator {
    fn default() -> Initiator {
        Initiator {
            origin: None,
            user: true,
        }
    }
}

impl Initiator {
    /// The document at `url`; its opaque origin is that of no site.
    pub fn document(url: &str, user: bool) -> Initiator {
        let origin = Url::parse(url)
            .map_or_else(|_| "null".to_owned(), |u| u.origin().ascii_serialization());
        Initiator {
            origin: Some(origin),
            user,
        }
    }

    /// The same for a navigation that went through another site, whose
    /// redirect is loaded as a request of its own.
    pub fn redirected(mut self) -> Initiator {
        if self.origin.is_some() {
            self.origin = Some("null".into());
        }
        self
    }

    /// Checks that one received in a message is well-formed.
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self.origin.as_deref() {
            Some(o) if o != "null" && (o.len() > 4096 || Url::parse(o).is_err()) => {
                Err(ValidationError::new("invalid initiator"))
            }
            _ => Ok(()),
        }
    }
}

/// What a request is for, where its [`Destination`] does not say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Purpose {
    /// The document of an `<iframe>`.
    Iframe,
    /// A dedicated worker's script.
    Worker,
    /// A shared worker's script.
    SharedWorker,
    /// A service worker's script.
    ServiceWorker,
    /// An audio worklet's module.
    AudioWorklet,
}

fn destination(request: &FetchRequest) -> &'static str {
    match request.purpose {
        Some(Purpose::Iframe) => return "iframe",
        Some(Purpose::Worker) => return "worker",
        Some(Purpose::SharedWorker) => return "sharedworker",
        Some(Purpose::ServiceWorker) => return "serviceworker",
        Some(Purpose::AudioWorklet) => return "audioworklet",
        None => {}
    }
    match request.destination {
        Destination::Document => "document",
        Destination::Style => "style",
        Destination::Script => "script",
        Destination::Image => "image",
        Destination::Font => "font",
        Destination::Audio => "audio",
        Destination::Video => "video",
        Destination::Track => "track",
        Destination::Other => "empty",
        Destination::Json => "json",
        Destination::Text => "text",
    }
}

/// `Sec-Fetch-Site`: how far the URLs a request went through are from
/// `origin` (`None`: the user's own request).
fn site(origin: Option<&str>, urls: &[Url]) -> &'static str {
    let Some(origin) = origin else {
        return "none";
    };
    let origin: Option<Origin> = Url::parse(origin).ok().map(|u| u.origin());
    let Some(origin) = origin.filter(|o| !o.is_opaque()) else {
        return "cross-site";
    };
    let mut site = "same-origin";
    for url in urls {
        let to = url.origin();
        if to == origin {
            continue;
        }
        if !origin.is_same_site(&to) {
            return "cross-site";
        }
        site = "same-site";
    }
    site
}

/// The headers of `request` at the last of `urls`, the URLs it went through.
pub(crate) fn headers(request: &FetchRequest, urls: &[Url]) -> Vec<(&'static str, &'static str)> {
    if !urls.last().is_some_and(is_secure_scheme) {
        return Vec::new();
    }
    let navigates = request.mode == RequestMode::Navigate;
    let origin = if navigates {
        request.initiator.origin.as_deref()
    } else {
        request.origin.as_deref()
    };
    let mode = match request.mode {
        RequestMode::Navigate => "navigate",
        RequestMode::SameOrigin => "same-origin",
        RequestMode::NoCors => "no-cors",
        RequestMode::Cors => "cors",
    };
    let mut out = vec![
        ("sec-fetch-site", site(origin, urls)),
        ("sec-fetch-mode", mode),
    ];
    if navigates && request.initiator.user {
        out.push(("sec-fetch-user", "?1"));
    }
    out.push(("sec-fetch-dest", destination(request)));
    out
}

/// The headers of a WebSocket's opening handshake with `url`.
pub(crate) fn websocket_headers(
    origin: Option<&str>,
    url: &Url,
) -> Vec<(&'static str, &'static str)> {
    if !is_secure_scheme(url) {
        return Vec::new();
    }
    vec![
        (
            "sec-fetch-site",
            site(Some(origin.unwrap_or("null")), std::slice::from_ref(url)),
        ),
        ("sec-fetch-mode", "websocket"),
        ("sec-fetch-dest", "empty"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(request: &FetchRequest, urls: &[&str]) -> String {
        let urls: Vec<Url> = urls.iter().map(|u| Url::parse(u).unwrap()).collect();
        headers(request, &urls)
            .iter()
            .map(|(k, v)| format!("{}={v}", k.trim_start_matches("sec-fetch-")))
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn navigations_say_who_started_them() {
        let mut r = FetchRequest::navigate("https://a.example.com/");
        let to = "https://a.example.com/";
        assert_eq!(
            sent(&r, &[to]),
            "site=none mode=navigate user=?1 dest=document"
        );
        for (from, user, site) in [
            ("https://a.example.com/x", false, "same-origin"),
            ("https://b.example.com/", false, "same-site"),
            // (Sites have a scheme.)
            ("http://a.example.com/", false, "cross-site"),
            ("https://other.test/", false, "cross-site"),
            ("data:text/html,x", false, "cross-site"),
            ("about:blank", false, "cross-site"),
        ] {
            r.initiator = Initiator::document(from, user);
            r.initiator.validate().unwrap();
            assert_eq!(
                sent(&r, &[to]),
                format!("site={site} mode=navigate dest=document"),
                "{from}"
            );
        }
        r.initiator = Initiator::document("https://a.example.com/", true).redirected();
        r.purpose = Some(Purpose::Iframe);
        assert_eq!(
            sent(&r, &[to]),
            "site=cross-site mode=navigate user=?1 dest=iframe"
        );
        // The user's stays the user's.
        assert_eq!(Initiator::default().redirected(), Initiator::default());
    }

    #[test]
    fn every_redirect_counts() {
        let r = FetchRequest::get("https://a.example.com/i")
            .with_origin("https://a.example.com")
            .with_destination(Destination::Image);
        let (a, b, o) = (
            "https://a.example.com/i",
            "https://b.example.com/i",
            "https://other.test/i",
        );
        for (urls, site) in [
            (&[a][..], "same-origin"),
            (&[a, b, a], "same-site"),
            (&[a, o, a], "cross-site"),
            (&["http://a.example.com/i", a], "cross-site"),
        ] {
            assert_eq!(
                sent(&r, urls),
                format!("site={site} mode=no-cors dest=image")
            );
        }
        // Only trustworthy URLs hear of it.
        assert_eq!(sent(&r, &[a, "http://a.example.com/i"]), "");
        assert_ne!(sent(&r, &["http://localhost/i"]), "");
    }

    #[test]
    fn a_claimed_initiator_is_checked() {
        for bad in [
            "nonsense".to_owned(),
            format!("https://{}/", "a".repeat(5000)),
        ] {
            let i = Initiator {
                origin: Some(bad),
                user: false,
            };
            assert!(i.validate().is_err());
        }
    }
}
