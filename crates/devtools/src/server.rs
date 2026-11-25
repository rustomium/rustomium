//! The remote debugging server: HTTP discovery endpoints and WebSocket
//! connections, on threads of their own. The embedder (the browser's event
//! loop) takes [`ServerEvent`]s with [`Server::take_events`] when the
//! `notify` callback wakes it, and answers with [`Server::send`]; it never
//! blocks on a client (each connection has a writer thread with a queue).
//!
//! Endpoints (as Chrome's, see
//! <https://chromedevtools.github.io/devtools-protocol/#endpoints>):
//! `/json/version`, `/json` and `/json/list`, `/json/protocol`,
//! `PUT /json/new?<url>`, `/json/activate/<id>`, `/json/close/<id>`,
//! `ws://…/devtools/browser/<id>` and `ws://…/devtools/page/<id>`. Every
//! request passes the checks of [`crate::security`].

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};

use crate::http::{self, Request};
use crate::security::{self, AllowedOrigins};
use crate::ws::{self, Assembler, Received};

/// Largest message accepted from a client (Chrome allows 256 MiB; commands
/// are small, but `Runtime.evaluate` may carry a large script).
pub const MAX_CLIENT_MESSAGE: usize = 64 * 1024 * 1024;
/// Most connections served at once.
const MAX_CONNECTIONS: usize = 64;
/// Time allowed to send a request head.
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
/// Time the embedder has to answer an HTTP action.
const ACTION_TIMEOUT: Duration = Duration::from_secs(10);

/// Server settings.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// The address to listen on (loopback only).
    pub address: IpAddr,
    /// The port (0: any free port).
    pub port: u16,
    /// `--remote-allow-origins`.
    pub allowed_origins: AllowedOrigins,
    /// The `Browser` of `/json/version` (`rustOmium/<version>`).
    pub product: String,
    /// The `User-Agent` of `/json/version`.
    pub user_agent: String,
    /// The JSON of `/json/protocol`.
    pub protocol: String,
}

/// A target as the discovery endpoints list it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetListing {
    /// The target id.
    pub id: String,
    /// `page`.
    pub kind: String,
    /// The title.
    pub title: String,
    /// The URL.
    pub url: String,
}

/// What a WebSocket connection was opened for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// The browser target (`/devtools/browser/<id>`).
    Browser,
    /// A page target (`/devtools/page/<id>`).
    Page(String),
}

/// An HTTP endpoint that needs the embedder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpAction {
    /// `PUT /json/new?<url>`: open a tab.
    New(String),
    /// `/json/activate/<id>`: show the tab.
    Activate(String),
    /// `/json/close/<id>`: close the tab.
    Close(String),
}

/// The embedder's answer to an [`HttpAction`]: the new target
/// ([`HttpAction::New`]), `None` for done, or an error (404).
pub type ActionReply = Result<Option<TargetListing>, String>;

/// Something the embedder must handle.
#[derive(Debug)]
pub enum ServerEvent {
    /// A client connected.
    Connected {
        /// The client.
        client: u64,
        /// Its endpoint.
        endpoint: Endpoint,
    },
    /// A text message from a client.
    Message {
        /// The client.
        client: u64,
        /// The message.
        text: String,
    },
    /// A client disconnected.
    Closed {
        /// The client.
        client: u64,
    },
    /// An HTTP endpoint asks for an action; send the answer on `reply`.
    Http {
        /// The action.
        action: HttpAction,
        /// Where the answer goes.
        reply: Sender<ActionReply>,
    },
}

enum Out {
    Text(String),
    Pong(Vec<u8>),
    Close,
}

type Notify = Box<dyn Fn() + Send + Sync>;

struct Inner {
    config: ServerConfig,
    local: SocketAddr,
    browser_id: String,
    events: Mutex<VecDeque<ServerEvent>>,
    notify: Notify,
    targets: Mutex<Vec<TargetListing>>,
    clients: Mutex<HashMap<u64, Sender<Out>>>,
    next_client: AtomicU64,
    stop: AtomicBool,
    connections: AtomicUsize,
}

/// A running server (stopped when dropped).
pub struct Server {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("local", &self.inner.local)
            .finish_non_exhaustive()
    }
}

impl Server {
    /// Starts listening. `browser_id` names the browser target;
    /// `notify` is called (from server threads) whenever events are queued.
    pub fn start(
        config: ServerConfig,
        browser_id: String,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<Server> {
        if !security::listen_address_allowed(config.address) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "refusing to listen on {}: remote debugging is only offered on loopback addresses",
                    config.address
                ),
            ));
        }
        let listener = TcpListener::bind((config.address, config.port))?;
        let local = listener.local_addr()?;
        let inner = Arc::new(Inner {
            config,
            local,
            browser_id,
            events: Mutex::default(),
            notify: Box::new(notify),
            targets: Mutex::default(),
            clients: Mutex::default(),
            next_client: AtomicU64::new(1),
            stop: AtomicBool::new(false),
            connections: AtomicUsize::new(0),
        });
        let accept = inner.clone();
        std::thread::Builder::new()
            .name("devtools-listener".into())
            .spawn(move || accept_loop(&accept, &listener))?;
        Ok(Server { inner })
    }

    /// The address listened on (with the port chosen for port 0).
    pub fn local_addr(&self) -> SocketAddr {
        self.inner.local
    }

    /// The browser target's WebSocket URL.
    pub fn browser_url(&self) -> String {
        format!(
            "ws://{}/devtools/browser/{}",
            self.inner.local, self.inner.browser_id
        )
    }

    /// Takes the queued events.
    pub fn take_events(&self) -> Vec<ServerEvent> {
        self.inner
            .events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect()
    }

    /// Replaces the targets the discovery endpoints list.
    pub fn set_targets(&self, targets: Vec<TargetListing>) {
        *self
            .inner
            .targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = targets;
    }

    /// Sends a text message to a client (dropped if it is gone).
    pub fn send(&self, client: u64, text: String) {
        if let Some(tx) = self
            .inner
            .clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&client)
        {
            let _ = tx.send(Out::Text(text));
        }
    }

    /// Closes a client's connection.
    pub fn close(&self, client: u64) {
        if let Some(tx) = self
            .inner
            .clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&client)
        {
            let _ = tx.send(Out::Close);
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        // Unblock `accept`.
        let _ = TcpStream::connect_timeout(&self.inner.local, Duration::from_millis(200));
        let clients: Vec<Sender<Out>> = self
            .inner
            .clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
            .map(|(_, tx)| tx)
            .collect();
        for tx in clients {
            let _ = tx.send(Out::Close);
        }
    }
}

impl Inner {
    fn push(&self, event: ServerEvent) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(event);
        (self.notify)();
    }

    fn find_target(&self, id: &str) -> Option<TargetListing> {
        self.targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|t| t.id == id)
            .cloned()
    }
}

fn accept_loop(inner: &Arc<Inner>, listener: &TcpListener) {
    for stream in listener.incoming() {
        if inner.stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = stream else { continue };
        if inner.connections.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
            let mut stream = stream;
            let _ = stream.write_all(&http::response(
                503,
                "Service Unavailable",
                "text/plain",
                b"Too many connections",
            ));
            continue;
        }
        inner.connections.fetch_add(1, Ordering::SeqCst);
        let conn = inner.clone();
        let spawned = std::thread::Builder::new()
            .name("devtools-connection".into())
            .spawn(move || {
                serve(&conn, stream);
                conn.connections.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            inner.connections.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn text_response(stream: &mut TcpStream, status: u16, reason: &str, body: &str) {
    let _ = stream.write_all(&http::response(
        status,
        reason,
        "text/plain; charset=UTF-8",
        body.as_bytes(),
    ));
}

fn json_response(stream: &mut TcpStream, value: &Value) {
    let body = serde_json::to_string_pretty(value).unwrap_or_default();
    let _ = stream.write_all(&http::response(
        200,
        "OK",
        "application/json; charset=UTF-8",
        body.as_bytes(),
    ));
}

/// The listing of one target for `/json/list` (`host` is what the
/// client used to reach us, as Chrome does).
fn target_json(t: &TargetListing, host: &str) -> Value {
    json!({
        "description": "",
        "devtoolsFrontendUrl": format!("/devtools/inspector.html?ws={host}/devtools/page/{}", t.id),
        "id": t.id,
        "title": t.title,
        "type": t.kind,
        "url": t.url,
        "webSocketDebuggerUrl": format!("ws://{host}/devtools/page/{}", t.id),
    })
}

fn serve(inner: &Arc<Inner>, mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(HEAD_TIMEOUT));
    let _ = stream.set_nodelay(true);
    let Ok((head, rest)) = http::read_head(&mut stream) else {
        return;
    };
    let request = match http::parse_request(&head) {
        Ok(r) => r,
        Err(e) => {
            text_response(&mut stream, 400, "Bad Request", &e);
            return;
        }
    };
    if !security::host_allowed(request.header("host")) {
        text_response(
            &mut stream,
            500,
            "Internal Server Error",
            "Host header is specified and is not an IP address or localhost.",
        );
        return;
    }
    let origin = request.header("origin");
    if !inner.config.allowed_origins.allows(origin) {
        let origin = origin.unwrap_or_default();
        eprintln!(
            "rustomium: DevTools: rejected a connection from the {origin} origin \
             (use --remote-allow-origins={origin} to allow it)"
        );
        text_response(
            &mut stream,
            403,
            "Forbidden",
            &format!(
                "Rejected an incoming WebSocket connection from the {origin} origin. \
                 Use the command line flag --remote-allow-origins={origin} to allow \
                 connections from this origin or --remote-allow-origins=* to allow all origins."
            ),
        );
        return;
    }
    let host = request
        .header("host")
        .map_or_else(|| inner.local.to_string(), str::to_owned);
    let path = request.path().trim_end_matches('/').to_owned();
    if request.is_upgrade() {
        upgrade(inner, stream, &request, &path, rest);
        return;
    }
    match path.as_str() {
        "/json/version" => {
            json_response(
                &mut stream,
                &json!({
                    "Browser": inner.config.product,
                    "Protocol-Version": "1.3",
                    "User-Agent": inner.config.user_agent,
                    "V8-Version": "",
                    "WebKit-Version": "",
                    "webSocketDebuggerUrl": format!("ws://{host}/devtools/browser/{}", inner.browser_id),
                }),
            );
        }
        "/json" | "/json/list" => {
            let list: Vec<Value> = inner
                .targets
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .map(|t| target_json(t, &host))
                .collect();
            json_response(&mut stream, &Value::Array(list));
        }
        "/json/protocol" => {
            let _ = stream.write_all(&http::response(
                200,
                "OK",
                "application/json; charset=UTF-8",
                inner.config.protocol.as_bytes(),
            ));
        }
        "/json/new" => {
            if request.method != "PUT" {
                text_response(
                    &mut stream,
                    405,
                    "Method Not Allowed",
                    &format!(
                        "Using unsafe HTTP verb {} to invoke /json/new. This action supports only PUT verb.",
                        request.method
                    ),
                );
                return;
            }
            let url = request
                .query()
                .map(http::percent_decode)
                .filter(|u| !u.is_empty())
                .unwrap_or_else(|| "about:blank".into());
            match action(inner, HttpAction::New(url)) {
                Ok(Some(t)) => json_response(&mut stream, &target_json(&t, &host)),
                Ok(None) | Err(_) => {
                    text_response(
                        &mut stream,
                        500,
                        "Internal Server Error",
                        "Could not create new page",
                    );
                }
            }
        }
        p if p.starts_with("/json/activate/") || p.starts_with("/json/close/") => {
            let (activate, id) = match p.strip_prefix("/json/activate/") {
                Some(id) => (true, id),
                None => (false, p.trim_start_matches("/json/close/")),
            };
            let id = http::percent_decode(id);
            if inner.find_target(&id).is_none() {
                text_response(
                    &mut stream,
                    404,
                    "Not Found",
                    &format!("No such target id: {id}"),
                );
                return;
            }
            let a = if activate {
                HttpAction::Activate(id.clone())
            } else {
                HttpAction::Close(id.clone())
            };
            match action(inner, a) {
                Ok(_) => text_response(
                    &mut stream,
                    200,
                    "OK",
                    if activate {
                        "Target activated"
                    } else {
                        "Target is closing"
                    },
                ),
                Err(_) => {
                    text_response(
                        &mut stream,
                        404,
                        "Not Found",
                        &format!("No such target id: {id}"),
                    );
                }
            }
        }
        _ => text_response(&mut stream, 404, "Not Found", "Unknown command"),
    }
}

/// Asks the embedder and waits for its answer.
fn action(inner: &Arc<Inner>, action: HttpAction) -> ActionReply {
    let (tx, rx) = mpsc::channel();
    inner.push(ServerEvent::Http { action, reply: tx });
    rx.recv_timeout(ACTION_TIMEOUT)
        .unwrap_or_else(|_| Err("the browser did not answer".into()))
}

fn upgrade(
    inner: &Arc<Inner>,
    mut stream: TcpStream,
    request: &Request,
    path: &str,
    rest: Vec<u8>,
) {
    let endpoint = if let Some(id) = path.strip_prefix("/devtools/browser/") {
        (id == inner.browser_id).then_some(Endpoint::Browser)
    } else if let Some(id) = path.strip_prefix("/devtools/page/") {
        inner.find_target(id).map(|t| Endpoint::Page(t.id))
    } else if path == "/devtools/browser" {
        // Puppeteer accepts the browser URL with no id as well.
        Some(Endpoint::Browser)
    } else {
        None
    };
    let Some(endpoint) = endpoint else {
        text_response(&mut stream, 404, "Not Found", "No such target id");
        return;
    };
    let Some(key) = request.header("sec-websocket-key") else {
        text_response(&mut stream, 400, "Bad Request", "Missing Sec-WebSocket-Key");
        return;
    };
    if request.header("sec-websocket-version") != Some("13") {
        text_response(
            &mut stream,
            400,
            "Bad Request",
            "Unsupported WebSocket version",
        );
        return;
    }
    let reply = format!(
        "HTTP/1.1 101 WebSocket Protocol Handshake\r\nUpgrade: WebSocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        ws::accept_key(key)
    );
    if stream.write_all(reply.as_bytes()).is_err() {
        return;
    }
    let _ = stream.set_read_timeout(None);
    let Ok(writer) = stream.try_clone() else {
        return;
    };
    let client = inner.next_client.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = mpsc::channel();
    inner
        .clients
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(client, tx.clone());
    if std::thread::Builder::new()
        .name("devtools-writer".into())
        .spawn(move || write_loop(writer, &rx))
        .is_err()
    {
        inner
            .clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&client);
        return;
    }
    inner.push(ServerEvent::Connected { client, endpoint });
    read_loop(inner, &mut stream, client, &tx, rest);
    inner
        .clients
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&client);
    let _ = tx.send(Out::Close);
    let _ = stream.shutdown(Shutdown::Both);
    inner.push(ServerEvent::Closed { client });
}

fn read_loop(
    inner: &Arc<Inner>,
    stream: &mut TcpStream,
    client: u64,
    tx: &Sender<Out>,
    mut buf: Vec<u8>,
) {
    let mut assembler = Assembler::default();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        loop {
            let parsed = match ws::parse_frame(&buf, MAX_CLIENT_MESSAGE) {
                Ok(p) => p,
                Err(_) => return,
            };
            let Some((frame, used)) = parsed else { break };
            buf.drain(..used);
            // RFC 6455 §5.1: clients must mask their frames.
            if !frame.masked {
                return;
            }
            match assembler.push(frame, MAX_CLIENT_MESSAGE) {
                Ok(Received::Text(text)) => inner.push(ServerEvent::Message { client, text }),
                // CDP is text only; binary messages are decoded leniently.
                Ok(Received::Binary(b)) => inner.push(ServerEvent::Message {
                    client,
                    text: String::from_utf8_lossy(&b).into_owned(),
                }),
                Ok(Received::Ping(p)) => {
                    let _ = tx.send(Out::Pong(p));
                }
                Ok(Received::Partial | Received::Pong) => {}
                Ok(Received::Close) | Err(_) => return,
            }
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

fn write_loop(mut stream: TcpStream, rx: &Receiver<Out>) {
    while let Ok(out) = rx.recv() {
        let ok = match out {
            Out::Text(t) => stream.write_all(&ws::server_text(&t)).is_ok(),
            Out::Pong(p) => stream
                .write_all(&ws::encode_frame(ws::OP_PONG, &p, None))
                .is_ok(),
            Out::Close => {
                let _ = stream.write_all(&ws::encode_frame(ws::OP_CLOSE, &[0x03, 0xe8], None));
                let _ = stream.shutdown(Shutdown::Both);
                return;
            }
        };
        if !ok {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
    }
}
