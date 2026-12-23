//! wptserve's template substitution (`{{…}}` of `.sub.` files, of
//! `.sub.headers` files and of the `sub` pipe), after its `pipes.py`.

use std::collections::HashMap;

/// The ports of the servers `wpt run` starts, by scheme.
const PORTS: &[(&str, &[&str])] = &[
    ("http", &["8000", "8001"]),
    ("https", &["8443", "8444"]),
    ("http-local", &["8002"]),
    ("https-local", &["8445"]),
    ("http-public", &["8003"]),
    ("https-public", &["8446"]),
    ("ws", &["8888"]),
    ("wss", &["8889"]),
    ("h2", &["9000"]),
    ("webtransport-h3", &["11000"]),
];

/// The subdomains the server has names for, and their ASCII forms.
const SUBDOMAINS: &[(&str, &str)] = &[
    ("", ""),
    ("www", "www."),
    ("www1", "www1."),
    ("www2", "www2."),
    ("天気の良い日", "xn--n8j6ds53lwwkrqhv28a."),
    ("élève", "xn--lve-6lad."),
];

/// How values are escaped: in markup, or not at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Escape {
    Html,
    None,
}

impl Escape {
    /// What wptserve does for a `.sub.` file at this path.
    pub(crate) fn for_path(path: &str) -> Escape {
        let ext = path.rsplit_once('.').map_or("", |(_, e)| e);
        if matches!(ext, "html" | "htm" | "xht" | "xhtml" | "xml" | "svg") {
            Escape::Html
        } else {
            Escape::None
        }
    }

    fn apply(self, value: &str) -> String {
        match self {
            Escape::None => value.to_owned(),
            Escape::Html => value
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('"', "&quot;")
                .replace('\'', "&#x27;"),
        }
    }
}

/// A version 4 UUID.
fn uuid() -> String {
    use std::hash::{BuildHasher, Hasher};
    let word = || {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u8(0);
        h.finish()
    };
    let (a, b) = (word(), word());
    format!(
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        a >> 32,
        (a >> 16) & 0xffff,
        a & 0xfff,
        0x8000 | (b >> 48) & 0x3fff,
        b & 0xffff_ffff_ffff
    )
}

/// The text of the request a template is filled in for.
struct Request<'a> {
    scheme: &'a str,
    hostname: &'a str,
    port: &'a str,
    path: &'a str,
    query: &'a str,
}

impl<'a> Request<'a> {
    fn new(url: &'a str) -> Self {
        let url = url.split('#').next().unwrap_or(url);
        let (scheme, rest) = url.split_once("://").unwrap_or(("http", ""));
        let at = rest.find(['/', '?']).unwrap_or(rest.len());
        let (host, rest) = rest.split_at(at);
        let (hostname, port) = host.split_once(':').unwrap_or((host, ""));
        let port = match port {
            "" if scheme == "https" => "443",
            "" => "80",
            port => port,
        };
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        Request {
            scheme,
            hostname,
            port,
            path: if path.is_empty() { "/" } else { path },
            query,
        }
    }

    /// `{{GET[name]}}`: the first value (empty without).
    fn get(&self, name: &str) -> String {
        let decode = crate::wpt_serve::percent_decode;
        self.query
            .split('&')
            .map(|p| p.split_once('=').unwrap_or((p, "")))
            .find(|(k, _)| decode(k) == name)
            .map(|(_, v)| decode(v))
            .unwrap_or_default()
    }

    fn location(&self, part: &str) -> Option<String> {
        let Request {
            scheme,
            hostname,
            port,
            path,
            query,
        } = self;
        Some(match part {
            "server" => format!("{scheme}://{hostname}:{port}"),
            "scheme" => (*scheme).to_owned(),
            "host" => format!("{hostname}:{port}"),
            "hostname" => (*hostname).to_owned(),
            "port" => (*port).to_owned(),
            "path" | "pathname" => (*path).to_owned(),
            "query" => format!("?{query}"),
            _ => return None,
        })
    }
}

fn domain(host: &str, sub: &str) -> Option<String> {
    let host = match host {
        "" => "web-platform.test",
        "alt" => "not-web-platform.test",
        _ => return None,
    };
    let (_, prefix) = SUBDOMAINS.iter().find(|(name, _)| *name == sub)?;
    Some(format!("{prefix}{host}"))
}

/// The value of `name[index]…` or `name()`, `None` if there is none (which
/// is a server error in wptserve).
fn value(request: &Request<'_>, name: &str, rest: &str) -> Option<String> {
    let mut indexes = Vec::new();
    let mut left = rest;
    while let Some(r) = left.strip_prefix('[') {
        let (index, r) = r.split_once(']')?;
        indexes.push(index);
        left = r;
    }
    match (name, &indexes[..], left) {
        ("host", [], "") => domain("", ""),
        ("uuid", [], "()") => Some(uuid()),
        ("location", [part], "") => request.location(part),
        ("domains", [sub], "") => domain("", sub),
        ("hosts", [host, sub], "") => domain(host, sub),
        ("GET", [name], "") => Some(request.get(name)),
        ("ports", [scheme, index], "") => {
            let (_, ports) = PORTS.iter().find(|(s, _)| s == scheme)?;
            let port = ports.get(index.parse::<usize>().ok()?)?;
            Some((*port).to_owned())
        }
        _ => None,
    }
}

/// Fills in the templates of `source`, served for a request of `url`. What
/// cannot be filled in is left as it is.
pub(crate) fn substitute(source: &str, url: &str, escape: Escape) -> String {
    let request = Request::new(url);
    let mut variables: HashMap<&str, String> = HashMap::new();
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(open) = rest.find("{{") {
        let (before, from) = rest.split_at(open);
        out.push_str(before);
        // (`{{([^}]*)}}`)
        let end = from.find('}').unwrap_or(from.len());
        if !from[end..].starts_with("}}") {
            out.push('{');
            rest = &from[1..];
            continue;
        }
        let content = from[2..end].trim();
        rest = &from[end + 2..];
        // `$name:` stores the value as well.
        let (variable, expression) = match content.split_once(':') {
            Some((v, e)) if v.starts_with('$') => (Some(v), e),
            _ => (None, content),
        };
        let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
        let at = expression.find(|c| !word(c)).unwrap_or(expression.len());
        let (name, tail) = expression.split_at(at);
        let found = match variables.get(name) {
            Some(value) if tail.is_empty() => Some(value.clone()),
            _ => value(&request, name, tail),
        };
        match found {
            Some(value) => {
                out.push_str(&escape.apply(&value));
                if let Some(v) = variable {
                    variables.insert(v, value);
                }
            }
            None => {
                out.push_str(&from[..end + 2]);
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://www1.web-platform.test:8443/a/b.sub.html?x=1%20%3C&y=#f";

    fn sub(source: &str) -> String {
        substitute(source, URL, Escape::Html)
    }

    #[test]
    fn templates_are_filled_in() {
        for (template, value) in [
            ("{{host}}", "web-platform.test"),
            ("{{domains[www]}}", "www.web-platform.test"),
            ("{{hosts[alt][]}}", "not-web-platform.test"),
            ("{{hosts[][www2]}}", "www2.web-platform.test"),
            ("{{ports[http][1]}}", "8001"),
            (
                "{{location[server]}}",
                "https://www1.web-platform.test:8443",
            ),
            ("{{location[host]}}", "www1.web-platform.test:8443"),
            ("{{location[path]}}", "/a/b.sub.html"),
            ("{{GET[x]}}|{{GET[y]}}|{{GET[z]}}", "1 &lt;||"),
        ] {
            assert_eq!(sub(template), value, "{template}");
        }
        assert_eq!(substitute("{{GET[x]}}", URL, Escape::None), "1 <");
    }

    #[test]
    fn variables_keep_their_value() {
        let out = sub("{{$id:uuid()}} {{$id}} {{$id}}");
        let ids: Vec<&str> = out.split(' ').collect();
        assert_eq!(ids[0].len(), 36);
        assert!(ids.iter().all(|i| *i == ids[0]));
        assert_ne!(sub("{{uuid()}}"), sub("{{uuid()}}"));
    }

    #[test]
    fn other_braces_stay() {
        for text in ["{{unknown[x]}}", "a { b: {{ c } }", "{{", "{{{", "}}{{x"] {
            assert_eq!(sub(text), text);
        }
    }
}
