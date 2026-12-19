//! The storage service end to end: site-lock enforcement on renderer
//! connections, and crash safety when a writing process is killed.

use std::sync::mpsc;
use std::time::Duration;

use rustomium_net::SiteLock;
use rustomium_storage::protocol::{Area, Call, Reply, StorageOp};
use rustomium_storage::{Config, LocalBackend, StorageBackend, StorageHandle};

fn set(origin: &str, key: &str, value: &str) -> Call {
    Call::Storage {
        origin: origin.into(),
        area: Area::Local,
        op: StorageOp::Set(key.into(), value.into()),
        url: format!("{origin}/"),
        source: 1,
    }
}

#[test]
fn renderer_breaking_its_site_lock_is_cut_off() {
    let handle = StorageHandle::launch_in_process(Config::new(None)).expect("service");
    let (id, client) = handle
        .connect(SiteLock::Site("https://example.com".into()), 7)
        .expect("connect");
    let (tx, rx) = mpsc::channel();
    handle.watch_connection(
        id,
        Box::new(move |violation| {
            let _ = tx.send(violation);
        }),
    );
    // Its own site works.
    assert_eq!(
        client.call(set("https://www.example.com", "k", "v")),
        Reply::Ok
    );
    // A cross-site iframe's storage (iframes run in their parent's
    // renderer): served from a partition of example.com, no violation.
    assert_eq!(client.call(set("https://bank.test", "k", "v")), Reply::Ok);
    // A browser-only call: refused, and the connection is closed with a
    // violation (the browser then terminates the renderer).
    let reply = client.call(Call::Usage);
    assert!(matches!(reply, Reply::Error(..)), "{reply:?}");
    let violation = rx.recv_timeout(Duration::from_secs(10)).expect("closed");
    assert!(violation.is_some_and(|v| v.contains("Usage")));
    // Nothing more is served on that connection.
    assert!(matches!(
        client.call(set("https://example.com", "a", "b")),
        Reply::Error(..)
    ));
    handle.shutdown();
}

/// Child half of `killed_writer_leaves_a_consistent_database`.
#[test]
#[ignore = "run by killed_writer_leaves_a_consistent_database"]
fn crash_writer_child() {
    let Some(dir) = std::env::var_os("RUSTOMIUM_CRASH_DIR") else {
        return;
    };
    let backend = LocalBackend::new(Config::new(Some(dir.into())));
    let big = "x".repeat(2000);
    for i in 0u64.. {
        let reply = backend.call(set(
            "https://example.com",
            &format!("k{}", i % 500),
            &format!("{i}{big}"),
        ));
        assert_eq!(reply, Reply::Ok);
        let reply = backend.call(set("https://example.com", "counter", &i.to_string()));
        assert_eq!(reply, Reply::Ok);
    }
}

#[test]
fn killed_writer_leaves_a_consistent_database() {
    let dir = std::env::temp_dir().join(format!("rustomium-crash-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let exe = std::env::current_exe().expect("exe");
    let mut child = std::process::Command::new(exe)
        .args(["crash_writer_child", "--exact", "--ignored", "--nocapture"])
        .env("RUSTOMIUM_CRASH_DIR", &dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn writer");
    // Let it write for a while, then kill it mid-write.
    std::thread::sleep(Duration::from_millis(1500));
    child.kill().expect("kill");
    let _ = child.wait();
    // The database opens, is intact, and holds a committed counter.
    let backend = LocalBackend::new(Config::new(Some(dir.clone())));
    let reply = backend.call(Call::Storage {
        origin: "https://example.com".into(),
        area: Area::Local,
        op: StorageOp::Get("counter".into()),
        url: String::new(),
        source: 0,
    });
    let Reply::Value(Some(counter)) = reply else {
        panic!("no committed data after the crash: {reply:?}");
    };
    assert!(counter.parse::<u64>().is_ok(), "{counter}");
    let length = backend.call(Call::Storage {
        origin: "https://example.com".into(),
        area: Area::Local,
        op: StorageOp::Length,
        url: String::new(),
        source: 0,
    });
    assert!(matches!(length, Reply::Count(n) if n >= 2), "{length:?}");
    drop(backend);
    let site = std::fs::read_dir(&dir)
        .expect("dir")
        .flatten()
        .find(|e| e.path().is_dir())
        .expect("origin dir")
        .path()
        .join("site.sqlite");
    let conn = rustomium_storage::db::rusqlite::Connection::open(site).expect("open");
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .expect("integrity");
    assert_eq!(check, "ok");
    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

fn watched(
    handle: &StorageHandle,
    site: &str,
) -> (
    rustomium_storage::StorageClient,
    mpsc::Receiver<Option<String>>,
) {
    let (id, client) = handle
        .connect(SiteLock::Site(site.into()), 9)
        .expect("connect");
    let (tx, rx) = mpsc::channel();
    handle.watch_connection(
        id,
        Box::new(move |violation| {
            let _ = tx.send(violation);
        }),
    );
    (client, rx)
}

/// The file system: renderers name entries, the service decides. Grants
/// come from the browser only and serve only their origin; a renderer that
/// sends what its own checks reject (a `..` name) or asks for a grant is
/// cut off.
#[test]
fn file_system_grants_are_the_browsers_and_paths_are_checked() {
    use rustomium_storage::protocol::{FsKind, FsOp, FsRoot};
    let dir = std::env::temp_dir().join(format!("rustomium-storage-fs-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let picked = dir.join("picked");
    std::fs::create_dir_all(&picked).unwrap();
    std::fs::write(picked.join("a.txt"), b"a").unwrap();
    let handle =
        StorageHandle::launch_in_process(Config::new(Some(dir.join("profile")))).expect("service");
    let list = |root| FsOp::List { root, path: vec![] };
    // The browser grants the picked directory to a.test.
    let Reply::Count(grant) = handle.call(Call::FsGrant {
        origin: "https://a.test".into(),
        path: picked.to_string_lossy().into_owned(),
        directory: true,
        write: false,
    }) else {
        panic!("no grant");
    };
    let (a, a_rx) = watched(&handle, "https://a.test");
    assert_eq!(
        a.call(Call::Fs {
            origin: "https://a.test".into(),
            op: list(FsRoot::Picked(grant)),
        }),
        Reply::FsEntries(vec![("a.txt".into(), FsKind::File)])
    );
    // Writing needs the write permission.
    assert!(matches!(
        a.call(Call::Fs {
            origin: "https://a.test".into(),
            op: FsOp::Child {
                root: FsRoot::Picked(grant),
                path: vec![],
                name: "b.txt".into(),
                kind: FsKind::File,
                create: true,
            },
        }),
        Reply::Error(n, _) if n == "NotAllowedError"
    ));
    // Another site's renderer cannot use the grant (no violation: a handle
    // may have been posted to it).
    let (b, b_rx) = watched(&handle, "https://b.test");
    assert!(matches!(
        b.call(Call::Fs {
            origin: "https://b.test".into(),
            op: list(FsRoot::Picked(grant)),
        }),
        Reply::Error(n, _) if n == "NotAllowedError"
    ));
    // But it cannot grant itself anything.
    let reply = b.call(Call::FsGrant {
        origin: "https://b.test".into(),
        path: picked.to_string_lossy().into_owned(),
        directory: true,
        write: true,
    });
    assert!(matches!(reply, Reply::Error(..)), "{reply:?}");
    let violation = b_rx.recv_timeout(Duration::from_secs(10)).expect("closed");
    assert!(violation.is_some_and(|v| v.contains("FsGrant")));
    // A path out of the tree is a violation too.
    let reply = a.call(Call::Fs {
        origin: "https://a.test".into(),
        op: FsOp::Resolve {
            root: FsRoot::Picked(grant),
            path: vec!["..".into()],
            kind: FsKind::Directory,
        },
    });
    assert!(matches!(reply, Reply::Error(..)), "{reply:?}");
    let violation = a_rx.recv_timeout(Duration::from_secs(10)).expect("closed");
    assert!(violation.is_some());
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
