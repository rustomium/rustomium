//! Process roles and launching (see docs/03-architecture-spec.md §1).
//!
//! Every process boundary goes through a [`ProcessLauncher`].
//! [`ThreadLauncher`] runs each child "process" on its own thread
//! (`--single-process` mode and most tests). The sandboxed out-of-process
//! launcher (`rustomium_sandbox::OsProcessLauncher`) implements the same
//! trait: it re-executes the browser binary with `--process-type=<kind>`,
//! and the child's `main` calls the same entry function with an endpoint
//! over OS pipes (see [`crate::os`]). Its children are wrapped with
//! [`ChildProcess::from_os`].

use std::fmt;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::channel::{Message, Receiver, Sender, Transport, channel};
use crate::os::Transferer;

/// The role of a process in the browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProcessKind {
    /// Trusted: UI, navigation decisions, profile data.
    Browser,
    /// Runs one site's documents and scripts.
    Renderer,
    /// Owns the GPU device, rasterizes and composites.
    Gpu,
    /// HTTP, TLS, cache, cookies, DNS.
    Network,
    /// Per-origin persistent storage.
    Storage,
    /// Decoders and other handlers of untrusted data.
    Utility,
}

impl ProcessKind {
    /// Value of the `--process-type` switch for this kind.
    pub fn switch_value(self) -> &'static str {
        match self {
            ProcessKind::Browser => "browser",
            ProcessKind::Renderer => "renderer",
            ProcessKind::Gpu => "gpu",
            ProcessKind::Network => "network",
            ProcessKind::Storage => "storage",
            ProcessKind::Utility => "utility",
        }
    }

    /// The kind for a `--process-type` value.
    pub fn from_switch_value(value: &str) -> Option<ProcessKind> {
        [
            ProcessKind::Browser,
            ProcessKind::Renderer,
            ProcessKind::Gpu,
            ProcessKind::Network,
            ProcessKind::Storage,
            ProcessKind::Utility,
        ]
        .into_iter()
        .find(|k| k.switch_value() == value)
    }

    /// Whether this kind runs inside the OS sandbox (all except the browser).
    pub fn is_sandboxed(self) -> bool {
        self != ProcessKind::Browser
    }
}

/// One side of a two-way link: sends `Out`, receives `In`.
pub struct Endpoint<Out, In> {
    /// Messages to the other side.
    pub sender: Sender<Out>,
    /// Messages from the other side.
    pub receiver: Receiver<In>,
}

impl<Out, In> fmt::Debug for Endpoint<Out, In> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("sender", &self.sender)
            .field("receiver", &self.receiver)
            .finish()
    }
}

/// Creates a connected pair of endpoints.
pub fn duplex<A: Message, B: Message>(transport: Transport) -> (Endpoint<A, B>, Endpoint<B, A>) {
    let (a_tx, a_rx) = channel::<A>(transport);
    let (b_tx, b_rx) = channel::<B>(transport);
    (
        Endpoint {
            sender: a_tx,
            receiver: b_rx,
        },
        Endpoint {
            sender: b_tx,
            receiver: a_rx,
        },
    )
}

/// Entry point of a child process. Receives `ToChild`, sends `FromChild`.
pub type ChildMain<ToChild, FromChild> = fn(Endpoint<FromChild, ToChild>);

/// Starting a child process failed.
#[derive(Debug)]
pub struct LaunchError(String);

impl LaunchError {
    /// Creates an error with a description.
    pub fn new(reason: impl Into<String>) -> Self {
        Self(reason.into())
    }
}

impl fmt::Display for LaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot launch process: {}", self.0)
    }
}

impl std::error::Error for LaunchError {}

/// How [`ChildExit::Crashed`] reasons start when the child ran out of
/// memory (Windows: its job object reported the process memory limit).
pub const OUT_OF_MEMORY: &str = "out of memory";

/// How a child process ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildExit {
    /// The entry function returned.
    Normal,
    /// The child crashed (panicked, exited with an error or was killed). The browser shows a
    /// "sad tab" for renderers and restarts service processes (QA-001).
    Crashed(String),
}

/// Control over a child OS process (implemented by
/// [`crate::os::OsChild`]).
pub trait ChildControl: Send + Sync + fmt::Debug {
    /// Waits for the child to exit (`None` waits forever); `None` on timeout.
    fn wait_timeout(&self, timeout: Option<Duration>) -> Option<ChildExit>;
    /// Terminates the child (no effect if it already exited).
    fn kill(&self);
    /// The OS process id.
    fn id(&self) -> u32;
}

/// How long [`ChildProcess::join`] waits for an OS child to exit on its own
/// after its endpoint closed before killing it.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

enum ChildHandle {
    Thread(JoinHandle<()>),
    Os(Arc<dyn ChildControl>),
}

/// Terminates a child process from any thread (see [`ChildProcess::killer`]).
#[derive(Clone, Debug)]
pub struct Killer(Option<Arc<dyn ChildControl>>);

impl Killer {
    /// Kills the child. Threads cannot be killed: for in-process children
    /// this does nothing (their endpoint is closed by the caller instead).
    pub fn kill(&self) {
        if let Some(c) = &self.0 {
            c.kill();
        }
    }
}

/// A running child process, as seen from its parent.
pub struct ChildProcess<ToChild, FromChild> {
    kind: ProcessKind,
    /// The parent's endpoint: send to the child, receive from it.
    pub endpoint: Endpoint<ToChild, FromChild>,
    handle: ChildHandle,
    transferer: Transferer,
}

impl<ToChild, FromChild> ChildProcess<ToChild, FromChild> {
    /// Wraps a child OS process started with [`crate::os::spawn`].
    pub fn from_os(
        kind: ProcessKind,
        endpoint: Endpoint<ToChild, FromChild>,
        control: Arc<dyn ChildControl>,
        transferer: Transferer,
    ) -> Self {
        ChildProcess {
            kind,
            endpoint,
            handle: ChildHandle::Os(control),
            transferer,
        }
    }

    /// The child's role.
    pub fn kind(&self) -> ProcessKind {
        self.kind
    }

    /// Whether the child is a separate OS process.
    pub fn is_out_of_process(&self) -> bool {
        matches!(self.handle, ChildHandle::Os(_))
    }

    /// The OS process id (`None` for in-process children).
    pub fn pid(&self) -> Option<u32> {
        match &self.handle {
            ChildHandle::Os(c) => Some(c.id()),
            ChildHandle::Thread(_) => None,
        }
    }

    /// Moves links and shared memory to this child.
    pub fn transferer(&self) -> &Transferer {
        &self.transferer
    }

    /// A handle that can terminate the child from another thread.
    pub fn killer(&self) -> Killer {
        match &self.handle {
            ChildHandle::Os(c) => Killer(Some(c.clone())),
            ChildHandle::Thread(_) => Killer(None),
        }
    }

    /// How the child ended, waiting at most `wait` for it to exit (`None`:
    /// still running, or an in-process child).
    pub fn exit_status(&self, wait: Duration) -> Option<ChildExit> {
        match &self.handle {
            ChildHandle::Os(c) => c.wait_timeout(Some(wait)),
            ChildHandle::Thread(_) => None,
        }
    }

    /// Drops the parent's endpoint and waits for the child to exit. An OS
    /// child that does not exit within [`SHUTDOWN_GRACE`] is killed.
    pub fn join(self) -> ChildExit {
        let ChildProcess {
            endpoint, handle, ..
        } = self;
        drop(endpoint);
        match handle {
            ChildHandle::Thread(h) => match h.join() {
                Ok(()) => ChildExit::Normal,
                Err(payload) => ChildExit::Crashed(
                    payload
                        .downcast_ref::<&str>()
                        .map(|s| (*s).to_owned())
                        .or_else(|| payload.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "panic".into()),
                ),
            },
            ChildHandle::Os(c) => c.wait_timeout(Some(SHUTDOWN_GRACE)).unwrap_or_else(|| {
                c.kill();
                c.wait_timeout(Some(SHUTDOWN_GRACE));
                ChildExit::Crashed("killed: did not exit after shutdown".into())
            }),
        }
    }
}

impl<ToChild, FromChild> fmt::Debug for ChildProcess<ToChild, FromChild> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChildProcess")
            .field("kind", &self.kind)
            .field("pid", &self.pid())
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

/// Starts child processes.
pub trait ProcessLauncher {
    /// Starts a child of `kind` running `main`.
    fn launch<ToChild: Message, FromChild: Message>(
        &self,
        kind: ProcessKind,
        main: ChildMain<ToChild, FromChild>,
    ) -> Result<ChildProcess<ToChild, FromChild>, LaunchError>;
}

/// Runs each child on a thread of the current process (single-process mode).
#[derive(Debug, Clone, Copy, Default)]
pub struct ThreadLauncher {
    /// Transport used for the child's endpoints.
    pub transport: Transport,
}

impl ProcessLauncher for ThreadLauncher {
    fn launch<ToChild: Message, FromChild: Message>(
        &self,
        kind: ProcessKind,
        main: ChildMain<ToChild, FromChild>,
    ) -> Result<ChildProcess<ToChild, FromChild>, LaunchError> {
        let (parent, child) = duplex::<ToChild, FromChild>(self.transport);
        let handle = std::thread::Builder::new()
            .name(format!("rustomium-{}", kind.switch_value()))
            .spawn(move || main(child))
            .map_err(|e| LaunchError::new(e.to_string()))?;
        Ok(ChildProcess {
            kind,
            endpoint: parent,
            handle: ChildHandle::Thread(handle),
            transferer: Transferer::local(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum ToRenderer {
        Ping(u32),
        Crash,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum FromRenderer {
        Pong(u32),
    }

    fn renderer_main(ep: Endpoint<FromRenderer, ToRenderer>) {
        while let Ok(msg) = ep.receiver.recv() {
            match msg {
                ToRenderer::Ping(n) => ep.sender.send(FromRenderer::Pong(n)).unwrap(),
                ToRenderer::Crash => panic!("renderer crashed"),
            }
        }
    }

    #[test]
    fn child_round_trip_and_normal_exit() {
        let launcher = ThreadLauncher {
            transport: Transport::InProcessSerialized,
        };
        let child = launcher
            .launch(ProcessKind::Renderer, renderer_main)
            .unwrap();
        assert_eq!(child.kind(), ProcessKind::Renderer);
        child.endpoint.sender.send(ToRenderer::Ping(42)).unwrap();
        assert_eq!(
            child.endpoint.receiver.recv().unwrap(),
            FromRenderer::Pong(42)
        );
        assert_eq!(child.join(), ChildExit::Normal);
    }

    #[test]
    fn child_crash_is_reported() {
        let child = ThreadLauncher::default()
            .launch(ProcessKind::Renderer, renderer_main)
            .unwrap();
        child.endpoint.sender.send(ToRenderer::Crash).unwrap();
        assert_eq!(child.join(), ChildExit::Crashed("renderer crashed".into()));
    }

    #[test]
    fn only_browser_is_unsandboxed() {
        assert!(!ProcessKind::Browser.is_sandboxed());
        assert!(ProcessKind::Renderer.is_sandboxed());
    }
}
