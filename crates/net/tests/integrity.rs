//! Digests and signatures of responses, checked by the network service
//! against a local HTTP server: `Unencoded-Digest`, `Signature` with
//! `Signature-Input`, and the `Accept-Signature` a request with public keys
//! sends.

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};

use rustomium_ipc::{ThreadLauncher, Transport};
use rustomium_net::{
    CredentialsMode, Destination, FetchRequest, NetClient, NetConfig, RequestMode,
};

/// The test key of RFC 9421, and a response signed with it (from WPT).
const KEY: &str = "JrQLj5P/89iXES9+vFgrIy29clF9CC/oPPsw3c5D0bs=";
const OTHER_KEY: &str = "xDnP380zcL4rJ76rXYjeHlfMyPZEOqpJYjsjEppbuXE=";
const BODY: &str = "window.hello = `world`;";
const DIGEST: &str = "Unencoded-Digest: sha-256=:PZJ+9CdAAIacg7wfUe4t/RkDQJVKM0mCZ2K7qiRhHFc=:\r\n";
const SIGNATURE: &str =
    "A1wOGCGrcfN34uMe2Umt7hJ6Su1MQFUL1QuT5nmk1R8I761eXUt2Zv4D5fOt1h1+4DlHPiA1FVwfJLbwlWnpBw==";

/// A server whose paths choose the response; it records the request heads.
fn server() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut head = String::new();
            let mut lines = BufReader::new(stream.try_clone().unwrap());
            while lines.read_line(&mut head).is_ok_and(|n| n > 2) {}
            let path = head.split(' ').nth(1).unwrap_or("").to_owned();
            log.lock().unwrap().push(head);
            let signed = |signature: &str| {
                format!(
                    "{DIGEST}Signature-Input: \
                     s=(\"unencoded-digest\";sf);keyid=\"{KEY}\";tag=\"sri\"\r\n\
                     Signature: s=:{signature}:\r\n"
                )
            };
            let (headers, body) = match path.as_str() {
                "/digest" => (DIGEST.to_owned(), BODY),
                "/wrong-digest" => (DIGEST.to_owned(), "something else"),
                "/wrong-cached" => (
                    format!("{DIGEST}Cache-Control: max-age=3600\r\n"),
                    "something else",
                ),
                "/signed" => (signed(SIGNATURE), BODY),
                "/forged" => (signed(&SIGNATURE.replace("A1wO", "A1wP")), BODY),
                "/cacheable" => ("Cache-Control: max-age=3600\r\n".to_owned(), BODY),
                _ => (String::new(), BODY),
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nAccess-Control-Allow-Origin: *\r\n\
                 Connection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
                body.len()
            );
        }
    });
    (addr, seen)
}

fn client() -> NetClient {
    NetClient::launch(
        &ThreadLauncher {
            transport: Transport::InProcessSerialized,
        },
        NetConfig {
            use_platform_verifier: false,
            ..NetConfig::default()
        },
    )
    .unwrap()
}

fn get(addr: SocketAddr, path: &str) -> FetchRequest {
    FetchRequest::get(format!("http://{addr}{path}")).with_origin(format!("http://{addr}"))
}

#[test]
fn declared_digests_and_signatures_are_enforced() {
    let (addr, _) = server();
    let c = client();
    for path in ["/digest", "/signed", "/plain"] {
        assert_eq!(c.fetch(get(addr, path)).expect(path).text(), BODY);
    }
    for path in ["/wrong-digest", "/forged"] {
        let error = c.fetch(get(addr, path)).expect_err(path).to_string();
        assert!(error.contains("integrity"), "{error}");
    }
    // An opaque response (to a page elsewhere) is refused all the same.
    let opaque = |path: &str| {
        c.fetch(
            FetchRequest::get(format!("http://{addr}{path}"))
                .with_origin("http://elsewhere.test")
                .with_mode(RequestMode::NoCors)
                .with_destination(Destination::Other),
        )
    };
    assert_eq!(opaque("/signed").expect("opaque").status, 0);
    assert!(opaque("/forged").is_err());
    // Flow control: the held body does not wait for credit.
    let r = c.fetch(get(addr, "/digest").with_credit(4));
    assert_eq!(r.expect("fetches").text(), BODY);
}

#[test]
fn requests_with_keys_need_a_signature() {
    let (addr, seen) = server();
    let c = client();
    let with = |path: &str, metadata: &str| c.fetch(get(addr, path).with_integrity(metadata));
    let key = format!("ed25519-{KEY}");
    let other = format!("ed25519-{OTHER_KEY}");
    assert!(with("/signed", &key).is_ok());
    assert!(with("/signed", &format!("{other} {key}")).is_ok());
    assert!(with("/signed", &other).is_err());
    assert!(with("/plain", &key).is_err());
    assert!(with("/digest", &key).is_err());
    let seen: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .filter_map(|head| {
            let line = head
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("accept-signature:"))?;
            Some(line["accept-signature:".len()..].trim().to_owned())
        })
        .collect();
    assert_eq!(seen.len(), 5);
    let one = |n: u8, key: &str| {
        format!("sig{n}=(\"unencoded-digest\";sf);keyid=\"{key}\";tag=\"ed25519-integrity\"")
    };
    assert_eq!(seen[0], one(0, KEY));
    assert_eq!(seen[1], format!("{}, {}", one(0, OTHER_KEY), one(1, KEY)));
}

#[test]
fn asking_for_a_signature_needs_no_preflight() {
    let (addr, seen) = server();
    let r = client().fetch(
        FetchRequest::get(format!("http://{addr}/signed"))
            .with_origin("http://elsewhere.test")
            .with_mode(RequestMode::Cors)
            .with_credentials(CredentialsMode::Omit)
            .with_integrity(&format!("ed25519-{KEY}")),
    );
    assert_eq!(r.expect("fetches").text(), BODY);
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn what_is_refused_or_withheld_is_not_cached() {
    let (addr, seen) = server();
    let c = client();
    c.enable_http_cache(None, 1 << 20);
    for _ in 0..2 {
        assert!(c.fetch(get(addr, "/wrong-cached")).is_err());
    }
    assert_eq!(seen.lock().unwrap().len(), 2);
    // The body of an opaque response is withheld from the page: a later
    // request that may read it gets it from the server.
    let origin = "http://elsewhere.test";
    let request = |mode| {
        FetchRequest::get(format!("http://{addr}/cacheable"))
            .with_origin(origin)
            .with_mode(mode)
            .with_credentials(CredentialsMode::Omit)
    };
    assert!(
        c.fetch(request(RequestMode::NoCors))
            .unwrap()
            .body
            .is_empty()
    );
    assert_eq!(c.fetch(request(RequestMode::Cors)).unwrap().text(), BODY);
}
