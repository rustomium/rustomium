//! The process model (SEC-001/002, D-09): by default the network service
//! and every renderer run in their own sandboxed OS processes, started by
//! re-executing this binary with `--process-type=<kind>`;
//! `--single-process` runs them on threads instead (debugging, tests), and
//! `--no-sandbox` keeps the processes but drops the OS sandbox.
//!
//! Each renderer serves one site ([`SiteLock`]): a navigation to another
//! site gets a new renderer (see `tab.rs`), and the renderer's network
//! connection is bound to its site, so the network service never trusts
//! the origin a renderer claims.

use std::process::ExitCode;
use std::sync::{Mutex, OnceLock, PoisonError};

use rustomium_ipc::{LaunchError, ProcessKind, ThreadLauncher};
use rustomium_net::{NetClient, NetConfig, SiteLock, network_service_main};
use rustomium_renderer::{RendererHandle, RendererOptions, Waker, renderer_main};
use rustomium_sandbox::OsProcessLauncher;

/// How child "processes" run.
#[derive(Debug, Clone)]
pub(crate) enum Model {
    /// Threads of the browser process (`--single-process`).
    SingleProcess,
    /// OS processes, sandboxed unless `--no-sandbox`.
    MultiProcess(OsProcessLauncher),
}

static MODEL: OnceLock<Model> = OnceLock::new();

/// Stack of a child process's main thread.
const CHILD_STACK_SIZE: usize = 8 * 1024 * 1024;

/// Chooses the process model (once, at startup).
pub(crate) fn init(single_process: bool, sandbox: bool) {
    let model = if single_process {
        Model::SingleProcess
    } else {
        match OsProcessLauncher::current_exe() {
            Ok(l) => Model::MultiProcess(l.sandboxed(sandbox)),
            Err(e) => {
                eprintln!(
                    "rustomium: cannot find the browser executable ({e}); single-process mode"
                );
                Model::SingleProcess
            }
        }
    };
    let _ = MODEL.set(model);
}

fn model() -> &'static Model {
    // Unit tests never call `init`: threads.
    MODEL.get_or_init(|| Model::SingleProcess)
}

/// Starts the network service.
pub(crate) fn launch_network(config: NetConfig) -> Result<NetClient, LaunchError> {
    match model() {
        Model::SingleProcess => NetClient::launch(&ThreadLauncher::default(), config),
        Model::MultiProcess(launcher) => NetClient::launch(launcher, config),
    }
}

/// The network service to use instead of `current`: `current` while it
/// is alive, else the service that replaced it, restarted if needed (a
/// crashed network process is restarted on next use, QA-001). Returns
/// `None` if `current` is alive (nothing to change).
pub(crate) fn replace_dead_network(current: &NetClient) -> Option<NetClient> {
    static LATEST: Mutex<Option<NetClient>> = Mutex::new(None);
    if current.is_alive() {
        return None;
    }
    let mut latest = LATEST.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(n) = latest.as_ref().filter(|n| n.is_alive()) {
        return Some(n.clone());
    }
    eprintln!("rustomium: the network service exited; restarting it");
    match launch_network(NetConfig::default()) {
        Ok(n) => {
            *latest = Some(n.clone());
            Some(n)
        }
        Err(e) => {
            eprintln!("rustomium: cannot restart the network service: {e}");
            None
        }
    }
}

/// Starts a renderer for documents of `lock`'s site.
pub(crate) fn spawn_renderer(
    net: &NetClient,
    lock: SiteLock,
    options: RendererOptions,
    waker: Option<Waker>,
) -> Result<RendererHandle, LaunchError> {
    match model() {
        Model::SingleProcess => rustomium_renderer::spawn_site_renderer(
            &ThreadLauncher::default(),
            net,
            lock,
            options,
            waker,
        ),
        Model::MultiProcess(launcher) => {
            rustomium_renderer::spawn_site_renderer(launcher, net, lock, options, waker)
        }
    }
}

/// If this process was started as a child (`--process-type=...`), runs it
/// and returns its exit code. Must run before anything else in `main`: the
/// sandbox is entered before any thread starts.
pub(crate) fn child_main(args: &[String]) -> Option<ExitCode> {
    let (kind, sandboxed) = rustomium_sandbox::child_process_type(args)?;
    let fail = |what: &str, e: &dyn std::fmt::Display| {
        eprintln!("rustomium {} process: {what}: {e}", kind.switch_value());
        Some(ExitCode::FAILURE)
    };
    let link = match rustomium_ipc::os::child_link() {
        Ok(l) => l,
        Err(e) => return fail("no IPC channel", &e),
    };
    if sandboxed && let Err(e) = rustomium_sandbox::lockdown(kind) {
        return fail("cannot enter the sandbox", &e);
    }
    // The entry functions run on a thread with a large stack, as they do in
    // single-process mode (the main thread of a Windows program has 1 MiB).
    let main = std::thread::Builder::new()
        .name(format!("rustomium-{}", kind.switch_value()))
        .stack_size(CHILD_STACK_SIZE)
        .spawn(move || -> Result<(), String> {
            match kind {
                ProcessKind::Renderer => {
                    renderer_main(link.into_endpoint().map_err(|e| e.to_string())?)
                }
                ProcessKind::Network => {
                    network_service_main(link.into_endpoint().map_err(|e| e.to_string())?)
                }
                other => return Err(format!("unsupported process type {}", other.switch_value())),
            }
            Ok(())
        });
    match main.map(std::thread::JoinHandle::join) {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(e))) => return fail("cannot start", &e),
        // A panic was already reported by the panic hook.
        Ok(Err(_)) => return Some(ExitCode::from(101)),
        Err(e) => return fail("cannot start", &e),
    }
    Some(ExitCode::SUCCESS)
}
