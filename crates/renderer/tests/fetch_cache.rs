//! `fetch(url, {cache})` from page script reaches the network service's
//! HTTP cache with its cache mode (the six Fetch `RequestCache` modes), in a
//! real renderer against a local server that counts requests.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig, SiteLock};
use rustomium_renderer::{
    FromRenderer, NavigationId, RendererOptions, ToRenderer, Viewport, spawn_site_renderer,
};

const PAGE: &str = r#"<!doctype html><title>waiting</title><script>
const keep = setInterval(() => {}, 10);
(async () => {
  const t = (p, o) => fetch(p, o).then((r) => r.text());
  const a = await t('/fresh');
  const b = await t('/fresh');
  const c = await t('/fresh', { cache: 'no-store' });
  const d = await t('/fresh', { cache: 'reload' });
  const after = await t('/fresh');
  const e = await t('/stale');
  const f = await t('/stale', { cache: 'force-cache' });
  const g = await t('/stale', { cache: 'no-cache' });
  let h;
  try { await fetch('/never', { cache: 'only-if-cached', mode: 'same-origin' }); h = 'hit'; } catch (x) { h = 'miss'; }
  let i;
  try { new Request('/x', { cache: 'only-if-cached' }); i = 'allowed'; } catch (x) { i = x.name; }
  document.title = ['result', a === b, c !== a, d !== c, after === d, f === e, g !== e, h, i].join(' ');
  clearInterval(keep);
})().catch((x) => { document.title = 'error ' + x; clearInterval(keep); });
</script>"#;

/// Serves the page and counting endpoints; returns the base URL and the
/// request counts per path.
fn serve() -> (String, Arc<Mutex<HashMap<String, usize>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let hits: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
    let counts = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut first = String::new();
            let _ = reader.read_line(&mut first);
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            let path = first.split_whitespace().nth(1).unwrap_or("/").to_owned();
            let n = {
                let mut h = counts.lock().expect("lock");
                let n = h.entry(path.clone()).or_default();
                *n += 1;
                *n
            };
            let (ct, cc, body) = match path.as_str() {
                "/" => ("text/html", "no-store", PAGE.to_owned()),
                "/fresh" => ("text/plain", "max-age=3600", format!("fresh {n}")),
                "/stale" => ("text/plain", "max-age=0", format!("stale {n}")),
                _ => ("text/plain", "no-store", format!("other {n}")),
            };
            let mut s = stream;
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: {ct}\r\ncache-control: {cc}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (format!("http://127.0.0.1:{}/", addr.port()), hits)
}

#[test]
fn page_fetch_passes_its_cache_mode_to_the_http_cache() {
    let (url, hits) = serve();
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    net.enable_http_cache(None, 16 * 1024 * 1024);
    let launcher = ThreadLauncher {
        transport: Transport::InProcessSerialized,
    };
    let renderer = spawn_site_renderer(
        &launcher,
        &net,
        SiteLock::for_url_str(&url),
        RendererOptions {
            system_fonts: false,
            javascript: true,
            logging: false,
        },
        None,
    )
    .expect("renderer");
    renderer.send(ToRenderer::Resize(Viewport::default()));
    renderer.send(ToRenderer::Navigate {
        id: NavigationId(1),
        url: url.clone(),
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut title = String::new();
    while Instant::now() < deadline && !(title.starts_with("result") || title.starts_with("error"))
    {
        if let Ok(Some(FromRenderer::Title(t))) = renderer.recv_timeout(Duration::from_millis(100))
        {
            title = t;
        }
    }
    renderer.shutdown();
    // Cached reuse, no-store and reload go to the network (reload stores
    // its result), force-cache reuses a stale response, no-cache
    // revalidates, only-if-cached never touches the network.
    assert_eq!(
        title, "result true true true true true true miss TypeError",
        "{title}"
    );
    let hits = hits.lock().expect("lock");
    assert_eq!(hits.get("/fresh"), Some(&3));
    assert_eq!(hits.get("/stale"), Some(&2));
    assert_eq!(hits.get("/never"), None);
}
