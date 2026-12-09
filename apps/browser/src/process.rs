//! The process model (SEC-001/002, D-09): by default the network service
//! and every renderer run in their own sandboxed OS processes, started by
//! re-executing this binary with `--process-type=<kind>` (media processes,
//! one per renderer that plays media, with `--process-type=media`);
//! `--single-process` runs them on threads instead (debugging, tests), and
//! `--no-sandbox` keeps the processes but drops the OS sandbox.
//!
//! Each renderer serves one site ([`SiteLock`]): a navigation to another
//! site gets a new renderer (see `tab.rs`), and the renderer's network
//! connection is bound to its site, so the network service never trusts
//! the origin a renderer claims.

use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use rustomium_ipc::{ChildProcess, LaunchError, ProcessKind, ProcessLauncher, ThreadLauncher};
use rustomium_media::{FromMedia, ToMedia, media_process_main};
use rustomium_net::{NetClient, NetConfig, SiteLock, network_service_main};
use rustomium_renderer::{RendererHandle, RendererOptions, Waker, renderer_main};
use rustomium_sandbox::{CAPTURE_PROCESS_TYPE, MEDIA_PROCESS_TYPE, OsProcessLauncher};

use crate::partition::Partition;

mod codecs;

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

/// The switch that makes child processes log (forwarded from the browser).
const LOGGING_SWITCH: &str = "--enable-logging";

/// The switch that passes the script time limits to renderer processes:
/// `--script-limits=<hard ms>,<notice ms or 0>`.
const SCRIPT_LIMITS_SWITCH: &str = "--script-limits=";

/// The switch that turns the JavaScript baseline JIT off in renderer
/// processes (forwarded from `--no-jit` or the `javascript_jit`
/// preference).
const NO_JIT_SWITCH: &str = "--no-jit";

/// The switch that tells renderer processes the local time zone
/// (`--time-zone=<IANA name>`): on Windows the OS reports it through
/// WinRT, which a renderer on its lockdown token cannot load (D-31).
const TIME_ZONE_SWITCH: &str = "--time-zone=";

/// The local time zone switch for renderer processes (`None`: unknown, or
/// `TZ` is set, which renderers read themselves).
fn time_zone_switch() -> Option<String> {
    static TZ: OnceLock<Option<String>> = OnceLock::new();
    TZ.get_or_init(|| {
        if std::env::var_os("TZ").is_some() {
            return None;
        }
        let tz = iana_time_zone::get_timezone().ok()?;
        let ok = !tz.is_empty()
            && tz.len() <= 64
            && tz
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/_+-".contains(&b));
        ok.then(|| format!("{TIME_ZONE_SWITCH}{tz}"))
    })
    .clone()
}

/// Set when the baseline JIT is off for renderers (see [`set_jit`]).
static JIT_OFF: AtomicBool = AtomicBool::new(false);

/// Turns the JavaScript baseline JIT of renderers started from now on on
/// or off: renderer threads read it directly, renderer processes get
/// [`NO_JIT_SWITCH`].
pub(crate) fn set_jit(on: bool) {
    JIT_OFF.store(!on, Ordering::Relaxed);
    rustomium_renderer::set_jit_enabled(on);
}

/// The OS media decoders this system has (`rustomium_media::caps`): the
/// switch that hands the browser's probe to a child process, so renderers
/// (for `canPlayType` and friends) and media processes never probe Media
/// Foundation themselves. Waits for the probe [`init`] started when no
/// earlier run's answer was kept (about 100 ms, once).
fn os_codecs_switch() -> String {
    format!(
        "{}{}",
        rustomium_media::caps::SWITCH,
        rustomium_media::caps::os_codecs().to_list()
    )
}

/// The launcher for a renderer process, with the switches that depend on
/// settings made after [`init`] and on the OS codec probe.
fn renderer_launcher(launcher: &OsProcessLauncher) -> OsProcessLauncher {
    let mut l = launcher.clone().arg(os_codecs_switch());
    if let Some(tz) = time_zone_switch() {
        l = l.arg(tz);
    }
    if JIT_OFF.load(Ordering::Relaxed) {
        l.arg(NO_JIT_SWITCH)
    } else {
        l
    }
}

/// Parses [`SCRIPT_LIMITS_SWITCH`]'s value.
fn parse_script_limits(value: &str) -> Option<rustomium_renderer::ScriptLimits> {
    let (hard, slow) = value.split_once(',')?;
    let hard: u64 = hard.parse().ok()?;
    let slow: u64 = slow.parse().ok()?;
    Some(rustomium_renderer::ScriptLimits {
        hard: std::time::Duration::from_millis(hard.max(1)),
        slow_notice: (slow > 0).then(|| std::time::Duration::from_millis(slow)),
    })
}

/// Chooses the process model (once, at startup). With `logging`, children
/// report what they set up (such as the sandbox layers in force) on stderr.
///
/// `limits` are the renderers' script time limits, forwarded to renderer
/// processes with [`SCRIPT_LIMITS_SWITCH`].
pub(crate) fn init(
    single_process: bool,
    sandbox: bool,
    logging: bool,
    limits: rustomium_renderer::ScriptLimits,
) {
    let model = if single_process {
        Model::SingleProcess
    } else {
        match OsProcessLauncher::current_exe() {
            Ok(l) => {
                let l = l.sandboxed(sandbox).arg(format!(
                    "{SCRIPT_LIMITS_SWITCH}{},{}",
                    limits.hard.as_millis(),
                    limits.slow_notice.map_or(0, |d| d.as_millis())
                ));
                Model::MultiProcess(if logging { l.arg(LOGGING_SWITCH) } else { l })
            }
            Err(e) => {
                eprintln!(
                    "rustomium: cannot find the browser executable ({e}); single-process mode"
                );
                Model::SingleProcess
            }
        }
    };
    if matches!(model, Model::MultiProcess(_)) {
        // Renderer processes ask the browser's font service; have its
        // first answers ready.
        rustomium_renderer::fonts::warm_up();
    }
    let _ = MODEL.set(model);
    // The OS media decoders: the answer kept from an earlier run, or a
    // probe in the background now; the first child launch picks the answer
    // up (single-process renderers read it too).
    codecs::init();
}

fn model() -> &'static Model {
    // Unit tests never call `init`: threads.
    MODEL.get_or_init(|| Model::SingleProcess)
}

/// Starts the network service of the profile.
pub(crate) fn launch_network(config: NetConfig) -> Result<NetClient, LaunchError> {
    let net = match model() {
        Model::SingleProcess => NetClient::launch(&ThreadLauncher::default(), config),
        Model::MultiProcess(launcher) => NetClient::launch(launcher, config),
    }?;
    // The profile's stored cookies (none for private profiles).
    crate::profile::attach_network(&net);
    Ok(net)
}

/// Starts a network service for `partition`: the profile's (stored
/// cookies, disk cache), or one for private windows that keeps everything
/// in its own memory (`crate::partition`).
pub(crate) fn launch_network_for(partition: Partition) -> Result<NetClient, LaunchError> {
    if !partition.is_private() {
        return launch_network(NetConfig::default());
    }
    let net = match model() {
        Model::SingleProcess => NetClient::launch(&ThreadLauncher::default(), NetConfig::default()),
        Model::MultiProcess(launcher) => NetClient::launch(launcher, NetConfig::default()),
    }?;
    net.enable_http_cache(None, rustomium_net::http_cache::DEFAULT_MEMORY_CACHE_BYTES);
    Ok(net)
}

/// The services that replaced dead ones, by partition (normal, private).
static LATEST: [Mutex<Option<NetClient>>; 2] = [Mutex::new(None), Mutex::new(None)];

/// The private session ended: its replacement service goes too.
pub(crate) fn forget_private_network() {
    LATEST[1]
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
}

/// The network service to use instead of `current`, a service of
/// `partition`: `current` while it is alive, else the service that
/// replaced it, restarted if needed (a crashed network process is
/// restarted on next use, QA-001). Returns `None` if `current` is alive
/// (nothing to change).
pub(crate) fn replace_dead_network(current: &NetClient, partition: Partition) -> Option<NetClient> {
    if current.is_alive() {
        return None;
    }
    let mut latest = LATEST[usize::from(partition.is_private())]
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(n) = latest.as_ref().filter(|n| n.is_alive()) {
        return Some(n.clone());
    }
    eprintln!("rustomium: the network service exited; restarting it");
    match launch_network_for(partition) {
        Ok(n) => {
            *latest = Some(n.clone());
            if partition.is_private() {
                crate::partition::set_private_net(n.clone());
            }
            Some(n)
        }
        Err(e) => {
            eprintln!("rustomium: cannot restart the network service: {e}");
            None
        }
    }
}

/// Starts a media process for a renderer (see `media.rs`): a sandboxed
/// utility process at the renderer's level, or a thread.
pub(crate) fn launch_media() -> Result<ChildProcess<ToMedia, FromMedia>, LaunchError> {
    match model() {
        Model::SingleProcess => {
            ThreadLauncher::default().launch(ProcessKind::Utility, media_process_main)
        }
        Model::MultiProcess(launcher) => launcher
            .clone()
            .process_type(MEDIA_PROCESS_TYPE)
            .arg(os_codecs_switch())
            .launch(ProcessKind::Utility, media_process_main),
    }
}

/// Starts the capture process (WebRTC v3, docs/design-webrtc.md §13.1): a
/// utility process at `Level::Device` (it opens cameras and microphones),
/// or a thread.
pub(crate) fn launch_capture() -> Result<
    ChildProcess<rustomium_media::capture::ToCapture, rustomium_media::capture::FromCapture>,
    LaunchError,
> {
    match model() {
        Model::SingleProcess => ThreadLauncher::default().launch(
            ProcessKind::Utility,
            rustomium_media::capture::capture_process_main,
        ),
        Model::MultiProcess(launcher) => launcher
            .clone()
            .process_type(CAPTURE_PROCESS_TYPE)
            .level(rustomium_sandbox::Level::Device)
            .launch(
                ProcessKind::Utility,
                rustomium_media::capture::capture_process_main,
            ),
    }
}

/// Starts the GPU process (docs/design-gpu-process.md): an OS process at
/// the GPU sandbox level; only in multi-process mode on Windows.
pub(crate) fn launch_gpu()
-> Result<ChildProcess<crate::gpu::protocol::ToGpu, crate::gpu::protocol::FromGpu>, LaunchError> {
    match model() {
        Model::SingleProcess => Err(LaunchError::new(
            "single-process mode renders in the browser",
        )),
        #[cfg(windows)]
        Model::MultiProcess(launcher) => launcher
            .clone()
            .launch(ProcessKind::Gpu, crate::gpu::gpu_process_main),
        #[cfg(not(windows))]
        Model::MultiProcess(_) => Err(LaunchError::new("no GPU process on this platform")),
    }
}

/// Whether children run as OS processes (a GPU process needs them).
pub(crate) fn multi_process() -> bool {
    matches!(model(), Model::MultiProcess(_))
}

/// Starts a renderer for documents of `lock`'s site, with a connection to
/// `storage` (session storage namespace 1) if given.
pub(crate) fn spawn_renderer(
    net: &NetClient,
    lock: SiteLock,
    options: RendererOptions,
    waker: Option<Waker>,
    storage: Option<&rustomium_storage::StorageHandle>,
) -> Result<RendererHandle, LaunchError> {
    let storage = storage.map(|s| (s, 1));
    match model() {
        Model::SingleProcess => rustomium_renderer::spawn_site_renderer_with_storage(
            &ThreadLauncher::default(),
            net,
            storage,
            lock,
            options,
            waker,
        ),
        Model::MultiProcess(launcher) => rustomium_renderer::spawn_site_renderer_with_storage(
            &renderer_launcher(launcher),
            net,
            storage,
            lock,
            options,
            waker,
        ),
    }
}

/// Starts a renderer for a tab: like [`spawn_renderer`], plus a connection
/// to the storage service of the tab's `partition` bound to the same site
/// lock, with the tab's session storage namespace (`session`, the tab id).
/// `net` must be a service of `partition` too.
pub(crate) fn spawn_tab_renderer(
    net: &NetClient,
    lock: SiteLock,
    options: RendererOptions,
    waker: Option<Waker>,
    session: u64,
    partition: Partition,
) -> Result<RendererHandle, LaunchError> {
    let storage = crate::partition::storage(partition);
    let storage = storage.as_ref().map(|s| (s, session));
    let r = match model() {
        Model::SingleProcess => rustomium_renderer::spawn_site_renderer_with_storage(
            &ThreadLauncher::default(),
            net,
            storage,
            lock,
            options,
            waker,
        ),
        Model::MultiProcess(launcher) => rustomium_renderer::spawn_site_renderer_with_storage(
            &renderer_launcher(launcher),
            net,
            storage,
            lock,
            options,
            waker,
        ),
    }?;
    crate::partition::register_renderer(r.id(), partition);
    Ok(r)
}

/// Starts the renderer of an out-of-process iframe of tab `session`:
/// locked to `lock` and bound to the tab's top-level site `top_level`
/// (docs/design-oopif.md), in the tab's `partition`.
pub(crate) fn spawn_frame_renderer(
    net: &NetClient,
    lock: SiteLock,
    top_level: SiteLock,
    options: RendererOptions,
    waker: Option<Waker>,
    session: u64,
    partition: Partition,
) -> Result<RendererHandle, LaunchError> {
    let storage = crate::partition::storage(partition);
    let storage = storage.as_ref().map(|s| (s, session));
    let r = match model() {
        Model::SingleProcess => rustomium_renderer::spawn_frame_renderer(
            &ThreadLauncher::default(),
            net,
            storage,
            lock,
            Some(top_level),
            options,
            waker,
        ),
        Model::MultiProcess(launcher) => rustomium_renderer::spawn_frame_renderer(
            &renderer_launcher(launcher),
            net,
            storage,
            lock,
            Some(top_level),
            options,
            waker,
        ),
    }?;
    crate::partition::register_renderer(r.id(), partition);
    Ok(r)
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
    let logging = args.iter().any(|a| a == LOGGING_SWITCH);
    let role = rustomium_sandbox::child_process_role(args);
    let media = role == Some(MEDIA_PROCESS_TYPE);
    let capture = role == Some(CAPTURE_PROCESS_TYPE);
    rustomium_base::trace::set_process_name(match kind {
        ProcessKind::Renderer => "Renderer",
        ProcessKind::Network => "Network",
        ProcessKind::Gpu => "GPU",
        _ if media => "Media",
        _ if capture => "Capture",
        _ => "Utility",
    });
    if let Some(limits) = args
        .iter()
        .find_map(|a| a.strip_prefix(SCRIPT_LIMITS_SWITCH))
        .and_then(parse_script_limits)
    {
        rustomium_renderer::set_script_limits(limits);
    }
    if args.iter().any(|a| a == NO_JIT_SWITCH) {
        rustomium_renderer::set_jit_enabled(false);
    }
    // The browser's OS codec probe (before the sandbox: nothing to load).
    rustomium_media::caps::set_from_args(args);
    if let Some(tz) = args.iter().find_map(|a| a.strip_prefix(TIME_ZONE_SWITCH)) {
        oxide_js::set_default_time_zone(Some(tz));
    }
    if media {
        // Libraries the OS decoders load at run time (FFmpeg on Linux) are
        // loaded while the process can still open anything.
        if let Some(line) = rustomium_media::caps::preload_decoders()
            && logging
        {
            eprintln!("rustomium media process: {line}");
        }
    }
    if sandboxed {
        // Layers the kernel does not offer (Landlock, user namespaces) are
        // skipped; the report says which ones are in force.
        let level = rustomium_sandbox::Level::for_role(kind, role)
            .unwrap_or(rustomium_sandbox::Level::Strict);
        match rustomium_sandbox::lockdown_level(level) {
            Ok(report) if logging => eprintln!(
                "rustomium {} process: sandbox {:?}: {}{}",
                kind.switch_value(),
                report.level,
                report.applied.join(", "),
                if report.skipped.is_empty() {
                    String::new()
                } else {
                    format!("; not in force: {}", report.skipped.join(", "))
                }
            ),
            Ok(_) => {}
            Err(e) => return fail("cannot enter the sandbox", &e),
        }
    } else if logging {
        eprintln!(
            "rustomium {} process: sandbox disabled",
            kind.switch_value()
        );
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
                ProcessKind::Utility if media => {
                    media_process_main(link.into_endpoint().map_err(|e| e.to_string())?)
                }
                ProcessKind::Utility if capture => rustomium_media::capture::capture_process_main(
                    link.into_endpoint().map_err(|e| e.to_string())?,
                ),
                #[cfg(windows)]
                ProcessKind::Gpu => {
                    crate::gpu::gpu_process_main(link.into_endpoint().map_err(|e| e.to_string())?)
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::parse_script_limits;

    #[test]
    fn script_limits_switch() {
        let l = parse_script_limits("30000,5000").expect("valid");
        assert_eq!(l.hard, Duration::from_secs(30));
        assert_eq!(l.slow_notice, Some(Duration::from_secs(5)));
        let l = parse_script_limits("5000,0").expect("valid");
        assert_eq!(l.slow_notice, None);
        assert!(parse_script_limits("x,1").is_none());
        assert!(parse_script_limits("100").is_none());
    }
}
