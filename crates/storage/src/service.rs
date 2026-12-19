//! The storage service process: serves the browser's control connection
//! and one site-locked connection per renderer (see [`crate::protocol`]).
//!
//! Today the service runs on a thread of the browser process
//! ([`StorageHandle::launch`](crate::StorageHandle::launch) with a
//! [`ThreadLauncher`](rustomium_ipc::ThreadLauncher)); it only talks through
//! the IPC protocol, so it can move into its own sandboxed process (with
//! write access to the profile only) without changes.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use rustomium_ipc::os::{LinkEnd, Transferer};
use rustomium_ipc::{Endpoint, Receiver, RecvError, Sender, Validate};

use crate::core::{Config, Core, Violation};
use crate::protocol::{ConnectionId, FromStorage, Reply, ToStorage};

/// Client id of the control connection.
const CONTROL: u64 = 0;
static NEXT_CLIENT: AtomicU64 = AtomicU64::new(1);

/// Transferers to renderer processes, registered by the browser for the
/// connections it opens ([`ToStorage::Connect`]'s `broker`).
///
/// The service runs on a thread of the browser process, so the browser's
/// transferer to a renderer can be shared with it directly. If the service
/// moves into a process of its own, the browser must instead give that
/// process the right to duplicate handles into the renderer (a process
/// handle with `PROCESS_DUP_HANDLE` on Windows, the renderer's courier
/// socket on Unix); until then a service in another process gets no
/// broker and access handles go through it, call by call.
static BROKERS: Mutex<Option<std::collections::HashMap<u64, Transferer>>> = Mutex::new(None);
static NEXT_BROKER: AtomicU64 = AtomicU64::new(1);

/// Registers `transferer` for a connection about to be opened; returns the
/// key to put in [`ToStorage::Connect`].
pub fn register_broker(transferer: Transferer) -> u64 {
    let key = NEXT_BROKER.fetch_add(1, Ordering::Relaxed);
    BROKERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(Default::default)
        .insert(key, transferer);
    key
}

fn take_broker(key: u64) -> Option<Transferer> {
    if key == 0 {
        return None;
    }
    BROKERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()
        .and_then(|m| m.remove(&key))
}

type Shared = Arc<Mutex<Core>>;

/// Entry point of the storage service (a [`ChildMain`](rustomium_ipc::ChildMain)
/// for [`ProcessKind::Storage`](rustomium_ipc::ProcessKind::Storage)). The
/// first message must be [`ToStorage::Configure`]. Runs until
/// [`ToStorage::Shutdown`] on the control connection or until the browser
/// disconnects.
pub fn storage_service_main(endpoint: Endpoint<FromStorage, ToStorage>) {
    let Endpoint { sender, receiver } = endpoint;
    let config = match receiver.recv() {
        Ok(ToStorage::Configure { dir, quota }) => Config {
            dir: dir.map(std::path::PathBuf::from),
            quota,
        },
        _ => return,
    };
    let core: Shared = Arc::new(Mutex::new(Core::new(config)));
    let events = sender.clone();
    core.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .add_client(
            CONTROL,
            None,
            0,
            Arc::new(move |e| {
                let _ = events.send(FromStorage::Event(e));
            }),
        );
    loop {
        match receiver.recv() {
            Ok(ToStorage::Connect {
                connection,
                lock,
                top_level,
                session,
                link,
                broker,
            }) => {
                let broker = take_broker(broker);
                let valid = lock.validate().is_ok()
                    && top_level.as_ref().is_none_or(|t| t.validate().is_ok());
                if valid {
                    open_connection(
                        &core,
                        &sender,
                        connection,
                        (lock, top_level),
                        session,
                        (link, broker),
                    );
                }
            }
            Ok(ToStorage::Shutdown) | Err(RecvError::Disconnected) => break,
            Ok(ToStorage::Configure { .. }) => {}
            Ok(msg) => {
                // The browser is trusted, but a bad message is still dropped.
                let _ = handle(&core, CONTROL, &sender, msg);
            }
            Err(_) => {}
        }
    }
}

fn open_connection(
    core: &Shared,
    control: &Sender<FromStorage>,
    connection: ConnectionId,
    (lock, top_level): (rustomium_net::SiteLock, Option<rustomium_net::SiteLock>),
    session: u64,
    (link, broker): (rustomium_ipc::os::TransferToken, Option<Transferer>),
) {
    let report = control.clone();
    let closed = move |violation: Option<String>| {
        let _ = report.send(FromStorage::ConnectionClosed {
            connection,
            violation,
        });
    };
    let Ok(endpoint) =
        LinkEnd::claim(link).and_then(|l| l.into_endpoint::<FromStorage, ToStorage>())
    else {
        closed(Some("cannot adopt the connection".into()));
        return;
    };
    let client = NEXT_CLIENT.fetch_add(1, Ordering::Relaxed);
    let events = endpoint.sender.clone();
    core.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .add_client(
            client,
            Some(lock),
            session,
            Arc::new(move |e| {
                let _ = events.send(FromStorage::Event(e));
            }),
        );
    if let Some(top) = top_level {
        core.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_top_level(client, top);
    }
    if let Some(t) = broker {
        core.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_broker(client, t);
    }
    let core = core.clone();
    let _ = std::thread::Builder::new()
        .name("rustomium-storage-connection".into())
        .spawn(move || {
            let violation = serve(&core, client, &endpoint.sender, &endpoint.receiver);
            core.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove_client(client);
            closed(violation);
        });
}

/// Serves a renderer connection; returns the violation that ended it.
fn serve(
    core: &Shared,
    client: u64,
    sender: &Sender<FromStorage>,
    receiver: &Receiver<ToStorage>,
) -> Option<String> {
    loop {
        match receiver.recv() {
            Ok(ToStorage::Shutdown) | Err(RecvError::Disconnected) => return None,
            Ok(ToStorage::Connect { .. } | ToStorage::Configure { .. }) => {
                return Some("control message on a renderer connection".into());
            }
            Ok(msg) => {
                if let Err(v) = handle(core, client, sender, msg) {
                    return Some(v.0);
                }
            }
            Err(e) => return Some(format!("undecodable message: {e}")),
        }
    }
}

fn handle(
    core: &Shared,
    client: u64,
    sender: &Sender<FromStorage>,
    msg: ToStorage,
) -> Result<(), Violation> {
    if let Err(e) = msg.validate() {
        // Malformed requests from a renderer are violations; the call
        // still gets an answer so a waiting caller is not stuck.
        if let ToStorage::Call { id, .. } = msg {
            let _ = sender.send(FromStorage::Reply {
                id,
                reply: Reply::Error("DataError".into(), e.reason().to_owned()),
            });
        }
        return if client == CONTROL {
            Ok(())
        } else {
            Err(Violation(e.reason().to_owned()))
        };
    }
    let mut core = core.lock().unwrap_or_else(PoisonError::into_inner);
    match msg {
        ToStorage::Call { id, call } => {
            let reply = core.call(client, call);
            drop(core);
            match reply {
                Ok(reply) => {
                    let _ = sender.send(FromStorage::Reply { id, reply });
                    Ok(())
                }
                Err(v) => {
                    let _ = sender.send(FromStorage::Reply {
                        id,
                        reply: Reply::Error("SecurityError".into(), "Access denied.".into()),
                    });
                    Err(v)
                }
            }
        }
        ToStorage::Post(p) => core.post(client, p),
        ToStorage::Connect { .. } | ToStorage::Configure { .. } | ToStorage::Shutdown => Ok(()),
    }
}
