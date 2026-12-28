//! Form submissions end to end: what servers hear of a form that is
//! submitted to a frame, the page around it or a new tab, and what the
//! pages see of it. The page is on one site (`127.0.0.1`), the others are
//! names under `localhost`; frames of other sites run in renderers of
//! their own.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustomium_net::{NetClient, NetConfig};
use rustomium_renderer::{RendererOptions, Viewport};

use super::{NavAction, Request, Tab, TabUpdate};

/// What the server heard.
#[derive(Debug, Clone, Default)]
struct Heard {
    method: String,
    /// The host's name.
    host: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

impl Heard {
    fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("-", String::as_str)
    }

    /// `METHOD host path body`.
    fn line(&self) -> String {
        format!("{} {} {} {}", self.method, self.host, self.path, self.body)
            .trim_end()
            .to_owned()
    }
}

/// Tells every window above it what was asked for.
const ECHO: &str = "<!doctype html><title>echo</title><script>
const said = 'echo ' + LINE;
for (let w = window; ; w = w.parent) { w.postMessage(said, '*'); if (w === w.parent) break; }
</script>";

/// Collects the messages and the loads of its frames in its title.
const NOTES: &str = "<!doctype html><title>-</title><script>
const notes = [];
const note = (s) => { notes.push(s); document.title = notes.join(' | '); };
addEventListener('message', (e) => note(e.data + ' from ' + new URL(e.origin === 'null' ? 'x://null' : e.origin).hostname));
</script>";

struct Server {
    port: u16,
    log: Arc<Mutex<Vec<Heard>>>,
}

type Pages = Arc<HashMap<String, (String, String)>>;

impl Server {
    /// Serves `pages` (path, header lines, HTML; `PORT` is replaced), and
    /// `/echo…`, `/redirect/<status>/<host>/<path>` and `/cookies`.
    fn new(pages: &[(&str, &str, &str)]) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        let fill = |s: &str| s.replace("PORT", &port.to_string());
        let pages: Pages = Arc::new(
            pages
                .iter()
                .map(|(path, headers, html)| {
                    let html = html.replace("NOTES", NOTES);
                    ((*path).to_owned(), (fill(headers), fill(&html)))
                })
                .collect(),
        );
        let log = Arc::new(Mutex::new(Vec::new()));
        let heard = log.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (pages, heard) = (pages.clone(), heard.clone());
                std::thread::spawn(move || answer(stream, port, &pages, &heard));
            }
        });
        Server { port, log }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn heard(&self) -> Vec<Heard> {
        self.log.lock().unwrap().clone()
    }

    /// The lines of the requests whose path starts with `path`.
    fn lines(&self, path: &str) -> Vec<String> {
        let heard = self.heard();
        let of = heard.iter().filter(|h| h.path.starts_with(path));
        of.map(Heard::line).collect()
    }

    fn one(&self, path: &str) -> Heard {
        let heard = self.heard();
        let mut of = heard.iter().filter(|h| h.path.starts_with(path));
        let first = of.next().unwrap_or_else(|| panic!("no {path}: {heard:#?}"));
        assert!(of.next().is_none(), "{path} asked for again: {heard:#?}");
        first.clone()
    }
}

fn answer(mut stream: TcpStream, port: u16, pages: &Pages, log: &Mutex<Vec<Heard>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut words = line.split_whitespace().map(str::to_owned);
    let mut heard = Heard {
        method: words.next().unwrap_or_default(),
        path: words.next().unwrap_or_default(),
        ..Heard::default()
    };
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            let (k, v) = (k.to_ascii_lowercase(), v.trim().to_owned());
            heard.headers.insert(k, v);
        }
    }
    let host = heard.header("host").to_owned();
    heard.host = host.split(':').next().unwrap_or("").to_owned();
    let length = heard.header("content-length").parse().unwrap_or(0);
    let mut body = vec![0; length];
    let _ = reader.read_exact(&mut body);
    heard.body = String::from_utf8_lossy(&body).into_owned();
    if heard.path != "/favicon.ico" {
        log.lock().unwrap().push(heard.clone());
    }
    let path = heard.path.split('?').next().unwrap_or("").to_owned();
    let (status, headers, html) = if let Some((headers, html)) = pages.get(&path) {
        let status = if headers.contains("Location:") {
            302
        } else {
            200
        };
        (status, headers.clone(), html.clone())
    } else if let Some(rest) = path.strip_prefix("/redirect/") {
        let mut parts = rest.splitn(3, '/');
        let status = parts.next().and_then(|s| s.parse().ok()).unwrap_or(302);
        let host = parts.next().unwrap_or("");
        let to = parts.next().unwrap_or("");
        let location = format!("Location: http://{host}:{port}/{to}\r\n");
        (status, location, String::new())
    } else if path == "/cookies" {
        let cookies = "Set-Cookie: strict=1; SameSite=Strict\r\nSet-Cookie: lax=1; SameSite=Lax\r\nSet-Cookie: plain=1\r\n";
        (200, cookies.to_owned(), "<title>cookies</title>".to_owned())
    } else {
        let line = heard.line().replace(['\r', '\n', '\'', '<'], " ");
        let html = ECHO.replace("LINE", &format!("'{line}'"));
        (200, String::new(), html)
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\nContent-Type: text/html\r\nCache-Control: no-store\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
}

fn tab() -> Tab {
    let net = NetClient::launch_in_process(NetConfig::default()).unwrap();
    let options = RendererOptions {
        system_fonts: false,
        ..RendererOptions::default()
    };
    let viewport = Viewport {
        width: 400.0,
        height: 300.0,
        scale: 1.0,
        dark: false,
    };
    Tab::new(1, net, None, options, viewport)
}

/// What a page asked to open in a new tab.
type Opened = Vec<(String, Option<Box<Request>>)>;

/// Does what the window does until `done` holds, at most `within`.
fn pump(
    tab: &mut Tab,
    within: Duration,
    opened: &mut Opened,
    mut done: impl FnMut(&Tab) -> bool,
) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        for update in tab.poll() {
            match update {
                TabUpdate::Navigate(url, replace, request) => {
                    let action = if replace {
                        NavAction::Replace
                    } else {
                        NavAction::Push
                    };
                    tab.navigate_as(&url, action, 0.0, request);
                }
                TabUpdate::HistoryGo(delta) => tab.go(delta, 0.0),
                TabUpdate::Open(url, _, request) => opened.push((url, request)),
                _ => {}
            }
        }
        if done(tab) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

/// Until the title contains `text`.
fn until(tab: &mut Tab, server: &Server, text: &str) {
    let seen = pump(tab, Duration::from_secs(20), &mut Vec::new(), |t| {
        t.title.contains(text)
    });
    assert!(
        seen,
        "no {text:?}: {:?} at {}\n{:#?}",
        tab.title,
        tab.url,
        server.heard()
    );
}

/// Long enough for what must not happen to happen.
fn wait(tab: &mut Tab) {
    pump(tab, Duration::from_millis(700), &mut Vec::new(), |_| false);
}

fn open(server: &Server, path: &str) -> Tab {
    let mut tab = tab();
    tab.navigate(&server.url(path), NavAction::Push, 0.0);
    tab
}

/// The hidden frame of a sign-in (OpenID Connect's `form_post`): the
/// identity provider's page in the frame posts the answer back to the
/// site, which remembers it, redirects and tells the page.
#[test]
fn a_hidden_frame_signs_in_with_a_posted_form() {
    let server = Server::new(&[
        (
            "/app",
            "Set-Cookie: strict=1; SameSite=Strict\r\nSet-Cookie: lax=1; SameSite=Lax\r\n",
            "NOTES<iframe name=signin style='display:none' onload='note(`load`)'
             src='http://idp.localhost:PORT/authorize?response_mode=form_post'></iframe>
             <script>addEventListener('load', () => note('page load'));</script>",
        ),
        (
            "/authorize",
            "",
            "<!doctype html><title>Working...</title>
             <form method=POST action='http://127.0.0.1:PORT/signin-oidc'>
             <input type=hidden name=id_token value='a.b+c'><input type=hidden name=state value='x y'></form>
             <script>document.forms[0].submit();</script>",
        ),
        ("/signin-oidc", "Location: /signed-in\r\n", ""),
        (
            "/signed-in",
            "",
            "<!doctype html><script>parent.postMessage('signed in ' + (parent.document.title !== undefined), '*');</script>",
        ),
    ]);
    let mut tab = open(&server, "/app");
    until(&mut tab, &server, "signed in true from 127.0.0.1");
    until(&mut tab, &server, "load");
    wait(&mut tab);
    let post = server.one("/signin-oidc");
    assert_eq!(
        post.line(),
        "POST 127.0.0.1 /signin-oidc id_token=a.b%2Bc&state=x+y"
    );
    let idp = format!("http://idp.localhost:{}", server.port);
    assert_eq!(post.header("origin"), idp);
    assert_eq!(post.header("referer"), format!("{idp}/"));
    assert_eq!(
        post.header("content-type"),
        "application/x-www-form-urlencoded"
    );
    assert_eq!(post.header("sec-fetch-site"), "cross-site");
    assert_eq!(post.header("sec-fetch-mode"), "navigate");
    assert_eq!(post.header("sec-fetch-dest"), "iframe");
    // The provider started it: cookies for the site's own requests stay.
    assert_eq!(post.header("cookie"), "-");
    let done = server.one("/signed-in");
    assert_eq!(done.line(), "GET 127.0.0.1 /signed-in");
    assert_eq!(done.header("origin"), "-");
    assert_eq!(done.header("cookie"), "-");
    // The page's `load` waited for the frame; the frame is the page's now.
    assert!(tab.title.contains("page load"), "{}", tab.title);
    assert!(tab.frames.is_empty(), "the frame is back in the page");
    assert_eq!(server.lines("/app").len(), 1);
}

/// A payment: the shop's page posts the order into the frame of the
/// provider, which passes it on to the bank with 307; the bank's page
/// posts back, and the provider tells the shop.
#[test]
fn a_payment_goes_through_a_frame() {
    let server = Server::new(&[
        (
            "/shop",
            "",
            "NOTES<form method=post target=pay action='http://pay.localhost:PORT/redirect/307/bank.localhost/challenge'>
             <input name=order value=42><button id=b name=how value=card>Pay</button></form>
             <iframe name=pay onload='note(`load`)'></iframe>
             <script>addEventListener('load', () => document.getElementById('b').click());</script>",
        ),
        (
            "/challenge",
            "",
            "<!doctype html><form method=post action='http://pay.localhost:PORT/result'><input name=code value=ok></form>
             <script>onload = () => setTimeout(() => document.forms[0].requestSubmit(), 50);</script>",
        ),
        (
            "/result",
            "",
            "<!doctype html><script>parent.postMessage('paid', '*');</script>",
        ),
    ]);
    let mut tab = open(&server, "/shop");
    until(&mut tab, &server, "paid from pay.localhost");
    wait(&mut tab);
    let (first, second) = (server.one("/redirect"), server.one("/challenge"));
    assert_eq!(
        first.line(),
        "POST pay.localhost /redirect/307/bank.localhost/challenge order=42&how=card"
    );
    assert_eq!(first.header("origin"), server.url(""));
    assert_eq!(
        second.line(),
        "POST bank.localhost /challenge order=42&how=card"
    );
    // (Two sites had a part in it.)
    assert_eq!(second.header("origin"), "null");
    let third = server.one("/result");
    assert_eq!(third.line(), "POST pay.localhost /result code=ok");
    assert_eq!(
        third.header("origin"),
        format!("http://bank.localhost:{}", server.port)
    );
    assert_eq!(server.lines("/shop").len(), 1);
}

/// 301, 302 and 303 make a `GET` of it, 307 and 308 do not: within the
/// site and to another, for a frame and for the tab. Nothing is asked for
/// twice.
#[test]
fn redirects_keep_or_drop_the_body() {
    let server = Server::new(&[(
        "/form",
        "",
        "NOTES<iframe name=f></iframe><form method=post><input name=a value=1></form>
         <script>const [action, target] = location.hash.slice(1).split('|');
         const form = document.forms[0]; form.action = action; form.target = target;
         onload = () => setTimeout(() => form.submit());</script>",
    )]);
    let mut n = 0;
    for target in ["f", "_self"] {
        for (from, to) in [
            ("127.0.0.1", "127.0.0.1"),
            ("127.0.0.1", "b.localhost"),
            ("b.localhost", "b.localhost"),
            ("b.localhost", "127.0.0.1"),
            ("b.localhost", "c.localhost"),
        ] {
            for status in [301, 302, 303, 307, 308] {
                n += 1;
                let port = server.port;
                let action = format!("http://{from}:{port}/redirect/{status}/{to}/echo{n}.");
                let mut tab = open(&server, &format!("/form#{action}|{target}"));
                let end = format!("/echo{n}.");
                let done = |_: &Tab| server.heard().iter().any(|h| h.path == end);
                assert!(
                    pump(&mut tab, Duration::from_secs(20), &mut Vec::new(), done),
                    "{action}: {:?} {:#?}",
                    tab.title,
                    server.heard().last()
                );
                pump(&mut tab, Duration::from_secs(20), &mut Vec::new(), |t| {
                    t.title.contains("echo")
                });
                let of: Vec<Heard> = server.heard();
                let of: Vec<&Heard> = of.iter().filter(|h| h.path.ends_with(&end)).collect();
                assert_eq!(of.len(), 2, "{action} to {target}: {of:#?}");
                assert_eq!(of[0].method, "POST");
                assert_eq!(of[0].body, "a=1");
                let (method, body) = match status {
                    307 | 308 => ("POST", "a=1"),
                    _ => ("GET", ""),
                };
                assert_eq!(
                    of[1].line(),
                    format!("{method} {to} {end} {body}").trim_end()
                );
                assert!(
                    tab.title.contains("echo"),
                    "{action} to {target}: {}",
                    tab.title
                );
            }
        }
    }
}

/// Which window a form goes to, with every method, also from a frame of
/// another site.
#[test]
fn forms_find_their_windows() {
    let form = "<form method=METHOD action='http://HOST:PORT/echo-NAME' target='TARGET'><input name=a value=1></form>";
    let f = |method: &str, host: &str, name: &str, target: &str| {
        form.replace("METHOD", method)
            .replace("HOST", host)
            .replace("NAME", name)
            .replace("TARGET", target)
    };
    let submit = "<script>onload = () => setTimeout(() => { for (const f of document.forms) f.submit(); });</script>";
    let child = |name: &str, target: &str| {
        format!(
            "<!doctype html><iframe name=inner></iframe>{}{submit}",
            f("post", "c.localhost", name, target)
        )
    };
    let (own, inner, parent, blank, get) = (
        child("own", "_self"),
        child("inner", "inner"),
        child("parent", "_parent"),
        child("blank", "_blank"),
        child("get", "_self").replace("method=post", "method=get"),
    );
    let page = format!(
        "NOTES<iframe name=near></iframe>{}{}<dialog open><form method=dialog></form></dialog>
         <iframe name=k src='http://b.localhost:PORT/HASH'></iframe>{submit}",
        f("post", "127.0.0.1", "near", "near"),
        f("get", "b.localhost", "far", "near2"),
    );
    let names = ["own", "inner", "get"];
    for name in names {
        let page = page.replace("HASH", name).replace("near2", "k2");
        let page = page.replace(
            "<iframe name=near>",
            "<iframe name=near></iframe><iframe name=k2>",
        );
        let pages = [
            ("/page", "", page.as_str()),
            ("/own", "", own.as_str()),
            ("/inner", "", inner.as_str()),
            ("/get", "", get.as_str()),
        ];
        let server = Server::new(&pages);
        let mut tab = open(&server, "/page");
        for (name, line) in [
            ("near", "echo POST 127.0.0.1 /echo-near a=1 from 127.0.0.1"),
            ("far", "echo GET b.localhost /echo-far?a=1 from b.localhost"),
        ] {
            until(&mut tab, &server, line);
            server.one(&format!("/echo-{name}"));
        }
        let line = match name {
            "get" => "echo GET c.localhost /echo-get?a=1 from c.localhost".to_owned(),
            _ => format!("echo POST c.localhost /echo-{name} a=1 from c.localhost"),
        };
        until(&mut tab, &server, &line);
        let h = server.one(&format!("/echo-{name}"));
        assert_eq!(h.header("sec-fetch-dest"), "iframe");
        assert_eq!(h.header("sec-fetch-site"), "cross-site");
        assert!(tab.title.contains("echo POST 127"), "the page stays");
    }
    // The frame of another site may navigate the page once the user used
    // it (or its sandbox says so); a new tab takes a click too.
    let page = |sandbox: &str, name: &str| {
        format!("NOTES<iframe {sandbox} src='http://b.localhost:PORT/{name}'></iframe>")
    };
    let free = page(
        "sandbox='allow-scripts allow-forms allow-same-origin allow-top-navigation'",
        "parent",
    );
    let pages = [
        ("/page", "", free.as_str()),
        ("/parent", "", parent.as_str()),
    ];
    let server = Server::new(&pages);
    let mut tab = open(&server, "/page");
    until(&mut tab, &server, "echo");
    let h = server.one("/echo-parent");
    assert_eq!(h.line(), "POST c.localhost /echo-parent a=1");
    assert_eq!(h.header("sec-fetch-dest"), "document");
    assert_eq!(
        h.header("origin"),
        format!("http://b.localhost:{}", server.port)
    );
    assert!(tab.url.ends_with("/echo-parent"), "{}", tab.url);
    let shut = page("", "parent");
    let pages = [
        ("/page", "", shut.as_str()),
        ("/parent", "", parent.as_str()),
        ("/blank", "", blank.as_str()),
    ];
    let server = Server::new(&pages);
    let mut tab = open(&server, "/page");
    wait(&mut tab);
    assert_eq!(server.lines("/echo").len(), 0, "without the user");
}

/// `target=_blank` posts in the new tab, not in this one.
#[test]
fn a_form_posts_to_a_new_tab() {
    let server = Server::new(&[(
        "/page",
        "",
        "NOTES<body style='margin:0'><form method=post action='http://b.localhost:PORT/echo' target=_blank>
         <input type=hidden name=a value=1><button style='width:200px;height:100px'>Go</button></form>",
    )]);
    let mut tab = open(&server, "/page");
    pump(&mut tab, Duration::from_secs(20), &mut Vec::new(), |t| {
        !t.loading && t.main_frame.is_some()
    });
    wait(&mut tab);
    let button = rustomium_renderer::MouseButton::Primary;
    let mods = rustomium_renderer::ClickModifiers::default();
    tab.mouse_button(true, 50.0, 50.0, button, mods);
    tab.mouse_button(false, 50.0, 50.0, button, mods);
    tab.click(50.0, 50.0, button, mods);
    let mut opened = Vec::new();
    pump(&mut tab, Duration::from_secs(2), &mut opened, |_| false);
    assert_eq!(opened.len(), 1, "one tab opens");
    assert!(server.lines("/echo").is_empty(), "this tab stays");
    let (url, request) = opened.remove(0);
    let mut new = self::tab();
    new.navigate_as(&url, NavAction::Push, 0.0, request);
    until(&mut new, &server, "echo");
    let h = server.one("/echo");
    assert_eq!(h.line(), "POST b.localhost /echo a=1");
    assert_eq!(h.header("origin"), server.url(""));
    assert_eq!(h.header("sec-fetch-user"), "?1");
}

/// The three encodings, the button's say in it, the `submit` and
/// `formdata` events, and a file for a frame of another site.
#[test]
fn a_frame_gets_what_the_form_and_its_button_say() {
    let server = Server::new(&[(
        "/page",
        "",
        "NOTES<iframe name=one></iframe><iframe name=two></iframe><iframe name=three></iframe>
         <form id=a method=get action=/wrong target=one accept-charset=windows-1252><input name=t value='&eacute; b'>
         <button name=go value=1 formmethod=post formaction='http://b.localhost:PORT/echo-a'></button></form>
         <form id=b method=post enctype=multipart/form-data action='http://b.localhost:PORT/echo-b' target=two></form>
         <form id=c method=post action=/echo-c target=one><input name=x value=y>
         <button formenctype=text/plain formtarget=three></button></form>
         <form id=d method=post action=/echo-d target=one></form>
         <script>
         const by = (id) => document.getElementById(id);
         by('b').addEventListener('formdata', (e) => e.formData.append('doc', new File(['in\\u0020the file'], 'n.txt', { type: 'text/plain' })));
         by('d').addEventListener('submit', (e) => { e.preventDefault(); note('held ' + (e.submitter === null)); });
         onload = () => setTimeout(() => {
           by('a').querySelector('button').click(); by('b').submit();
           by('c').requestSubmit(by('c').querySelector('button')); by('d').requestSubmit();
         });</script>",
    )]);
    let mut tab = open(&server, "/page");
    for path in ["/echo-a", "/echo-b", "/echo-c", "held true"] {
        until(&mut tab, &server, path);
    }
    wait(&mut tab);
    assert_eq!(
        server.one("/echo-a").line(),
        "POST b.localhost /echo-a t=%E9+b&go=1"
    );
    let b = server.one("/echo-b");
    let kind = b.header("content-type").to_owned();
    let boundary = kind
        .strip_prefix("multipart/form-data; boundary=")
        .expect("multipart");
    assert_eq!(
        b.body,
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"doc\"; filename=\"n.txt\"\r\nContent-Type: text/plain\r\n\r\nin the file\r\n--{boundary}--\r\n"
        )
    );
    let c = server.one("/echo-c");
    assert_eq!(c.header("content-type"), "text/plain");
    assert_eq!(c.body, "x=y\r\n");
    assert_eq!(c.header("sec-fetch-site"), "same-origin");
    assert!(server.lines("/echo-d").is_empty() && server.lines("/wrong").is_empty());
}

/// A submission is planned: only the last one before its task counts, and
/// anything else that navigates the frame, or removes it, calls it off.
#[test]
fn later_navigations_replace_a_planned_one() {
    let server = Server::new(&[(
        "/page",
        "",
        "NOTES<iframe name=one></iframe><iframe name=two></iframe><iframe name=three></iframe><iframe name=four></iframe>
         <form id=a method=post target=one><input name=n></form><form id=b method=post target=one action=/echo-b></form>
         <script>
         const by = (id) => document.getElementById(id); const f = by('a');
         const go = (n, target) => { f.elements.n.value = n; f.action = '/echo-' + n; f.target = target; f.submit(); };
         onload = () => setTimeout(() => {
           go('first', 'one'); go('second', 'one');
           setTimeout(() => {
             go('third', 'two'); document.querySelector('[name=two]').src = '/echo-src';
             setTimeout(() => {
               go('fourth', 'three'); document.querySelector('[name=three]').remove();
               setTimeout(() => { go('fifth', 'four'); by('b').target = 'four'; by('b').submit(); }, 200);
             }, 200);
           }, 200);
         });</script>",
    )]);
    let mut tab = open(&server, "/page");
    until(&mut tab, &server, "/echo-b");
    wait(&mut tab);
    let lines = server.lines("/echo");
    assert_eq!(
        lines,
        [
            "POST 127.0.0.1 /echo-second n=second",
            "GET 127.0.0.1 /echo-src",
            "POST 127.0.0.1 /echo-b",
        ]
    );
}

/// `sandbox`: no forms without `allow-forms`; with it their origin is
/// opaque; the windows around stay out of reach.
#[test]
fn a_sandbox_holds_forms_back() {
    let form = |name: &str, target: &str| {
        format!(
            "<!doctype html><form method=post action='http://b.localhost:PORT/echo-{name}' target={target}></form><script>document.forms[0].submit();</script>"
        )
    };
    let (none, forms, top, sibling, inner) = (
        form("none", "_self"),
        form("forms", "_self"),
        form("top", "_top"),
        form("sibling", "sibling"),
        form("inner", "_self"),
    );
    let server = Server::new(&[
        (
            "/page",
            "",
            "NOTES<iframe name=sibling></iframe>
             <iframe sandbox='allow-scripts' src=/none></iframe>
             <iframe sandbox='allow-scripts' src='http://c.localhost:PORT/none'></iframe>
             <iframe sandbox='allow-scripts allow-forms' src=/forms></iframe>
             <iframe sandbox='allow-scripts allow-forms' src=/top></iframe>
             <iframe sandbox='allow-scripts allow-forms' src='http://c.localhost:PORT/top'></iframe>
             <iframe sandbox='allow-scripts allow-forms' src=/sibling></iframe>
             <iframe sandbox='allow-scripts allow-same-origin' src=/outer></iframe>",
        ),
        ("/none", "", &none),
        ("/forms", "", &forms),
        ("/top", "", &top),
        ("/sibling", "", &sibling),
        ("/outer", "", "<iframe src=/inner></iframe>"),
        ("/inner", "", &inner),
    ]);
    let mut tab = open(&server, "/page");
    until(&mut tab, &server, "/echo-forms");
    wait(&mut tab);
    let h = server.one("/echo");
    assert_eq!(h.line(), "POST b.localhost /echo-forms");
    assert_eq!(h.header("origin"), "null");
    assert_eq!(h.header("referer"), "-");
    assert!(tab.url.ends_with("/page"));
}

/// `form-action` holds for the form and its redirects, `frame-src` for the
/// frame it goes to, and the answer says who may show it.
#[test]
fn policies_hold_for_posted_forms() {
    let page = "NOTES<iframe name=f></iframe><form method=post target=f><input name=a value=1></form>
         <script>document.addEventListener('securitypolicyviolation', (e) => note('no ' + e.effectiveDirective));
         const action = decodeURIComponent(location.search.slice(1));
         onload = () => setTimeout(() => { document.forms[0].action = action; document.forms[0].submit(); });</script>";
    let deny = ECHO.replace("LINE", "'denied'");
    let server = Server::new(&[
        (
            "/action",
            "Content-Security-Policy: form-action 'self'\r\n",
            page,
        ),
        (
            "/frames",
            "Content-Security-Policy: frame-src 'self'\r\n",
            page,
        ),
        ("/any", "", page),
        ("/xfo", "X-Frame-Options: DENY\r\n", &deny),
        (
            "/ancestors",
            "Content-Security-Policy: frame-ancestors 'none'\r\n",
            &deny,
        ),
    ]);
    let other = format!("http://b.localhost:{}", server.port);
    let here = server.url("");
    for (page, action, says, heard) in [
        ("/action", format!("{other}/echo"), "no form-action", 0),
        (
            "/action",
            format!("{here}/redirect/307/b.localhost/echo"),
            "no form-action",
            0,
        ),
        (
            "/action",
            format!("{here}/redirect/302/b.localhost/echo"),
            "no form-action",
            0,
        ),
        ("/action", format!("{here}/echo"), "echo POST", 1),
        (
            "/action",
            "javascript:note('ran')".into(),
            "no form-action",
            0,
        ),
        ("/frames", format!("{other}/echo"), "no frame-src", 0),
        (
            "/frames",
            format!("{here}/redirect/307/b.localhost/echo"),
            "no frame-src",
            0,
        ),
        ("/frames", format!("{here}/echo"), "echo POST", 1),
    ] {
        server.log.lock().unwrap().clear();
        let mut tab = open(&server, &format!("{page}?{action}"));
        until(&mut tab, &server, says);
        wait(&mut tab);
        let lines = server.lines("/echo");
        let lines: Vec<_> = lines
            .iter()
            .filter(|l| !l.contains("?") && !l.contains("/redirect/"))
            .collect();
        assert_eq!(lines.len(), heard, "{page} {action}: {lines:?}");
    }
    for (host, answer) in [
        (&here, "/xfo"),
        (&other, "/xfo"),
        (&here, "/ancestors"),
        (&other, "/ancestors"),
    ] {
        server.log.lock().unwrap().clear();
        let mut tab = open(&server, &format!("/any?{host}{answer}"));
        let asked = |_: &Tab| server.heard().iter().any(|h| h.path == answer);
        assert!(pump(
            &mut tab,
            Duration::from_secs(20),
            &mut Vec::new(),
            asked
        ));
        wait(&mut tab);
        assert!(!tab.title.contains("denied"), "{host}{answer}");
    }
}

/// Nothing sends a body again: not reloading the answer, nor Back and
/// Forward, nor reloading the page around the frame.
#[test]
fn a_body_is_sent_once() {
    let server = Server::new(&[
        (
            "/page",
            "",
            "NOTES<iframe name=f src=/start></iframe><form method=post action='http://b.localhost:PORT/echo-frame' target=f><input name=a value=1></form>
             <script>onload = () => { if (!performance.getEntriesByType('navigation').some((n) => n.type === 'reload')) setTimeout(() => document.forms[0].submit()); };</script>",
        ),
        ("/start", "", "<script>parent.postMessage('start', '*')</script>"),
        (
            "/tab",
            "",
            "<!doctype html><title>form</title><form method=post action='/echo-tab'><input name=a value=1></form>
             <script>if (!location.hash) onload = () => setTimeout(() => { history.replaceState(0, '', '#sent'); document.forms[0].submit(); });</script>",
        ),
        ("/after", "", "<!doctype html><title>after</title>"),
    ]);
    let posts = |path: &str| {
        let lines = server.lines(path);
        lines.iter().filter(|l| l.starts_with("POST")).count()
    };
    let mut tab = open(&server, "/page");
    until(&mut tab, &server, "/echo-frame");
    tab.title.clear();
    tab.reload(0.0);
    until(&mut tab, &server, "start");
    wait(&mut tab);
    assert_eq!(posts("/echo-frame"), 1);

    let mut tab = open(&server, "/tab");
    until(&mut tab, &server, "echo");
    assert_eq!(posts("/echo-tab"), 1);
    tab.reload(0.0);
    wait(&mut tab);
    until(&mut tab, &server, "echo");
    assert_eq!(server.lines("/echo-tab").len(), 2, "loaded again, with GET");
    tab.navigate(&server.url("/after"), NavAction::Push, 0.0);
    until(&mut tab, &server, "after");
    tab.back(0.0);
    until(&mut tab, &server, "echo");
    tab.back(0.0);
    until(&mut tab, &server, "form");
    tab.forward(0.0);
    until(&mut tab, &server, "echo");
    wait(&mut tab);
    assert_eq!(posts("/echo-tab"), 1);
}

/// `SameSite`: the site's own forms bring all its cookies along, those of
/// other sites none for a frame, and for the tab only what does not say
/// (for the first two minutes).
#[test]
fn cookies_go_by_who_submits() {
    let form = |target: &str| {
        format!(
            "NOTES<iframe name=f></iframe><form method=post action='http://127.0.0.1:PORT/echo' target={target}></form>
             <script>onload = () => setTimeout(() => document.forms[0].submit());</script>"
        )
    };
    let (frame, top) = (form("f"), form("_self"));
    let server = Server::new(&[("/frame", "", &frame), ("/top", "", &top)]);
    for (host, page, cookies) in [
        ("127.0.0.1", "/frame", "lax=1; plain=1; strict=1"),
        ("127.0.0.1", "/top", "lax=1; plain=1; strict=1"),
        ("b.localhost", "/frame", "-"),
        ("b.localhost", "/top", "plain=1"),
    ] {
        server.log.lock().unwrap().clear();
        let mut tab = open(&server, "/cookies");
        until(&mut tab, &server, "cookies");
        let url = format!("http://{host}:{}{page}", server.port);
        tab.navigate(&url, NavAction::Push, 0.0);
        until(&mut tab, &server, "echo");
        let h = server.one("/echo");
        let mut sent: Vec<&str> = h.header("cookie").split("; ").collect();
        sent.sort_unstable();
        assert_eq!(sent.join("; "), cookies, "{host}{page}");
    }
}

/// The old ways to submit with a link: its handler submits the form, and
/// the link itself goes to a fragment or a script. One form may go to many
/// frames.
#[test]
fn links_that_submit_forms_go_nowhere_themselves() {
    for href in [
        "#",
        "javascript:void(0)",
        "javascript:document.forms[0].submit()",
    ] {
        for target in ["f", "_self"] {
            let page = format!(
                "NOTES<iframe name=f></iframe><form method=post action=/echo target={target}><input name=a value=1></form>
                 <a href='{href}' onclick=\"if (!href.includes('submit')) document.forms[0].submit()\">Go</a>
                 <script>onload = () => setTimeout(() => document.querySelector('a').click());</script>"
            );
            let server = Server::new(&[("/page", "", &page)]);
            let mut tab = open(&server, "/page");
            until(&mut tab, &server, "echo");
            assert_eq!(server.one("/echo").line(), "POST 127.0.0.1 /echo a=1");
        }
    }
    let server = Server::new(&[(
        "/page",
        "",
        "NOTES<iframe name=one></iframe><iframe name=two></iframe><form method=post action=/echo></form>
         <script>const f = document.forms[0];
         onload = () => setTimeout(() => { for (const t of ['one', 'two']) { f.action = '/echo-' + t; f.target = t; f.submit(); } });</script>",
    )]);
    let mut tab = open(&server, "/page");
    until(&mut tab, &server, "/echo-one");
    until(&mut tab, &server, "/echo-two");
}

/// A handler of the button that submits the form itself, to another frame:
/// what the button does then replaces it.
#[test]
fn a_button_submits_once() {
    let server = Server::new(&[(
        "/page",
        "",
        "NOTES<iframe name=one></iframe><iframe name=two></iframe>
         <form method=post action=/echo-one target=one><input name=a value=1><button>Go</button></form>
         <script>const f = document.forms[0], b = document.querySelector('button');
         b.onclick = () => { f.submit(); f.action = '/echo-two'; f.target = 'two'; };
         onload = () => setTimeout(() => b.click());</script>",
    )]);
    let mut tab = open(&server, "/page");
    until(&mut tab, &server, "/echo-two");
    assert_eq!(
        server.one("/echo-two").line(),
        "POST 127.0.0.1 /echo-two a=1"
    );
    assert!(server.lines("/echo-one").is_empty());
}
