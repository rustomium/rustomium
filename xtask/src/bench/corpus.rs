//! The offline page corpus: real pages recorded once (HTML + subresources,
//! rewritten to local paths) and synthetic pages generated here.
//!
//! Recording fetches each resource once, sequentially, with rustOmium's
//! network stack and its normal User-Agent. Stylesheets, scripts, images,
//! fonts and CSS `url()`/`@import` targets are stored under
//! `target/bench/corpus/<id>/res/` and references are rewritten to them.
//! References that were not recorded (iframes, media, failures, limits)
//! point to `/__offline__/` (a local 404), and `integrity`, `<base>`,
//! CSP and refresh `<meta>` are removed, so a replay never touches the
//! network. Requests that scripts make at run time cannot be rewritten;
//! Chrome resolves only 127.0.0.1 during the benchmark, rustOmium may
//! attempt them (they do not delay the load event unless they are scripts
//! or images inserted by script).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::SystemTime;

use rustomium_gfx::RgbaImage;
use rustomium_net::{FetchRequest, NetClient, NetConfig};
use rustomium_url::Url;
use serde_json::{Value, json};

/// A real page in the default set.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RealPage {
    pub(crate) id: &'static str,
    pub(crate) name: &'static str,
    pub(crate) url: &'static str,
}

/// The default real page set.
pub(crate) const REAL_PAGES: &[RealPage] = &[
    RealPage {
        id: "wikipedia",
        name: "Wikipedia article",
        url: "https://en.wikipedia.org/wiki/Web_browser",
    },
    RealPage {
        id: "hackernews",
        name: "Hacker News front page",
        url: "https://news.ycombinator.com/",
    },
    RealPage {
        id: "mdn",
        name: "MDN article",
        url: "https://developer.mozilla.org/en-US/docs/Web/CSS/display",
    },
    RealPage {
        id: "rust-lang",
        name: "rust-lang.org",
        url: "https://www.rust-lang.org/",
    },
    RealPage {
        id: "github",
        name: "GitHub repository page",
        url: "https://github.com/rust-lang/rust",
    },
    RealPage {
        id: "example",
        name: "example.com",
        url: "https://example.com/",
    },
];

/// Heavier real pages for the page-load time breakdown
/// (`cargo xtask bench loadtime`): script- and style-heavy sites from the
/// site compatibility list.
pub(crate) const HEAVY_PAGES: &[RealPage] = &[
    RealPage {
        id: "ansa",
        name: "ansa.it (news portal)",
        url: "https://www.ansa.it/",
    },
    RealPage {
        id: "apple",
        name: "apple.com",
        url: "https://www.apple.com/",
    },
    RealPage {
        id: "microsoft",
        name: "microsoft.com",
        url: "https://www.microsoft.com/en-us/",
    },
    RealPage {
        id: "ti",
        name: "ti.com",
        url: "https://www.ti.com/",
    },
    RealPage {
        id: "bbc",
        name: "BBC News",
        url: "https://www.bbc.com/news",
    },
    RealPage {
        id: "github-home",
        name: "github.com home",
        url: "https://github.com/",
    },
];

/// Most subresources recorded per page.
const MAX_RESOURCES: usize = 250;
/// Largest subresource recorded.
const MAX_RESOURCE_BYTES: usize = 8 * 1024 * 1024;
/// Deepest CSS `@import` chain followed.
const MAX_CSS_DEPTH: usize = 4;

/// Where unrecorded references point (served as 404 by the local server).
pub(crate) const OFFLINE: &str = "/__offline__/";

/// Outcome of recording one page.
#[derive(Debug, Clone)]
pub(crate) struct Recorded {
    pub(crate) id: String,
    pub(crate) ok: bool,
    pub(crate) message: String,
}

/// Records `pages` into `dir/<id>/` unless already present (or `force`).
/// Network failures are reported per page; they never abort the run.
pub(crate) fn record_all(dir: &Path, pages: &[RealPage], force: bool) -> Vec<Recorded> {
    let mut client: Option<NetClient> = None;
    let mut out = Vec::new();
    for page in pages {
        let page_dir = dir.join(page.id);
        if !force && page_dir.join("index.html").is_file() {
            out.push(Recorded {
                id: page.id.into(),
                ok: true,
                message: "already recorded (use --rerecord to refresh)".into(),
            });
            continue;
        }
        if client.is_none() {
            match NetClient::launch_in_process(NetConfig::default()) {
                Ok(c) => client = Some(c),
                Err(e) => {
                    out.push(Recorded {
                        id: page.id.into(),
                        ok: false,
                        message: format!("cannot start the network service: {e:?}"),
                    });
                    continue;
                }
            }
        }
        let net = client.as_ref().expect("launched above");
        eprintln!("xtask bench: recording {} ({})", page.id, page.url);
        let result = record_page(net, page, &page_dir);
        out.push(match result {
            Ok(msg) => Recorded {
                id: page.id.into(),
                ok: true,
                message: msg,
            },
            Err(e) => {
                eprintln!("xtask bench: cannot record {}: {e}", page.id);
                let _ = std::fs::remove_dir_all(&page_dir);
                Recorded {
                    id: page.id.into(),
                    ok: false,
                    message: e,
                }
            }
        });
    }
    if let Some(c) = client {
        c.shutdown();
    }
    out
}

struct Recorder<'a> {
    net: &'a NetClient,
    res_dir: std::path::PathBuf,
    names: HashMap<String, Option<String>>,
    log: Vec<Value>,
    bytes: usize,
}

impl Recorder<'_> {
    /// Fetches `url` once and returns the local file name (under `res/`).
    fn fetch(&mut self, url: &Url, depth: usize) -> Option<String> {
        let key = url.serialize(true);
        if let Some(name) = self.names.get(&key) {
            return name.clone();
        }
        if !matches!(url.scheme(), "http" | "https") || self.names.len() >= MAX_RESOURCES {
            self.names.insert(key, None);
            return None;
        }
        // Reserve the entry first: CSS can import itself.
        self.names.insert(key.clone(), None);
        let result = self.net.fetch(FetchRequest::get(key.clone()));
        let name = match result {
            Ok(r) if r.ok() && r.body.len() <= MAX_RESOURCE_BYTES => {
                let ctype = r
                    .headers
                    .get("content-type")
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let ext = extension(&ctype, url);
                let name = format!("{}.{ext}", self.names.len());
                let base = Url::parse(&r.url).unwrap_or_else(|_| url.clone());
                let body = if ext == "css" && depth < MAX_CSS_DEPTH {
                    let css = decode_text(&r.body, &ctype);
                    rewrite_css(&css, &base, &mut |u, import| {
                        self.fetch(u, if import { depth + 1 } else { MAX_CSS_DEPTH })
                            .map(|n| n.to_string())
                    })
                    .into_bytes()
                } else {
                    r.body
                };
                self.bytes += body.len();
                match std::fs::write(self.res_dir.join(&name), &body) {
                    Ok(()) => {
                        self.log.push(json!({ "url": key, "file": name, "status": r.status, "bytes": body.len() }));
                        Some(name)
                    }
                    Err(e) => {
                        self.log.push(json!({ "url": key, "error": e.to_string() }));
                        None
                    }
                }
            }
            Ok(r) => {
                self.log.push(json!({ "url": key, "status": r.status, "bytes": r.body.len(), "skipped": true }));
                None
            }
            Err(e) => {
                self.log
                    .push(json!({ "url": key, "error": format!("{e:?}") }));
                None
            }
        };
        self.names.insert(key, name.clone());
        name
    }
}

fn record_page(net: &NetClient, page: &RealPage, dir: &Path) -> Result<String, String> {
    let response = net
        .fetch(FetchRequest::get(page.url))
        .map_err(|e| format!("fetch failed: {e:?}"))?;
    if !response.ok() {
        return Err(format!("HTTP {}", response.status));
    }
    let _ = std::fs::remove_dir_all(dir);
    let res_dir = dir.join("res");
    std::fs::create_dir_all(&res_dir).map_err(|e| e.to_string())?;
    let ctype = response.headers.get("content-type").unwrap_or_default();
    let html = decode_text(&response.body, &ctype);
    let base = Url::parse(&response.url).map_err(|_| "bad final URL".to_owned())?;
    let mut rec = Recorder {
        net,
        res_dir,
        names: HashMap::new(),
        log: Vec::new(),
        bytes: 0,
    };
    let rewritten = rewrite_html(&html, &base, &mut |u, kind| match kind {
        Kind::Fetch => rec.fetch(u, 0).map(|n| format!("res/{n}")),
        Kind::Offline => None,
    });
    std::fs::write(dir.join("index.html"), &rewritten).map_err(|e| e.to_string())?;
    let recorded = rec.log.iter().filter(|e| e.get("file").is_some()).count();
    let failed = rec.log.len() - recorded;
    let manifest = json!({
        "id": page.id,
        "name": page.name,
        "url": page.url,
        "final_url": response.url,
        "recorded_unix": SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        "html_bytes": rewritten.len(),
        "resource_bytes": rec.bytes,
        "resources": rec.log,
    });
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).expect("serializes"),
    )
    .map_err(|e| e.to_string())?;
    Ok(format!(
        "{} KB HTML, {recorded} resources ({} KB), {failed} not recorded",
        rewritten.len() / 1024,
        rec.bytes / 1024
    ))
}

fn decode_text(bytes: &[u8], content_type: &str) -> String {
    let label = content_type
        .split(';')
        .find_map(|p| p.trim().strip_prefix("charset="))
        .map(|c| c.trim_matches('"'));
    let enc = label
        .and_then(|l| encoding_rs::Encoding::for_label(l.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);
    enc.decode(bytes).0.into_owned()
}

fn extension(content_type: &str, url: &Url) -> String {
    let mime = content_type.split(';').next().unwrap_or_default().trim();
    let by_mime = match mime {
        "text/css" => "css",
        "text/javascript" | "application/javascript" | "application/x-javascript" => "js",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/avif" => "avif",
        "image/svg+xml" => "svg",
        "image/x-icon" | "image/vnd.microsoft.icon" => "ico",
        "font/woff2" | "application/font-woff2" => "woff2",
        "font/woff" | "application/font-woff" => "woff",
        "font/ttf" | "application/x-font-ttf" => "ttf",
        "font/otf" => "otf",
        "application/json" => "json",
        _ => "",
    };
    if !by_mime.is_empty() {
        return by_mime.into();
    }
    let path = url.pathname();
    let ext = path
        .rsplit('/')
        .next()
        .and_then(|f| f.rsplit_once('.'))
        .map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some(e) if e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric()) => e.into(),
        _ => "bin".into(),
    }
}

/// What to do with a URL found in HTML.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Record it (stylesheets, scripts, images, fonts).
    Fetch,
    /// Never load it from the network (iframes, media, favicons, ...).
    Offline,
}

fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest[1..].find(';').map(|j| j + 1).filter(|&j| j <= 10);
        let decoded = end.and_then(|j| {
            let name = &rest[1..j];
            let c = match name {
                "amp" => Some('&'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "lt" => Some('<'),
                "gt" => Some('>'),
                _ => name
                    .strip_prefix("#x")
                    .or_else(|| name.strip_prefix("#X"))
                    .and_then(|h| u32::from_str_radix(h, 16).ok())
                    .or_else(|| name.strip_prefix('#').and_then(|d| d.parse().ok()))
                    .and_then(char::from_u32),
            };
            c.map(|c| (c, j + 1))
        });
        match decoded {
            Some((c, len)) => {
                out.push(c);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// An attribute of a start tag, with byte ranges into the tag text.
#[derive(Debug)]
struct Attr {
    name: String,
    value: String,
    /// The whole attribute (for removal).
    span: (usize, usize),
    /// The raw value including quotes (for replacement); `None` without `=`.
    raw_value: Option<(usize, usize)>,
}

/// Parses the attributes of a start tag `tag` (`<name ...>`).
fn parse_attrs(tag: &str) -> Vec<Attr> {
    let b = tag.as_bytes();
    let mut i = 1;
    while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'>' && b[i] != b'/' {
        i += 1;
    }
    let mut out = Vec::new();
    loop {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        if i >= b.len() || b[i] == b'>' {
            break;
        }
        let start = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && !matches!(b[i], b'=' | b'>') {
            i += 1;
        }
        let name = tag[start..i].to_ascii_lowercase();
        let mut j = i;
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        if j < b.len() && b[j] == b'=' {
            j += 1;
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            let (vs, ve, end) = if j < b.len() && (b[j] == b'"' || b[j] == b'\'') {
                let q = b[j];
                let close = tag[j + 1..]
                    .find(q as char)
                    .map_or(b.len() - 1, |k| j + 1 + k);
                (j + 1, close, (close + 1).min(b.len()))
            } else {
                let mut k = j;
                while k < b.len() && !b[k].is_ascii_whitespace() && b[k] != b'>' {
                    k += 1;
                }
                (j, k, k)
            };
            out.push(Attr {
                name,
                value: decode_entities(&tag[vs..ve]),
                span: (start, end),
                raw_value: Some((j, end)),
            });
            i = end;
        } else {
            out.push(Attr {
                name,
                value: String::new(),
                span: (start, i),
                raw_value: None,
            });
        }
    }
    out
}

/// Rewrites the URLs of a page's HTML. `map` returns the local path for a
/// recorded URL; anything else becomes [`OFFLINE`].
pub(crate) fn rewrite_html(
    html: &str,
    base: &Url,
    map: &mut dyn FnMut(&Url, Kind) -> Option<String>,
) -> String {
    let mut out = String::with_capacity(html.len());
    let mut base = base.clone();
    let mut rest = html;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        rest = &rest[lt..];
        if rest.starts_with("<!--") {
            let end = rest.find("-->").map_or(rest.len(), |i| i + 3);
            out.push_str(&rest[..end]);
            rest = &rest[end..];
            continue;
        }
        let is_tag = rest[1..].starts_with(|c: char| c.is_ascii_alphabetic());
        let Some(gt) = find_tag_end(rest).filter(|_| is_tag) else {
            out.push('<');
            rest = &rest[1..];
            continue;
        };
        let tag = &rest[..=gt];
        rest = &rest[gt + 1..];
        let name: String = tag[1..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == ':')
            .collect::<String>()
            .to_ascii_lowercase();
        let attrs = parse_attrs(tag);
        let get = |n: &str| {
            attrs
                .iter()
                .find(|a| a.name == n)
                .map(|a| a.value.to_ascii_lowercase())
        };
        if name == "base" {
            if let Some(href) = attrs.iter().find(|a| a.name == "href")
                && let Ok(u) = base.join(&href.value)
            {
                base = u;
            }
            continue;
        }
        if name == "meta"
            && get("http-equiv").is_some_and(|v| v == "content-security-policy" || v == "refresh")
        {
            continue;
        }
        // (attribute index, new value) or (attribute index, None) = remove.
        let mut edits: Vec<(usize, Option<String>)> = Vec::new();
        for (idx, a) in attrs.iter().enumerate() {
            match (name.as_str(), a.name.as_str()) {
                (_, "integrity" | "nonce") => edits.push((idx, None)),
                ("link", "href") => {
                    let rel = get("rel").unwrap_or_default();
                    let as_ = get("as").unwrap_or_default();
                    let fetch = rel.split_whitespace().any(|r| r == "stylesheet")
                        || (rel.contains("preload")
                            && matches!(as_.as_str(), "style" | "script" | "font" | "image"));
                    let kind = if fetch { Kind::Fetch } else { Kind::Offline };
                    // Canonical/alternate links are never fetched: keep them.
                    if fetch
                        || rel.split_whitespace().any(|r| {
                            matches!(
                                r,
                                "icon"
                                    | "manifest"
                                    | "prefetch"
                                    | "prerender"
                                    | "preconnect"
                                    | "dns-prefetch"
                                    | "apple-touch-icon"
                                    | "mask-icon"
                                    | "modulepreload"
                                    | "preload"
                            )
                        })
                    {
                        url_attr(&attrs[idx], idx, &base, kind, map, &mut edits);
                    }
                }
                ("script", "src") | ("img", "src") | ("input", "src") | ("video", "poster") => {
                    url_attr(&attrs[idx], idx, &base, Kind::Fetch, map, &mut edits);
                }
                ("source", "src")
                    if attrs
                        .iter()
                        .any(|x| x.name == "type" && x.value.starts_with("image")) =>
                {
                    url_attr(&attrs[idx], idx, &base, Kind::Fetch, map, &mut edits);
                }
                ("img" | "source", "srcset") => {
                    let rewritten = rewrite_srcset(&a.value, &base, map);
                    edits.push((idx, Some(rewritten)));
                }
                ("image" | "use" | "feimage", "href" | "xlink:href") => {
                    if !a.value.starts_with('#') {
                        url_attr(&attrs[idx], idx, &base, Kind::Fetch, map, &mut edits);
                    }
                }
                ("iframe" | "frame" | "embed" | "audio" | "video" | "source" | "track", "src")
                | ("object", "data") => {
                    url_attr(&attrs[idx], idx, &base, Kind::Offline, map, &mut edits)
                }
                (_, "style") if a.value.contains("url(") => {
                    let fixed = rewrite_css_with(&a.value, &base, &mut |u| map(u, Kind::Fetch));
                    edits.push((idx, Some(fixed)));
                }
                _ => {}
            }
        }
        out.push_str(&apply_edits(tag, &attrs, &edits));
        // Raw text elements.
        if name == "script" || name == "style" {
            let close = format!("</{name}");
            let end = find_ci(rest, &close).unwrap_or(rest.len());
            let body = &rest[..end];
            if name == "style" {
                out.push_str(&rewrite_css_with(body, &base, &mut |u| map(u, Kind::Fetch)));
            } else {
                out.push_str(body);
            }
            rest = &rest[end..];
        }
    }
    out.push_str(rest);
    out
}

/// Queues the rewrite of a URL-valued attribute.
fn url_attr(
    a: &Attr,
    idx: usize,
    base: &Url,
    kind: Kind,
    map: &mut dyn FnMut(&Url, Kind) -> Option<String>,
    edits: &mut Vec<(usize, Option<String>)>,
) {
    let v = a.value.trim();
    if v.is_empty() || v.starts_with("data:") || v.starts_with('#') || v.starts_with("javascript:")
    {
        return;
    }
    let local = base.join(v).ok().and_then(|u| map(&u, kind));
    edits.push((idx, Some(local.unwrap_or_else(|| offline_path(v)))));
}

fn find_ci(hay: &str, needle: &str) -> Option<usize> {
    let h = hay.as_bytes();
    let n = needle.as_bytes();
    (0..h.len().saturating_sub(n.len()) + 1)
        .find(|&i| h.len() >= i + n.len() && h[i..i + n.len()].eq_ignore_ascii_case(n))
}

/// The end (`>`) of the tag starting at `s[0] == '<'`, skipping quoted values.
fn find_tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (i, &c) in s.as_bytes().iter().enumerate().skip(1) {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == b'"' || c == b'\'' => {
                // Quotes only open after `=` (possibly with spaces).
                let before = s.as_bytes()[..i]
                    .iter()
                    .rev()
                    .find(|b| !b.is_ascii_whitespace());
                if before == Some(&b'=') {
                    quote = Some(c);
                }
            }
            None if c == b'>' => return Some(i),
            None => {}
        }
    }
    None
}

fn apply_edits(tag: &str, attrs: &[Attr], edits: &[(usize, Option<String>)]) -> String {
    if edits.is_empty() {
        return tag.to_owned();
    }
    let mut sorted: Vec<_> = edits.to_vec();
    sorted.sort_by_key(|(i, _)| std::cmp::Reverse(attrs[*i].span.0));
    let mut out = tag.to_owned();
    for (i, edit) in sorted {
        let a = &attrs[i];
        match edit {
            None => out.replace_range(a.span.0..a.span.1, ""),
            Some(v) => {
                let quoted = format!("\"{}\"", v.replace('&', "&amp;").replace('"', "&quot;"));
                match a.raw_value {
                    Some((vs, ve)) => out.replace_range(vs..ve, &quoted),
                    None => out.replace_range(a.span.1..a.span.1, &format!("={quoted}")),
                }
            }
        }
    }
    out
}

fn offline_path(original: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in original.bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
    }
    format!("{OFFLINE}{h:016x}")
}

fn rewrite_srcset(
    value: &str,
    base: &Url,
    map: &mut dyn FnMut(&Url, Kind) -> Option<String>,
) -> String {
    value
        .split(',')
        .map(|cand| {
            let cand = cand.trim();
            let (url, desc) = cand.split_once(char::is_whitespace).unwrap_or((cand, ""));
            if url.is_empty() || url.starts_with("data:") {
                return cand.to_owned();
            }
            let local = base
                .join(url)
                .ok()
                .and_then(|u| map(&u, Kind::Fetch))
                .unwrap_or_else(|| offline_path(url));
            if desc.is_empty() {
                local
            } else {
                format!("{local} {}", desc.trim())
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Rewrites `url(...)` and `@import "..."` in CSS; `map(url, is_import)`
/// returns the replacement (relative to the stylesheet) or `None` for
/// [`OFFLINE`].
pub(crate) fn rewrite_css(
    css: &str,
    base: &Url,
    map: &mut dyn FnMut(&Url, bool) -> Option<String>,
) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    loop {
        let url_pos = find_ci(rest, "url(");
        let import_pos = find_ci(rest, "@import");
        let (pos, is_import) = match (url_pos, import_pos) {
            (Some(u), Some(i)) if i < u => (i, true),
            (Some(u), _) => (u, false),
            (None, Some(i)) => (i, true),
            (None, None) => break,
        };
        if is_import {
            // `@import "x"` (the `url(...)` form is handled as a url).
            out.push_str(&rest[..pos + 7]);
            rest = &rest[pos + 7..];
            let trimmed = rest.trim_start();
            let ws = rest.len() - trimmed.len();
            if let Some(q) = trimmed.chars().next().filter(|c| *c == '"' || *c == '\'')
                && let Some(end) = trimmed[1..].find(q)
            {
                let raw = &trimmed[1..=end];
                let local = base
                    .join(raw)
                    .ok()
                    .and_then(|u| map(&u, true))
                    .unwrap_or_else(|| offline_path(raw));
                out.push_str(&rest[..ws]);
                let _ = write!(out, "\"{local}\"");
                rest = &trimmed[end + 2..];
            }
            continue;
        }
        out.push_str(&rest[..pos + 4]);
        rest = &rest[pos + 4..];
        let Some(close) = rest.find(')') else { break };
        let inner = rest[..close].trim();
        let raw = inner.trim_matches(|c| c == '"' || c == '\'').trim();
        let import = out.trim_end_matches("url(").trim_end().ends_with("@import");
        if raw.is_empty() || raw.starts_with("data:") || raw.starts_with('#') {
            out.push_str(&rest[..close]);
        } else {
            let local = base
                .join(raw)
                .ok()
                .and_then(|u| map(&u, import))
                .unwrap_or_else(|| offline_path(raw));
            let _ = write!(out, "\"{local}\"");
        }
        rest = &rest[close..];
    }
    out.push_str(rest);
    out
}

/// [`rewrite_css`] for CSS inside the HTML document (paths relative to it).
fn rewrite_css_with(css: &str, base: &Url, map: &mut dyn FnMut(&Url) -> Option<String>) -> String {
    rewrite_css(css, base, &mut |u, _| map(u))
}

// ---------------------------------------------------------------- synthetic

/// A generated page.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Synthetic {
    pub(crate) id: &'static str,
    pub(crate) name: &'static str,
}

/// Stress pages (page load and fidelity).
pub(crate) const STRESS: &[Synthetic] = &[
    Synthetic {
        id: "long-text",
        name: "Long text (≈300 KB)",
    },
    Synthetic {
        id: "big-table",
        name: "Big table (2000×8)",
    },
    Synthetic {
        id: "deep-flex-grid",
        name: "Deep flex + grid",
    },
    Synthetic {
        id: "many-images",
        name: "Many images (300 PNGs)",
    },
];

/// The curated CSS fidelity pages.
pub(crate) const CSS_PAGES: &[Synthetic] = &[
    Synthetic {
        id: "css-box-model",
        name: "Box model, margins, borders",
    },
    Synthetic {
        id: "css-backgrounds",
        name: "Backgrounds, gradients, radius, shadows",
    },
    Synthetic {
        id: "css-flexbox",
        name: "Flexbox",
    },
    Synthetic {
        id: "css-grid",
        name: "Grid",
    },
    Synthetic {
        id: "css-text",
        name: "Text: fonts, sizes, decoration",
    },
    Synthetic {
        id: "css-tables",
        name: "Tables",
    },
    Synthetic {
        id: "css-positioning",
        name: "Positioning, z-index",
    },
    Synthetic {
        id: "css-transforms",
        name: "Transforms and opacity",
    },
    Synthetic {
        id: "css-lists",
        name: "Lists and counters",
    },
    Synthetic {
        id: "css-forms",
        name: "Form controls",
    },
    Synthetic {
        id: "css-svg",
        name: "Inline SVG",
    },
];

const LOREM: &str = "Lorem ipsum dolor sit amet, consectetur adipiscing elit, sed do eiusmod tempor \
incididunt ut labore et dolore magna aliqua. Ut enim ad minim veniam, quis nostrud exercitation \
ullamco laboris nisi ut aliquip ex ea commodo consequat. Duis aute irure dolor in reprehenderit in \
voluptate velit esse cillum dolore eu fugiat nulla pariatur.";

fn doc(title: &str, style: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html lang=en><head><meta charset=utf-8><title>{title}</title>\
         <style>body{{margin:8px;font-family:Arial,Helvetica,sans-serif;font-size:16px}}{style}</style>\
         </head><body>{body}</body></html>\n"
    )
}

/// Writes every synthetic page (and `startup.html`) into `dir`.
pub(crate) fn write_synthetic(dir: &Path) -> Result<(), String> {
    let img_dir = dir.join("img");
    std::fs::create_dir_all(&img_dir).map_err(|e| e.to_string())?;
    let mut pages: Vec<(&str, String)> = Vec::new();
    pages.push((
        "startup",
        doc(
            "startup",
            "",
            "<h1>Hello</h1><p>Startup benchmark page.</p>",
        ),
    ));
    // Long text.
    let mut body = String::new();
    for i in 0..600 {
        let _ = write!(body, "<h2>Section {i}</h2><p>{LOREM} {LOREM}</p>");
    }
    pages.push(("long-text", doc("Long text", "p{line-height:1.5}", &body)));
    // Big table.
    let mut body = String::from("<table><thead><tr>");
    for c in 0..8 {
        let _ = write!(body, "<th>Column {c}</th>");
    }
    body.push_str("</tr></thead><tbody>");
    for r in 0..2000 {
        body.push_str("<tr>");
        for c in 0..8 {
            let _ = write!(body, "<td>{}</td>", r * 8 + c);
        }
        body.push_str("</tr>");
    }
    body.push_str("</tbody></table>");
    pages.push((
        "big-table",
        doc("Big table", "table{border-collapse:collapse}td,th{border:1px solid #999;padding:2px 6px}tr:nth-child(even){background:#eef}", &body),
    ));
    // Deep flex + grid.
    let mut body = String::new();
    for _ in 0..30 {
        body.push_str("<div class=f>");
    }
    body.push_str("<div class=g>");
    for i in 0..400 {
        let _ = write!(body, "<div>{i}</div>");
    }
    body.push_str("</div>");
    for _ in 0..30 {
        body.push_str("<span>x</span></div>");
    }
    pages.push((
        "deep-flex-grid",
        doc(
            "Deep flex and grid",
            ".f{display:flex;padding:2px;border:1px solid #ccc;gap:2px}.f>span{flex:0 0 auto}\
             .g{display:grid;grid-template-columns:repeat(20,1fr);gap:2px;flex:1}.g>div{background:#def;text-align:center}",
            &body,
        ),
    ));
    // Many images.
    let mut body = String::new();
    for i in 0..300u32 {
        let name = format!("img/{i}.png");
        let path = dir.join(&name);
        if !path.is_file() {
            let mut img = RgbaImage::new(48, 48);
            for y in 0..48u32 {
                for x in 0..48u32 {
                    let p = ((y * 48 + x) * 4) as usize;
                    img.data[p] = ((x * 5 + i * 7) % 256) as u8;
                    img.data[p + 1] = ((y * 5 + i * 13) % 256) as u8;
                    img.data[p + 2] = ((i * 31) % 256) as u8;
                    img.data[p + 3] = 255;
                }
            }
            img.save_png(&path).map_err(|e| e.to_string())?;
        }
        let _ = write!(body, "<img src=\"{name}\" width=48 height=48 alt=\"\">");
    }
    pages.push(("many-images", doc("Many images", "img{margin:2px}", &body)));
    for p in CSS_PAGES {
        pages.push((p.id, css_page(p.id)));
    }
    for (id, html) in pages {
        std::fs::write(dir.join(format!("{id}.html")), html).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn css_page(id: &str) -> String {
    let (style, body): (&str, String) = match id {
        "css-box-model" => (
            ".b{width:200px;padding:10px 20px;margin:12px;border:4px solid #36c;background:#eef}\
             .b2{box-sizing:border-box;border-style:dashed;border-color:#c63}\
             .b3{border-width:2px 8px;border-style:dotted double;margin-left:auto;margin-right:auto}\
             .in{display:inline-block;width:80px;height:40px;margin:4px;border:1px solid #000;vertical-align:middle}\
             .collapse{margin:24px 0;background:#fee}",
            "<div class=b>content-box</div><div class='b b2'>border-box dashed</div>\
             <div class='b b3'>auto margins dotted/double</div><div class=collapse>margin collapse A</div>\
             <div class=collapse>margin collapse B</div><span class=in></span><span class=in style='height:60px'></span>text\
             <span class=in style='vertical-align:top'></span>"
                .into(),
        ),
        "css-backgrounds" => (
            ".t{display:inline-block;width:220px;height:140px;margin:10px;vertical-align:top}\
             .l{background:linear-gradient(135deg,#f06,#48f)}.r{background:radial-gradient(circle at 30% 30%,#ff0,#f80 40%,#600)}\
             .rad{background:#4a8;border-radius:24px 60px}.sh{background:#fff;box-shadow:6px 8px 12px rgba(0,0,0,.5);border:1px solid #ccc}\
             .rep{background:repeating-linear-gradient(45deg,#ddd 0 10px,#999 10px 20px)}\
             .multi{background:linear-gradient(rgba(255,0,0,.5),transparent),linear-gradient(90deg,#00f,#0f0)}\
             .circle{border-radius:50%;background:conic-gradient(red,yellow,lime,aqua,blue,magenta,red)}\
             .bord{border:10px solid;border-color:#c00 #0c0 #00c #cc0;border-radius:12px}",
            "<div class='t l'></div><div class='t r'></div><div class='t rad'></div><div class='t sh'></div>\
             <div class='t rep'></div><div class='t multi'></div><div class='t circle'></div><div class='t bord'></div>"
                .into(),
        ),
        "css-flexbox" => (
            ".f{display:flex;gap:8px;margin:10px 0;padding:6px;background:#eee}.f>div{background:#69c;color:#fff;padding:8px}\
             .grow>div:nth-child(2){flex:1}.wrap{flex-wrap:wrap;width:400px}.wrap>div{width:110px}\
             .col{flex-direction:column;height:180px;justify-content:space-between;width:200px}\
             .center{justify-content:center;align-items:center;height:100px}.rev{flex-direction:row-reverse}\
             .base{align-items:baseline}.base>div:first-child{font-size:30px}",
            "<div class='f grow'><div>A</div><div>B grows</div><div>C</div></div>\
             <div class='f wrap'><div>1</div><div>2</div><div>3</div><div>4</div><div>5</div></div>\
             <div class='f col'><div>top</div><div>middle</div><div>bottom</div></div>\
             <div class='f center'><div>centered</div></div><div class='f rev'><div>1</div><div>2</div><div>3</div></div>\
             <div class='f base'><div>Big</div><div>small baseline</div></div>"
                .into(),
        ),
        "css-grid" => (
            ".g{display:grid;gap:6px;margin:10px 0;background:#eee;padding:6px}.g>div{background:#c96;padding:6px;color:#fff}\
             .a{grid-template-columns:100px 1fr 2fr}.b{grid-template-columns:repeat(auto-fill,minmax(120px,1fr))}\
             .c{grid-template-areas:'h h h' 's m m' 'f f f';grid-template-columns:150px 1fr 1fr}\
             .c>.h{grid-area:h}.c>.s{grid-area:s}.c>.m{grid-area:m;min-height:80px}.c>.f{grid-area:f}\
             .d{grid-template-columns:repeat(4,60px);grid-auto-rows:40px}.d>.span{grid-column:span 2;grid-row:span 2}",
            "<div class='g a'><div>100px</div><div>1fr</div><div>2fr</div></div>\
             <div class='g b'><div>1</div><div>2</div><div>3</div><div>4</div><div>5</div><div>6</div><div>7</div></div>\
             <div class='g c'><div class=h>header</div><div class=s>side</div><div class=m>main</div><div class=f>footer</div></div>\
             <div class='g d'><div class=span>2×2</div><div>a</div><div>b</div><div>c</div><div>d</div><div>e</div></div>"
                .into(),
        ),
        "css-text" => (
            ".serif{font-family:'Times New Roman',serif}.mono{font-family:'Courier New',monospace}\
             .s12{font-size:12px}.s24{font-size:24px}.s40{font-size:40px;line-height:1}\
             .b{font-weight:bold}.i{font-style:italic}.u{text-decoration:underline}.lt{text-decoration:line-through red}\
             .up{text-transform:uppercase;letter-spacing:3px}.ws{word-spacing:12px}.c{text-align:center}.r{text-align:right}\
             .j{text-align:justify;width:400px}.ind{text-indent:40px}.sh{text-shadow:2px 2px 2px #888}",
            format!(
                "<p class=serif>Serif: The quick brown fox jumps over the lazy dog.</p>\
                 <p class=mono>Monospace: The quick brown fox.</p><p class=s12>12px text</p><p class=s24>24px text</p>\
                 <p class=s40>40px line-height 1</p><p><span class=b>bold</span> <span class=i>italic</span> \
                 <span class=u>underline</span> <span class=lt>line-through</span></p><p class=up>uppercase spaced</p>\
                 <p class=ws>word spacing twelve pixels</p><p class=c>centered</p><p class=r>right aligned</p>\
                 <p class='j ind'>{LOREM}</p><p class='s24 sh'>Text shadow</p>"
            ),
        ),
        "css-tables" => (
            "table{margin:10px 0}td,th{padding:4px 8px}.c{border-collapse:collapse}.c td,.c th{border:1px solid #333}\
             .s{border-spacing:6px;border:2px solid #36c}.s td{border:1px solid #36c}\
             .z tr:nth-child(odd){background:#eef}caption{font-weight:bold}.fixed{table-layout:fixed;width:400px}",
            "<table class='c z'><caption>Collapsed</caption><tr><th>H1</th><th>H2</th><th>H3</th></tr>\
             <tr><td>a</td><td rowspan=2>rowspan</td><td>c</td></tr><tr><td>d</td><td>f</td></tr>\
             <tr><td colspan=3>colspan 3</td></tr></table>\
             <table class=s><tr><td>separate</td><td>borders</td></tr><tr><td>with</td><td>spacing</td></tr></table>\
             <table class='c fixed'><tr><td style='width:50px'>50</td><td>auto</td><td>auto auto auto auto</td></tr></table>"
                .into(),
        ),
        "css-positioning" => (
            ".rel{position:relative;width:500px;height:300px;background:#eee;margin:10px}\
             .abs{position:absolute;width:120px;height:80px;opacity:.85}\
             .a1{top:10px;left:10px;background:#c33;z-index:2}.a2{top:40px;left:60px;background:#3c3;z-index:1}\
             .a3{bottom:10px;right:10px;background:#33c}.a4{top:50%;left:50%;transform:translate(-50%,-50%);background:#cc3;z-index:3}\
             .flt{float:left;width:100px;height:60px;background:#9cf;margin:4px}.clr{clear:both}",
            format!(
                "<div class=rel><div class='abs a1'>z2</div><div class='abs a2'>z1</div><div class='abs a3'>br</div>\
                 <div class='abs a4'>center</div></div><div class=flt></div><div class=flt></div><p>{LOREM}</p>\
                 <div class=clr></div>"
            ),
        ),
        "css-transforms" => (
            ".t{display:inline-block;width:100px;height:100px;margin:30px;background:#58c;color:#fff}\
             .r{transform:rotate(30deg)}.s{transform:scale(1.4,.6)}.k{transform:skewX(20deg)}\
             .o{opacity:.4}.n{transform:translate(20px,10px) rotate(-15deg)}.or{transform-origin:0 0;transform:rotate(15deg)}",
            "<div class='t r'>rotate</div><div class='t s'>scale</div><div class='t k'>skew</div>\
             <div class='t o'>opacity</div><div class='t n'>combined</div><div class='t or'>origin</div>"
                .into(),
        ),
        "css-lists" => (
            "ol.r{list-style-type:upper-roman}ul.sq{list-style-type:square}ul.none{list-style:none}\
             .cnt{counter-reset:sec}.cnt h3::before{counter-increment:sec;content:counter(sec) '. '}\
             ol.in{list-style-position:inside;background:#eee}",
            "<ul><li>disc</li><li>items<ul><li>nested circle</li></ul></li></ul><ol><li>one</li><li>two</li></ol>\
             <ol class=r><li>roman</li><li>numerals</li></ol><ul class=sq><li>square</li></ul>\
             <ol class=in><li>inside</li></ol><div class=cnt><h3>Counter</h3><h3>Counter</h3></div>"
                .into(),
        ),
        "css-forms" => (
            "label{display:block;margin:8px 0}",
            "<label>Text <input type=text value='hello'></label><label>Password <input type=password value='x'></label>\
             <label><input type=checkbox checked> checkbox</label><label><input type=radio checked> radio</label>\
             <label>Select <select><option>one</option><option>two</option></select></label>\
             <label>Textarea <textarea rows=3>text</textarea></label><button>Button</button> <input type=submit>\
             <label>Range <input type=range></label>"
                .into(),
        ),
        "css-svg" => (
            "svg{border:1px solid #ccc;margin:6px}",
            "<svg width=300 height=200><rect x=10 y=10 width=100 height=80 fill='#c33' rx=10/>\
             <circle cx=200 cy=60 r=50 fill='none' stroke='#36c' stroke-width=6/>\
             <path d='M10 180 Q 80 110 150 180 T 290 180' fill='none' stroke='#393' stroke-width=4/>\
             <polygon points='160,120 190,180 130,180' fill='#cc3'/></svg>\
             <svg width=200 height=200 viewBox='0 0 100 100'><defs><linearGradient id=g><stop offset=0 stop-color='#f06'/>\
             <stop offset=1 stop-color='#48f'/></linearGradient></defs><rect width=100 height=100 fill='url(#g)'/>\
             <text x=50 y=55 font-size=14 text-anchor=middle fill='#fff'>SVG</text></svg>"
                .into(),
        ),
        _ => ("", String::new()),
    };
    doc(id, style, &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://example.org/dir/page.html").unwrap()
    }

    fn mapper(u: &Url, kind: Kind) -> Option<String> {
        match kind {
            Kind::Fetch if !u.href().contains("fail") => Some(format!(
                "res/{}",
                u.pathname().trim_start_matches('/').replace('/', "_")
            )),
            _ => None,
        }
    }

    #[test]
    fn rewrites_html_references() {
        let html = r#"<html><head><base href="https://cdn.example.org/b/"><link rel="stylesheet" href="s.css" integrity="sha-x">
<meta http-equiv="Content-Security-Policy" content="x"><script src='/app.js?v=1&amp;x=2' nonce=abc></script>
<link rel=icon href=/favicon.ico><link rel=canonical href="https://example.org/"></head>
<body style="background:url(bg.png)"><img src=a.png srcset="a.png 1x, b.png 2x"><iframe src="https://ads.example/"></iframe>
<img src="fail.png"><!-- <img src=c.png> --><style>p{background:url('d.png')}</style><a href="/x">x</a></body></html>"#;
        let out = rewrite_html(html, &base(), &mut mapper);
        assert!(!out.contains("<base"), "{out}");
        assert!(!out.contains("integrity"));
        assert!(!out.contains("nonce"));
        assert!(!out.contains("Content-Security-Policy"));
        assert!(
            out.contains(r#"<link rel="stylesheet" href="res/b_s.css" >"#),
            "{out}"
        );
        assert!(
            out.contains(r#"<script src="res/app.js" ></script>"#),
            "{out}"
        );
        assert!(
            out.contains(r#"<link rel=icon href="/__offline__/"#),
            "{out}"
        );
        assert!(out.contains(r#"href="https://example.org/""#));
        assert!(
            out.contains(r#"style="background:url(&quot;res/b_bg.png&quot;)""#),
            "{out}"
        );
        assert!(
            out.contains(r#"srcset="res/b_a.png 1x, res/b_b.png 2x""#),
            "{out}"
        );
        assert!(out.contains(r#"<iframe src="/__offline__/"#));
        assert!(out.contains(r#"<img src="/__offline__/"#));
        assert!(out.contains("<!-- <img src=c.png> -->"));
        assert!(out.contains(r#"p{background:url("res/b_d.png")}"#), "{out}");
        assert!(out.contains(r#"<a href="/x">"#));
    }

    #[test]
    fn rewrites_css() {
        let css = r#"@import "a.css"; @import url(b.css) screen; .x{background:url( "img/c.png" )} .y{background:url(data:image/png;base64,AA)} .z{src:url(fail.woff2)}"#;
        let mut calls = Vec::new();
        let out = rewrite_css(css, &base(), &mut |u, import| {
            calls.push((u.pathname(), import));
            (!u.pathname().contains("fail"))
                .then(|| u.pathname().rsplit('/').next().unwrap().to_owned())
        });
        assert!(out.contains(r#"@import "a.css";"#), "{out}");
        assert!(out.contains(r#"@import url("b.css") screen"#), "{out}");
        assert!(out.contains(r#"url("c.png")"#));
        assert!(out.contains("url(data:image/png;base64,AA)"));
        assert!(out.contains(r#"url("/__offline__/"#));
        assert_eq!(calls[0], ("/dir/a.css".into(), true));
        assert_eq!(calls[1], ("/dir/b.css".into(), true));
        assert_eq!(calls[2], ("/dir/img/c.png".into(), false));
    }

    #[test]
    fn entities_and_extensions() {
        assert_eq!(decode_entities("a&amp;b&#x41;&#66;&bogus"), "a&bAB&bogus");
        let u = Url::parse("https://x/y/z.woff2?v=3").unwrap();
        assert_eq!(extension("", &u), "woff2");
        assert_eq!(extension("text/css; charset=utf-8", &u), "css");
        assert_eq!(extension("", &Url::parse("https://x/").unwrap()), "bin");
    }

    #[test]
    fn synthetic_pages_are_generated() {
        let dir = std::env::temp_dir().join(format!("rustomium-bench-syn-{}", std::process::id()));
        write_synthetic(&dir).unwrap();
        for p in STRESS.iter().chain(CSS_PAGES) {
            let html = std::fs::read_to_string(dir.join(format!("{}.html", p.id))).unwrap();
            assert!(html.starts_with("<!DOCTYPE html>"), "{}", p.id);
            assert!(html.len() > 300, "{}", p.id);
        }
        assert!(dir.join("img/299.png").is_file());
        let _ = std::fs::remove_dir_all(dir);
    }
}
