//! Fetches a URL through the network service and prints the response.
//!
//! ```text
//! cargo run -p rustomium-net --example fetch -- https://example.com
//! ```
//!
//! The status line, final URL and headers go to stderr; the body goes to stdout.

use std::io::Write;
use std::process::ExitCode;

use rustomium_net::{FetchEvent, FetchRequest, NetClient, NetConfig};

fn main() -> ExitCode {
    let Some(url) = std::env::args().nth(1) else {
        eprintln!("usage: fetch <url>");
        return ExitCode::FAILURE;
    };
    let client = match NetClient::launch_in_process(NetConfig::default()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("fetch: {e}");
            return ExitCode::FAILURE;
        }
    };
    let started = std::time::Instant::now();
    let mut handle = client.start(FetchRequest::navigate(url));
    let mut stdout = std::io::stdout().lock();
    let mut total = 0usize;
    let code = loop {
        match handle.blocking_next_event() {
            Some(FetchEvent::Head(head)) => {
                eprintln!("{} {} {}", head.http_version, head.status, head.status_text);
                eprintln!("url: {}", head.url());
                if head.redirected() {
                    eprintln!("redirects: {}", head.url_list.len() - 1);
                }
                for (name, value) in head.headers.iter() {
                    eprintln!("{name}: {}", String::from_utf8_lossy(value));
                }
                eprintln!();
            }
            Some(FetchEvent::Body(chunk)) => {
                total += chunk.len();
                if stdout.write_all(&chunk).is_err() {
                    break ExitCode::FAILURE;
                }
            }
            Some(FetchEvent::Timing(t)) => eprintln!("{t:?}"),
            Some(FetchEvent::Done) => {
                eprintln!("\n-- {total} body bytes in {:.0?}", started.elapsed());
                break ExitCode::SUCCESS;
            }
            Some(FetchEvent::Failed(e)) => {
                eprintln!("fetch: {e}");
                break ExitCode::FAILURE;
            }
            None => break ExitCode::FAILURE,
        }
    };
    drop(handle);
    client.shutdown();
    code
}
