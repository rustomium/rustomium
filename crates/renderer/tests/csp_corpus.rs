//! Real pages under strict policies in the style of real sites: what the
//! policy allows loads as without one, what it forbids is never asked for.
//!
//! Needs the recorded pages of `cargo xtask bench` (their own policies were
//! removed when they were recorded): `RUSTOMIUM_CORPUS=…/target/bench/corpus
//! cargo test -p rustomium-renderer --test csp_corpus -- --ignored --nocapture`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererOptions, ToRenderer, Viewport, spawn_renderer,
};

/// A way to write policies.
struct Style {
    name: &'static str,
    /// `CDN` is the other host, `SITE` the page's name.
    policy: &'static str,
    /// The scripts of the page get the nonce.
    nonces: bool,
}

const STYLES: &[Style] = &[
    // github.com: no inline scripts, hosts with paths, nothing by default.
    Style {
        name: "github",
        policy: "default-src 'none'; base-uri 'self'; child-src 'self' blob:; \
                 connect-src 'self' CDN/SITE/res/ wss://alive.example; font-src 'self' CDN/SITE/res/; \
                 form-action 'self' gist.example; frame-ancestors 'none'; frame-src 'self' CDN/SITE/; \
                 img-src 'self' data: blob: CDN/SITE/res/ *.usercontent.example; manifest-src 'self'; \
                 media-src CDN/SITE/res/; script-src CDN/SITE/res/ 'self'; \
                 style-src 'unsafe-inline' CDN/SITE/res/ 'self'; upgrade-insecure-requests; \
                 worker-src CDN/SITE/ blob: 'self'; report-uri /csp-report",
        nonces: false,
    },
    // Google: whoever has the nonce is trusted, and whom it brings along.
    Style {
        name: "google",
        policy: "object-src 'none'; base-uri 'self'; script-src 'nonce-R4nd0m' 'strict-dynamic' \
                 'report-sample' 'unsafe-eval' 'unsafe-inline' https: http:; report-uri /csp-report",
        nonces: true,
    },
    // A plain list of hosts.
    Style {
        name: "hosts",
        policy: "default-src 'self' CDN data: blob: 'unsafe-inline' 'unsafe-eval'; \
                 report-uri /csp-report",
        nonces: true,
    },
];

/// Never allowed: a third host, which every page gets some markup for.
const EVIL: &str = r#"<img src="EVIL/evil.png"><link rel=stylesheet href="EVIL/evil.css"><iframe src="EVIL/evil.html"></iframe><script src="EVIL/evil.js"></script><script>document.title = 'injected'; new Image().src = 'EVIL/injected.png';</script>"#;

#[derive(Default)]
struct Served {
    policy: Option<String>,
    html: String,
    requested: BTreeSet<String>,
    /// What the violations are about, and how many.
    violations: BTreeMap<String, usize>,
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

fn handle(mut stream: TcpStream, root: &Path, state: &Mutex<Served>) -> Option<()> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let (mut evil, mut length) = (false, 0);
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).ok()? == 0 || h.trim().is_empty() {
            break;
        }
        let h = h.to_ascii_lowercase();
        evil |= h.starts_with("host: 127.0.0.2");
        if let Some(n) = h.strip_prefix("content-length:") {
            length = n.trim().parse().unwrap_or(0);
        }
    }
    let mut report = vec![0; length];
    reader.read_exact(&mut report).ok()?;
    let target = line.split_whitespace().nth(1)?.to_owned();
    let path = target.split(['?', '#']).next()?.trim_start_matches('/');
    let mut extra = String::new();
    let body = {
        let mut s = state.lock().ok()?;
        let entry = if evil {
            format!("EVIL {target}")
        } else {
            target.clone()
        };
        if path == "csp-report" {
            let report = String::from_utf8_lossy(&report).into_owned();
            let field = |name: &str| {
                let rest = report.split_once(&format!("\"{name}\":"))?.1;
                rest.trim_start_matches('"').split('"').next()
            };
            let about = format!(
                "{} {} {}",
                field("effective-directive").unwrap_or_default(),
                field("blocked-uri").unwrap_or_default(),
                field("source-file").unwrap_or_default(),
            );
            *s.violations.entry(about).or_default() += 1;
        } else {
            s.requested.insert(entry);
        }
        if path.ends_with("/page.html") {
            if let Some(p) = &s.policy {
                extra = format!("Content-Security-Policy: {p}\r\n");
            }
            Some(s.html.clone().into_bytes())
        } else if path.contains("..") {
            None
        } else {
            std::fs::read(root.join(path)).ok()
        }
    };
    let status = if body.is_some() {
        "200 OK"
    } else {
        "404 Not Found"
    };
    let body = body.unwrap_or_default();
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{extra}Access-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
        content_type(path),
        body.len()
    )
    .ok()?;
    stream.write_all(&body).ok()
}

struct Outcome {
    requested: BTreeSet<String>,
    violations: BTreeMap<String, usize>,
    title: String,
}

fn load(url: &str, state: &Mutex<Served>, policy: Option<String>, html: String) -> Outcome {
    {
        let mut s = state.lock().expect("state");
        *s = Served {
            policy,
            html,
            ..Served::default()
        };
    }
    let r = spawn_renderer(
        &ThreadLauncher {
            transport: Transport::InProcessSerialized,
        },
        NetClient::launch_in_process(NetConfig::default()).expect("net"),
        RendererOptions::default(),
        None,
    )
    .expect("renderer");
    r.send(ToRenderer::Resize(Viewport {
        width: 1280.0,
        height: 800.0,
        scale: 1.0,
        dark: false,
    }));
    r.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: url.to_owned(),
    });
    let mut title = String::new();
    let start = Instant::now();
    let mut last = 0;
    let mut quiet = Instant::now();
    // Until nothing was requested for a while.
    while start.elapsed() < Duration::from_secs(60) && quiet.elapsed() < Duration::from_secs(4) {
        match r.recv_timeout(Duration::from_millis(100)) {
            Ok(Some(FromRenderer::Title(t))) => title = t,
            Ok(_) => {}
            Err(_) => break,
        }
        let n = state.lock().expect("state").requested.len();
        if n != last {
            last = n;
            quiet = Instant::now();
        }
    }
    let _ = r.shutdown();
    let state = state.lock().expect("state");
    Outcome {
        requested: state.requested.clone(),
        violations: state.violations.clone(),
        title,
    }
}

/// The page with every second resource on the CDN.
fn html_of(root: &Path, site: &str, cdn: &str, nonces: bool) -> String {
    let html = std::fs::read(root.join(site).join("index.html")).expect("index.html");
    let html = String::from_utf8_lossy(&html).into_owned();
    let mut out = String::with_capacity(html.len());
    let mut n = 0;
    let mut rest = html.as_str();
    while let Some(i) = rest.find("\"res/") {
        n += 1;
        out.push_str(&rest[..=i]);
        if n % 2 == 0 {
            out.push_str(&format!("{cdn}/{site}/"));
        }
        rest = &rest[i + 1..];
    }
    out.push_str(rest);
    if nonces {
        out = out.replace("<script", "<script nonce=\"R4nd0m\"");
        // (Also in the strings of scripts, where that is no harm.)
    }
    out
}

#[test]
#[ignore = "needs the recorded pages"]
fn real_pages_load_what_their_policy_allows() {
    let root = PathBuf::from(std::env::var("RUSTOMIUM_CORPUS").expect("RUSTOMIUM_CORPUS"));
    let only = std::env::var("ONLY").unwrap_or_default();
    let state = Arc::new(Mutex::new(Served::default()));
    let listener = TcpListener::bind("0.0.0.0:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    {
        let (root, state) = (root.clone(), state.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (root, state) = (root.clone(), state.clone());
                std::thread::spawn(move || handle(stream, &root, &state));
            }
        });
    }
    let cdn = format!("http://localhost:{port}");
    let evil = EVIL.replace("EVIL", &format!("http://127.0.0.2:{port}"));
    let mut sites: Vec<String> = std::fs::read_dir(&root)
        .expect("corpus")
        .flatten()
        .filter(|e| e.path().join("index.html").is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|s| only.is_empty() || only.split(',').any(|o| o == s))
        .collect();
    sites.sort();
    let mut failures = Vec::new();
    for site in sites {
        let url = format!("http://127.0.0.1:{port}/{site}/page.html");
        for style in STYLES {
            let plain = html_of(&root, &site, &cdn, style.nonces);
            let base = load(&url, &state, None, plain.clone());
            let policy = style.policy.replace("CDN", &cdn).replace("SITE", &site);
            let out = load(&url, &state, Some(policy), format!("{plain}{evil}"));
            let of_evil: Vec<_> = out
                .requested
                .iter()
                .filter(|r| {
                    r.starts_with("EVIL")
                        // (Google's policy says nothing about the others.)
                        && (style.name != "google" || r.ends_with(".js"))
                })
                .collect();
            if !of_evil.is_empty() || out.title == "injected" {
                // (The host list allows inline scripts.)
                if style.name != "hosts" || !of_evil.is_empty() {
                    failures.push(format!(
                        "{site}/{}: let in {of_evil:?} {}",
                        style.name, out.title
                    ));
                }
            }
            let missing: Vec<_> = base
                .requested
                .iter()
                .filter(|r| !r.starts_with("EVIL") && !out.requested.contains(*r))
                .collect();
            let unexpected: Vec<_> = out
                .violations
                .iter()
                .filter(|(m, _)| !m.contains("127.0.0.2"))
                .collect();
            println!(
                "{site}/{}: {} requests without a policy, {} with it, {} missing; {} other violations",
                style.name,
                base.requested.len(),
                out.requested
                    .iter()
                    .filter(|r| !r.starts_with("EVIL"))
                    .count(),
                missing.len(),
                unexpected.iter().map(|(_, n)| **n).sum::<usize>(),
            );
            for m in missing.iter().take(8) {
                println!("    missing {m}");
            }
            for (m, n) in unexpected.iter().take(8) {
                println!("    {n}x {}", m.chars().take(230).collect::<String>());
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
