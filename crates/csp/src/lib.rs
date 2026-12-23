//! Content Security Policy Level 3, without a document or a network: what
//! the bindings, the loader and the network service share.
//!
//! - [`PolicyList`]: the policies of a document or worker (the CSP list of
//!   its policy container), parsed from the `Content-Security-Policy` and
//!   `-Report-Only` headers and `<meta>` elements. Its methods are the
//!   checks of the specification; each returns a [`Verdict`]: whether the
//!   thing is blocked, and which policies it violates.
//! - [`Guard`]: what of a list applies to one request, small enough to go to
//!   the network service, which checks every redirect with it.
//! - [`source`]: source expressions and URL matching.
//! - [`pending`]: the violations the network service found, on their way to
//!   the document that made the request.
//!
//! A directive that is not known, or not enforced, blocks nothing.
//!
//! <https://w3c.github.io/webappsec-csp/>

pub mod pending;
pub mod source;

use rustomium_integrity::policy::strip_for_reports;
use rustomium_url::Url;
use serde::{Deserialize, Serialize};

pub use source::{SelfOrigin, Source};

/// Characters of the source in a violation's sample.
pub const SAMPLE_LENGTH: usize = 40;

/// Whether violations are blocked or only reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Disposition {
    /// `Content-Security-Policy`.
    Enforce,
    /// `Content-Security-Policy-Report-Only`.
    Report,
}

impl Disposition {
    /// The value of events and reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Disposition::Enforce => "enforce",
            Disposition::Report => "report",
        }
    }
}

/// A directive: its lower-case name and its value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Directive {
    /// The name, in lower case.
    pub name: String,
    /// The tokens of the value, as written.
    pub tokens: Vec<String>,
    /// The tokens that are source expressions, for the directives whose
    /// value is a source list.
    pub sources: Vec<Source>,
}

/// The directives whose value is a source list.
const SOURCE_LISTS: &[&str] = &[
    "default-src",
    "script-src",
    "script-src-elem",
    "script-src-attr",
    "style-src",
    "style-src-elem",
    "style-src-attr",
    "img-src",
    "font-src",
    "connect-src",
    "media-src",
    "object-src",
    "frame-src",
    "child-src",
    "worker-src",
    "manifest-src",
    "base-uri",
    "form-action",
    "frame-ancestors",
];

/// The directives with another value that are known.
const OTHER: &[&str] = &[
    "sandbox",
    "upgrade-insecure-requests",
    "block-all-mixed-content",
    "report-uri",
    "report-to",
    "require-trusted-types-for",
    "trusted-types",
    "webrtc",
];

/// One policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    /// Whether it blocks.
    pub disposition: Disposition,
    /// The policy as written (`originalPolicy`).
    pub text: String,
    /// The directives, each name once.
    pub directives: Vec<Directive>,
}

impl Policy {
    /// "Parse a serialized CSP"; `None` if it has no directive.
    pub fn parse(text: &str, disposition: Disposition) -> Option<Policy> {
        let mut directives: Vec<Directive> = Vec::new();
        for token in text.split(';') {
            let token = token.trim_matches(|c: char| c.is_ascii_whitespace());
            // (A byte the grammar does not know spoils its directive, not only
            // the source expression it is in.)
            let known = |b: u8| b.is_ascii_graphic() || b.is_ascii_whitespace();
            if token.is_empty() || !token.bytes().all(known) {
                continue;
            }
            let mut words = token.split_ascii_whitespace();
            let name = words.next().unwrap_or_default().to_ascii_lowercase();
            if directives.iter().any(|d| d.name == name) {
                continue;
            }
            let tokens: Vec<String> = words.map(str::to_owned).collect();
            let sources = if SOURCE_LISTS.contains(&name.as_str()) {
                tokens.iter().filter_map(|t| Source::parse(t)).collect()
            } else {
                Vec::new()
            };
            directives.push(Directive {
                name,
                tokens,
                sources,
            });
        }
        (!directives.is_empty()).then(|| Policy {
            disposition,
            text: text.trim().to_owned(),
            directives,
        })
    }

    /// The directive `name`.
    pub fn directive(&self, name: &str) -> Option<&Directive> {
        self.directives.iter().find(|d| d.name == name)
    }

    /// The directive that decides about `effective`: itself, or the first of
    /// its fallbacks that the policy has.
    pub fn deciding(&self, effective: Effective) -> Option<&Directive> {
        effective
            .fallbacks()
            .iter()
            .find_map(|name| self.directive(name))
    }

    /// What of the policy the console should warn about: directives and
    /// source expressions that are not known, which are ignored.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        for d in &self.directives {
            if SOURCE_LISTS.contains(&d.name.as_str()) {
                for t in d.tokens.iter().filter(|t| Source::parse(t).is_none()) {
                    out.push(format!(
                        "The source list for the Content Security Policy directive '{}' contains \
                         an invalid source: '{t}'. It will be ignored.",
                        d.name
                    ));
                }
            } else if !OTHER.contains(&d.name.as_str()) {
                out.push(format!(
                    "Unrecognized Content-Security-Policy directive '{}'.",
                    d.name
                ));
            }
        }
        out
    }
}

/// The directive a check is about (the "effective directive" of
/// violations).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum Effective {
    DefaultSrc,
    ScriptSrc,
    ScriptSrcElem,
    ScriptSrcAttr,
    StyleSrcElem,
    StyleSrcAttr,
    ImgSrc,
    FontSrc,
    ConnectSrc,
    MediaSrc,
    ObjectSrc,
    FrameSrc,
    WorkerSrc,
    ManifestSrc,
    BaseUri,
    FormAction,
    FrameAncestors,
    TrustedTypes,
    RequireTrustedTypesFor,
}

impl Effective {
    /// The directive's name.
    pub fn name(self) -> &'static str {
        self.fallbacks()[0]
    }

    /// The directive and those that decide in its absence, in order.
    pub fn fallbacks(self) -> &'static [&'static str] {
        match self {
            Effective::DefaultSrc => &["default-src"],
            Effective::ScriptSrc => &["script-src", "default-src"],
            Effective::ScriptSrcElem => &["script-src-elem", "script-src", "default-src"],
            Effective::ScriptSrcAttr => &["script-src-attr", "script-src", "default-src"],
            Effective::StyleSrcElem => &["style-src-elem", "style-src", "default-src"],
            Effective::StyleSrcAttr => &["style-src-attr", "style-src", "default-src"],
            Effective::ImgSrc => &["img-src", "default-src"],
            Effective::FontSrc => &["font-src", "default-src"],
            Effective::ConnectSrc => &["connect-src", "default-src"],
            Effective::MediaSrc => &["media-src", "default-src"],
            Effective::ObjectSrc => &["object-src", "default-src"],
            Effective::FrameSrc => &["frame-src", "child-src", "default-src"],
            Effective::WorkerSrc => &["worker-src", "child-src", "script-src", "default-src"],
            Effective::ManifestSrc => &["manifest-src", "default-src"],
            Effective::BaseUri => &["base-uri"],
            Effective::FormAction => &["form-action"],
            Effective::FrameAncestors => &["frame-ancestors"],
            Effective::TrustedTypes => &["trusted-types"],
            Effective::RequireTrustedTypesFor => &["require-trusted-types-for"],
        }
    }
}

/// What a request is, for the checks.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    /// The directive of its destination.
    pub effective: Effective,
    /// The cryptographic nonce metadata.
    pub nonce: &'a str,
    /// The integrity metadata.
    pub integrity: &'a str,
    /// Whether the parser inserted the element (`'strict-dynamic'`).
    pub parser_inserted: bool,
}

impl Request<'_> {
    /// A request without a nonce, integrity metadata or an element.
    pub fn plain(effective: Effective) -> Request<'static> {
        Request {
            effective,
            nonce: "",
            integrity: "",
            parser_inserted: false,
        }
    }

    /// What `directive` says before the URL counts: `Some` if that decides.
    fn without_url(&self, directive: &Directive) -> Option<bool> {
        let list = &directive.sources;
        // (Workers are "script-like": `script-src` treats them like scripts
        // where it decides about them. `worker-src` only knows URLs.)
        let script = self.effective == Effective::ScriptSrcElem
            || (self.effective == Effective::WorkerSrc && directive.name == "script-src");
        if (script || self.effective == Effective::StyleSrcElem)
            && source::nonce_matches(list, self.nonce)
        {
            return Some(true);
        }
        if script {
            if source::integrity_matches(list, self.integrity) {
                return Some(true);
            }
            if list.contains(&Source::StrictDynamic) {
                return Some(!self.parser_inserted);
            }
        }
        None
    }
}

/// The kinds of inline code and style.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inline {
    /// A `<script>` element.
    Script,
    /// An event handler attribute.
    ScriptAttribute,
    /// A `javascript:` URL.
    Navigation,
    /// A `<style>` element.
    Style,
    /// A `style` attribute.
    StyleAttribute,
}

impl Inline {
    /// The directive the check is about.
    pub fn effective(self) -> Effective {
        match self {
            Inline::Script | Inline::Navigation => Effective::ScriptSrcElem,
            Inline::ScriptAttribute => Effective::ScriptSrcAttr,
            Inline::Style => Effective::StyleSrcElem,
            Inline::StyleAttribute => Effective::StyleSrcAttr,
        }
    }
}

/// A policy that is violated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hit {
    /// Its index in the list.
    pub policy: u32,
    /// Whether the directive asks for a sample of the code (`'report-sample'`).
    pub sample: bool,
}

/// The result of a check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Verdict {
    /// Whether an enforced policy is violated.
    pub blocked: bool,
    /// The violated policies, enforced and report-only.
    pub hits: Vec<Hit>,
}

/// The policies of a document or worker.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyList {
    /// The policies, in order.
    pub policies: Vec<Policy>,
    /// What `'self'` is.
    pub self_origin: SelfOrigin,
    /// `Reporting-Endpoints` of the response: names and URLs.
    pub endpoints: Vec<(String, String)>,
}

/// The directives a `<meta>` policy cannot have.
const NOT_IN_META: &[&str] = &["report-uri", "frame-ancestors", "sandbox"];

impl PolicyList {
    /// "Parse a response's Content Security Policies": `header` gives the
    /// lines of a header joined with `, `.
    pub fn from_headers(url: &str, header: &dyn Fn(&str) -> Option<String>) -> PolicyList {
        let mut out = PolicyList::default();
        for (name, disposition) in [
            ("content-security-policy", Disposition::Enforce),
            ("content-security-policy-report-only", Disposition::Report),
        ] {
            if let Some(value) = header(name) {
                out.policies.extend(
                    value
                        .split(',')
                        .filter_map(|p| Policy::parse(p, disposition)),
                );
            }
        }
        if !out.is_empty() {
            if let Ok(u) = Url::parse(url) {
                out.self_origin = SelfOrigin::of(&u);
            }
        }
        // (A `<meta>` policy may name them too.)
        out.endpoints = header("reporting-endpoints")
            .map(|v| rustomium_integrity::policy::reporting_endpoints(url, &v))
            .unwrap_or_default();
        if let Some(groups) = header("report-to") {
            out.endpoints.extend(report_to_groups(url, &groups));
        }
        out
    }

    /// Whether there is nothing to check.
    pub fn is_empty(&self) -> bool {
        self.policies.is_empty()
    }

    /// Adds the policies of a `<meta http-equiv=content-security-policy>`
    /// with this `content`, in a document at `url`.
    pub fn add_meta(&mut self, content: &str, url: &str) {
        if self.is_empty()
            && let Ok(u) = Url::parse(url)
        {
            self.self_origin = SelfOrigin::of(&u);
        }
        // (The specification takes the content for one policy; the other
        // browsers split it like a header, which blocks less.)
        for part in content.split(',') {
            if let Some(mut p) = Policy::parse(part, Disposition::Enforce) {
                p.directives
                    .retain(|d| !NOT_IN_META.contains(&d.name.as_str()));
                if !p.directives.is_empty() {
                    self.policies.push(p);
                }
            }
        }
    }

    /// Checks every policy: `violated` gets the policy and says whether the
    /// directive that decides, if any, is violated.
    fn check(&self, violated: impl Fn(&Policy) -> Option<&Directive>) -> Verdict {
        let mut out = Verdict::default();
        for (i, p) in self.policies.iter().enumerate() {
            if let Some(d) = violated(p) {
                out.blocked |= p.disposition == Disposition::Enforce;
                out.hits.push(Hit {
                    policy: i as u32,
                    sample: d.sources.contains(&Source::ReportSample),
                });
            }
        }
        out
    }

    /// "Should request be blocked by Content Security Policy", for a URL
    /// before (`redirected` false) or after a redirect.
    pub fn request(&self, request: &Request<'_>, url: &Url, redirected: bool) -> Verdict {
        self.check(|p| {
            let d = p.deciding(request.effective)?;
            let allowed = request.without_url(d).unwrap_or_else(|| {
                source::matches_list(&d.sources, url, &self.self_origin, redirected)
            });
            (!allowed).then_some(d)
        })
    }

    /// An `<object>` or `<embed>` that names a type but no URL: only
    /// `object-src 'none'` is against it.
    pub fn object_without_url(&self) -> Verdict {
        self.check(|p| {
            let d = p.deciding(Effective::ObjectSrc)?;
            let none = !d
                .sources
                .iter()
                .any(|s| !matches!(s, Source::ReportSample | Source::None));
            none.then_some(d)
        })
    }

    /// A speculative request (`prefetch`): it needs one directive of the
    /// policy that allows it.
    pub fn prefetch(&self, url: &Url) -> Verdict {
        self.check(|p| {
            let d = p.directive("default-src")?;
            let allowed = p
                .directives
                .iter()
                .filter(|d| d.name.contains("-src"))
                .any(|d| source::matches_list(&d.sources, url, &self.self_origin, false));
            (!allowed).then_some(d)
        })
    }

    /// The part of the list that the redirects of `request` are checked
    /// with; `None` if there is nothing to check.
    pub fn guard(&self, request: &Request<'_>, from: GuardOwner) -> Option<Guard> {
        let entries: Vec<GuardEntry> = self
            .policies
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                let d = p.deciding(request.effective)?;
                if request.without_url(d).is_some() {
                    return None;
                }
                Some(GuardEntry {
                    policy: i as u32,
                    enforce: p.disposition == Disposition::Enforce,
                    sources: d
                        .sources
                        .iter()
                        .filter(|s| {
                            matches!(
                                s,
                                Source::Star
                                    | Source::Scheme(_)
                                    | Source::Host(_)
                                    | Source::SelfOrigin
                            )
                        })
                        .cloned()
                        .collect(),
                })
            })
            .collect();
        let upgrade = self.upgrades_insecure_requests();
        (!entries.is_empty() || upgrade).then(|| Guard {
            owner: from,
            effective: request.effective,
            entries,
            self_origin: self.self_origin.clone(),
            upgrade,
        })
    }

    /// "Should element's inline type behavior be blocked": `nonce` is the
    /// element's, `None` if it is not nonceable.
    pub fn inline(
        &self,
        kind: Inline,
        nonce: Option<&str>,
        parser_inserted: bool,
        text: &str,
    ) -> Verdict {
        let script = matches!(
            kind,
            Inline::Script | Inline::ScriptAttribute | Inline::Navigation
        );
        let element = matches!(kind, Inline::Script | Inline::Style);
        self.check(|p| {
            let d = p.deciding(kind.effective())?;
            let list = &d.sources;
            let all = list.contains(&Source::UnsafeInline)
                && !list.iter().any(|s| {
                    matches!(s, Source::Nonce(_) | Source::Hash(..) | Source::Key(_))
                        || (script && *s == Source::StrictDynamic)
                });
            let allowed = all
                || (element && nonce.is_some_and(|n| source::nonce_matches(list, n)))
                || (kind == Inline::Script
                    && !parser_inserted
                    && list.contains(&Source::StrictDynamic))
                || ((element || list.contains(&Source::UnsafeHashes))
                    && source::digest_matches(list, text));
            (!allowed).then_some(d)
        })
    }

    /// "EnsureCSPDoesNotBlockStringCompilation" (its CSP part).
    pub fn eval(&self) -> Verdict {
        // (Report-only policies ask for nothing.)
        let trusted = self.requires_trusted_types(false);
        self.check(|p| {
            let d = p.deciding(Effective::ScriptSrc)?;
            let allowed = d.sources.contains(&Source::UnsafeEval)
                || trusted && d.sources.contains(&Source::TrustedTypesEval);
            (!allowed).then_some(d)
        })
    }

    /// "EnsureCSPDoesNotBlockWasmByteCompilation".
    pub fn wasm(&self) -> Verdict {
        self.check(|p| {
            let d = p.deciding(Effective::ScriptSrc)?;
            let allowed = d.sources.contains(&Source::UnsafeEval)
                || d.sources.contains(&Source::WasmUnsafeEval);
            (!allowed).then_some(d)
        })
    }

    /// "Is base allowed for Document" (`base-uri`).
    pub fn base(&self, url: &Url) -> Verdict {
        self.request(&Request::plain(Effective::BaseUri), url, false)
    }

    /// Whether the policy has `frame-ancestors` and enforces it
    /// (`X-Frame-Options` does not count then).
    pub fn overrides_frame_options(&self) -> bool {
        self.policies.iter().any(|p| {
            p.disposition == Disposition::Enforce && p.directive("frame-ancestors").is_some()
        })
    }

    /// `frame-ancestors`, for a frame whose ancestors have these origins
    /// (serialized; `null` if opaque, which nothing matches).
    pub fn frame_ancestors(&self, ancestors: &[String]) -> Verdict {
        let urls: Vec<Option<Url>> = ancestors.iter().map(|o| Url::parse(o).ok()).collect();
        self.check(|p| {
            let d = p.directive("frame-ancestors")?;
            let allowed = urls.iter().all(|u| {
                u.as_ref()
                    .is_some_and(|u| source::matches_list(&d.sources, u, &self.self_origin, false))
            });
            (!allowed).then_some(d)
        })
    }

    /// The `sandbox` directives that are enforced, as `sandbox` attribute
    /// values.
    pub fn sandbox(&self) -> Vec<String> {
        self.policies
            .iter()
            .filter(|p| p.disposition == Disposition::Enforce)
            .filter_map(|p| Some(p.directive("sandbox")?.tokens.join(" ")))
            .collect()
    }

    /// `upgrade-insecure-requests`.
    pub fn upgrades_insecure_requests(&self) -> bool {
        self.policies.iter().any(|p| {
            p.disposition == Disposition::Enforce
                && p.directive("upgrade-insecure-requests").is_some()
        })
    }

    /// "Does sink type require trusted types", for the sink group `'script'`;
    /// `reported`: also if only a report says that it does.
    pub fn requires_trusted_types(&self, reported: bool) -> bool {
        self.policies
            .iter()
            .any(|p| (reported || p.disposition == Disposition::Enforce) && for_script(p).is_some())
    }

    /// "Should sink type mismatch violation be blocked", for the sink group
    /// `'script'`.
    pub fn sink_mismatch(&self) -> Verdict {
        self.check(for_script)
    }

    /// "Should Trusted Type policy creation be blocked": `exists` if one of
    /// that name was created before.
    pub fn trusted_type_policy(&self, name: &str, exists: bool) -> Verdict {
        self.check(|p| {
            let d = p.directive("trusted-types")?;
            let has = |t: &str| d.tokens.iter().any(|x| x.eq_ignore_ascii_case(t));
            let allowed = !(d.tokens.len() == 1 && has("'none'"))
                && (!exists || has("'allow-duplicates'"))
                && (d
                    .tokens
                    .iter()
                    .any(|t| t == "*" || t == name && is_policy_name(t)));
            (!allowed).then_some(d)
        })
    }

    /// Where the violations of `policy` are posted: the `report-to`
    /// endpoints (true) or, without that directive, those of `report-uri`,
    /// in a document at `url`.
    pub fn report_urls(&self, policy: &Policy, url: &str) -> (bool, Vec<String>) {
        if let Some(d) = policy.directive("report-to") {
            // (It takes one name.)
            let urls = d
                .tokens
                .first()
                .into_iter()
                .filter_map(|t| self.endpoints.iter().find(|(n, _)| n == t))
                .map(|(_, u)| u.clone())
                .collect();
            return (true, urls);
        }
        let base = Url::parse(url).ok();
        let urls = policy
            .directive("report-uri")
            .iter()
            .flat_map(|d| &d.tokens)
            .filter_map(|t| Url::parse_with_base(t, base.as_ref()).ok())
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .map(|u| u.href())
            .collect();
        (false, urls)
    }
}

/// The groups of the older header `Report-To`, which other browsers still
/// read: their names and first URLs. Only for the response they came with.
fn report_to_groups(url: &str, header: &str) -> Vec<(String, String)> {
    let trustworthy = |u: &Url| rustomium_integrity::policy::trustworthy(u);
    let Some(base) = Url::parse(url).ok().filter(trustworthy) else {
        return Vec::new();
    };
    let Ok(groups) = serde_json::from_str::<Vec<serde_json::Value>>(&format!("[{header}]")) else {
        return Vec::new();
    };
    groups
        .iter()
        .filter(|g| g["max_age"].as_u64().is_some_and(|age| age > 0))
        .filter_map(|g| {
            let endpoint = g["endpoints"].get(0)?["url"].as_str()?;
            let endpoint = base.join(endpoint).ok().filter(trustworthy)?;
            let name = g["group"].as_str().unwrap_or("default");
            Some((name.to_owned(), endpoint.href()))
        })
        .collect()
}

/// Which document made a guarded request: opaque numbers of the renderer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GuardOwner {
    /// The script environment.
    pub environment: u64,
    /// The document in it.
    pub document: u64,
}

/// One policy of a [`Guard`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct GuardEntry {
    policy: u32,
    enforce: bool,
    sources: Vec<Source>,
}

/// The policies the redirects of one request are checked against, wherever
/// they are followed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Guard {
    /// Who hears about violations.
    pub owner: GuardOwner,
    /// The directive of the request.
    pub effective: Effective,
    entries: Vec<GuardEntry>,
    self_origin: SelfOrigin,
    upgrade: bool,
}

impl Guard {
    /// Checks the URL a request was redirected to: whether it is blocked,
    /// and the policies it violates.
    pub fn redirect(&self, url: &Url) -> (bool, Vec<u32>) {
        self.check(url, true)
    }

    /// Checks the URL of another request of the same kind, like
    /// [`Guard::redirect`].
    pub fn request(&self, url: &Url) -> (bool, Vec<u32>) {
        self.check(url, false)
    }

    /// Whether another request of the same kind may be made for `url`.
    pub fn blocks(&self, url: &Url) -> bool {
        self.check(url, false).0
    }

    fn check(&self, url: &Url, redirected: bool) -> (bool, Vec<u32>) {
        let mut blocked = false;
        let mut hits = Vec::new();
        for e in &self.entries {
            if !source::matches_list(&e.sources, url, &self.self_origin, redirected) {
                blocked |= e.enforce;
                hits.push(e.policy);
            }
        }
        (blocked, hits)
    }

    /// `upgrade-insecure-requests` for the URL of a redirect.
    pub fn upgrade(&self, url: &mut Url) {
        if self.upgrade {
            upgrade(url);
        }
    }
}

/// "Upgrade request": `http:` and `ws:` URLs become secure, except the ones
/// that are trusted without (`localhost`, loopback addresses), which other
/// browsers leave alone too.
pub fn upgrade(url: &mut Url) {
    if rustomium_integrity::policy::trustworthy(url) {
        return;
    }
    match url.scheme() {
        "http" => url.set_protocol("https"),
        "ws" => url.set_protocol("wss"),
        _ => {}
    }
}

/// `tt-policy-name`: names with other characters cannot be allowed one by
/// one.
fn is_policy_name(token: &str) -> bool {
    token
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-#=_/@.%".contains(&b))
}

/// The `require-trusted-types-for` directive of `policy` if it has
/// `'script'`.
fn for_script(policy: &Policy) -> Option<&Directive> {
    let d = policy.directive("require-trusted-types-for")?;
    let script = d.tokens.iter().any(|t| t.eq_ignore_ascii_case("'script'"));
    script.then_some(d)
}

/// `text`'s first characters, counted as script does, for a violation's
/// sample; surrogate pairs stay whole.
pub fn sample(text: &str) -> String {
    let mut length = 0;
    text.chars()
        .take_while(|c| {
            let fits = length < SAMPLE_LENGTH;
            length += c.len_utf16();
            fits
        })
        .collect()
}

/// The URL of a violation as events and reports show it; keywords (`inline`,
/// `eval`) stay as they are. That of a WebSocket is the URL of its request,
/// which has an HTTP scheme.
pub fn reported_url(url: &str) -> String {
    match Url::parse(url) {
        Ok(u) if matches!(u.scheme(), "ws" | "wss") => {
            strip_for_reports(&format!("http{}", &u.href()["ws".len()..]))
        }
        Ok(_) => strip_for_reports(url),
        Err(_) => url.to_owned(),
    }
}

#[cfg(test)]
mod tests;
