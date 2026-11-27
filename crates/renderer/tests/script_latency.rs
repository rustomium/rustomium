//! A script inserted by another script runs soon after its body arrives,
//! even while the page keeps its event loop busy with a run of timers
//! (news sites probe for ad blockers that way: they insert an ad SDK's
//! `<script>` and remove it again if it has not loaded within a second or
//! so; the SDK then refuses to run without its element). The request must
//! leave when the inserting task ends, and the script's task must not wait
//! for the rest of the renderer's run of page tasks.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{
    NavigationId, RendererOptions, Viewport, load_blocking, settle_after_load, spawn_renderer,
};

/// 60 timer tasks of 40 ms each, all due at once; the task that queues
/// them inserts the script and, like an ad-block probe, removes it after
/// 600 ms if it has not loaded.
const PAGE: &str = r#"<!doctype html><title>waiting</title>
<script>
  let inserted = 0;
  const busy = () => {
    const end = performance.now() + 40;
    while (performance.now() < end) {}
  };
  addEventListener('load', () => {
    setTimeout(() => {
      inserted = performance.now();
      const s = document.createElement('script');
      s.src = '/sdk.js';
      s.onload = () => { if (!window.sdkError) document.title = 'ran after ' + Math.round(window.sdkRan - inserted) + ' ms'; };
      document.head.appendChild(s);
      setTimeout(() => { if (s.parentNode) s.remove(); }, 600);
      for (let i = 0; i < 60; i++) setTimeout(busy, 0);
    }, 0);
  });
</script>"#;

/// The SDK checks that its element is still in the document.
const SDK: &str = r#"
  window.sdkRan = performance.now();
  if (!document.querySelector('script[src="/sdk.js"]')) {
    window.sdkError = true;
    document.title = 'element removed before the script ran';
  }
"#;

fn respond(stream: &mut TcpStream, content_type: &str, body: &str) {
    let out = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(out.as_bytes());
}

fn handle(mut stream: TcpStream) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
    }
    match path.as_str() {
        "/" => respond(&mut stream, "text/html", PAGE),
        "/sdk.js" => {
            // A CDN round trip.
            std::thread::sleep(Duration::from_millis(100));
            respond(&mut stream, "text/javascript", SDK);
        }
        _ => respond(&mut stream, "text/plain", ""),
    }
}

#[test]
fn inserted_script_runs_soon_after_arriving_behind_a_run_of_timers() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || handle(stream));
        }
    });
    let net = NetClient::launch_in_process(NetConfig::default()).expect("net");
    let r = spawn_renderer(
        &ThreadLauncher {
            transport: Transport::InProcessSerialized,
        },
        net,
        RendererOptions {
            system_fonts: false,
            ..RendererOptions::default()
        },
        None,
    )
    .expect("renderer");
    let viewport = Viewport {
        width: 200.0,
        height: 200.0,
        scale: 1.0,
        dark: false,
    };
    let id = NavigationId(1);
    let mut out = load_blocking(
        &r,
        id,
        &format!("http://127.0.0.1:{port}/"),
        viewport,
        Duration::from_secs(60),
    );
    assert!(out.complete);
    settle_after_load(
        &r,
        id,
        &mut out,
        Duration::from_millis(3500),
        Duration::from_secs(20),
    );
    let ms: f64 = out
        .title
        .strip_prefix("ran after ")
        .and_then(|t| t.strip_suffix(" ms"))
        .and_then(|t| t.parse().ok())
        .unwrap_or_else(|| panic!("the script did not run in time: {:?}", out.title));
    // 100 ms on the network plus at most a 40 ms task on either side; the
    // slack covers slow test machines (a run of page tasks lasts 1 s).
    assert!(ms < 500.0, "the script ran {ms} ms after its insertion");
    let _ = r.shutdown();
}
