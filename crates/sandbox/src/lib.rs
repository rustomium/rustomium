//! OS sandboxes: Windows restricted tokens/job objects, Linux
//! seccomp/namespaces/Landlock, macOS Seatbelt — and the launcher that
//! starts sandboxed child processes (SEC-001..003, D-09).
//!
//! # Process launching
//!
//! [`OsProcessLauncher`] implements [`ProcessLauncher`]: it re-executes the
//! browser binary with `--process-type=<kind>` (and `--no-sandbox` when the
//! sandbox is off), connected by an OS pipe link from
//! [`rustomium_ipc::os`]. The child's `main` must call
//! [`child_process_type`] before anything else and, for a child, claim its
//! link ([`rustomium_ipc::os::child_link`]), call [`lockdown`] and then run
//! the entry function of its kind.
//!
//! # Sandbox levels
//!
//! | Kind | [`Level`] | Windows | Linux | macOS |
//! |---|---|---|---|---|
//! | Renderer | Strict | AppContainer on a lockdown token (no file access once started, see `windows::lockdown_tokens`; without AppContainer: restricted token, restricting SID `Users`), no win32k system calls (`windows::disable_win32k`; `RUSTOMIUM_WIN32K_LOCKDOWN=0` turns it off), low integrity, job (1 process, UI limits, 4 GiB) | user+net namespaces*, Landlock read-only system dirs without font directories*, seccomp allowlist (`AF_UNIX` sockets only, no `execve`) | Seatbelt deny-default (`seatbelt`): system libraries, own shared memory and socketpairs, the JIT; no network, Mach services, IOKit, other files (fonts, home), writes, exec/fork |
//! | Utility (media) | Strict | as for renderers | as for renderers | as for renderers |
//! | Network | Medium | low integrity, privileges removed, job (1 process, UI limits, 2 GiB) | Landlock read-only `/`*, seccomp allowlist with sockets | Seatbelt deny-default: file reads, IP sockets, DNS (mDNSResponder), certificate verification (trustd, securityd); no writes, exec/fork, other Mach services |
//! | GPU | Gpu | as Network, with a larger memory cap (8 GiB: D3D12 heaps of integrated GPUs count towards it); no win32k lockdown (it creates windows and talks to the display driver) | as Network | as Network (no GPU process on macOS) |
//! | Utility (capture) | Device | as Medium but **medium integrity** (cameras and audio endpoints refuse low-integrity callers) | as Medium | Seatbelt deny-default: file reads, CoreAudio and TCC services, the microphone; no network, writes, exec/fork |
//!
//! \* best effort: skipped where the kernel or distribution does not allow it.
//!
//! `RUSTOMIUM_SEATBELT_LEGACY=1` gives macOS children the first,
//! allow-default Seatbelt profiles (diagnosis only).
//!
//! On Windows the sandbox is applied by the parent when it creates the
//! child (the token and the job are set before the child runs a single
//! instruction); on Linux and macOS the child applies it to itself in
//! [`lockdown`] before it starts any thread.

// This crate is one of the few allowed to use `unsafe`; every block needs a `// SAFETY:` comment.

#[cfg(windows)]
mod fallback;
pub mod keystore;
pub mod known_folders;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
// Built everywhere so that the profiles are unit-tested on every OS.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod seatbelt;
#[cfg(windows)]
mod windows;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustomium_ipc::{
    ChildMain, ChildProcess, LaunchError, Message, ProcessKind, ProcessLauncher, os,
};

/// The command-line switch that selects a child's role.
pub const PROCESS_TYPE_SWITCH: &str = "--process-type=";
/// The command-line switch that disables the sandbox (debugging only).
pub const NO_SANDBOX_SWITCH: &str = "--no-sandbox";
/// The `--process-type` of media processes (docs/design-media.md, D-24):
/// a [`ProcessKind::Utility`], sandboxed at [`Level::Strict`] like a
/// renderer. Start one with [`OsProcessLauncher::process_type`].
pub const MEDIA_PROCESS_TYPE: &str = "media";
/// The `--process-type` of the capture process (WebRTC v3,
/// docs/design-webrtc.md §13.1): a [`ProcessKind::Utility`] at
/// [`Level::Device`], the only process that opens cameras and microphones.
pub const CAPTURE_PROCESS_TYPE: &str = "capture";
/// `--process-type` values of [`ProcessKind::Utility`] processes, which
/// name the utility's role instead of the kind.
pub const UTILITY_ROLES: &[&str] = &[MEDIA_PROCESS_TYPE, CAPTURE_PROCESS_TYPE];

/// How tightly a process is sandboxed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Level {
    /// Renderers and other handlers of untrusted content: no file system
    /// beyond read-only system files, no network, no child processes.
    Strict,
    /// Service processes (network): may read files and use the network,
    /// may not write the profile or start programs.
    Medium,
    /// The GPU process (docs/design-gpu-process.md): as [`Level::Medium`]
    /// with a larger memory cap. It keeps win32k (windows, the display
    /// driver), and like every child gets no console handles.
    Gpu,
    /// Device access (the capture process): as [`Level::Medium`], but at
    /// medium integrity on Windows (camera and audio endpoint activation
    /// refuse low-integrity callers).
    Device,
}

impl Level {
    /// The level for a process kind (`None` for the browser).
    pub fn for_kind(kind: ProcessKind) -> Option<Level> {
        match kind {
            ProcessKind::Browser => None,
            ProcessKind::Renderer | ProcessKind::Utility => Some(Level::Strict),
            ProcessKind::Gpu => Some(Level::Gpu),
            ProcessKind::Network | ProcessKind::Storage => Some(Level::Medium),
        }
    }

    /// The level of a child started with `--process-type=<role>` of
    /// `kind` (a utility's role may name its own).
    pub fn for_role(kind: ProcessKind, role: Option<&str>) -> Option<Level> {
        match (kind, role) {
            (ProcessKind::Utility, Some(CAPTURE_PROCESS_TYPE)) => Some(Level::Device),
            _ => Level::for_kind(kind),
        }
    }

    /// Memory cap for one process of this level, in bytes.
    pub fn memory_limit(self) -> usize {
        const GIB: usize = 1024 * 1024 * 1024;
        let gib: usize = match self {
            Level::Strict => 4,
            Level::Medium | Level::Device => 2,
            Level::Gpu => 8,
        };
        // 32-bit targets cannot express 4 GiB.
        gib.saturating_mul(GIB)
    }
}

/// What [`lockdown`] applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// The level.
    pub level: Level,
    /// The layers that are in force (e.g. `"seccomp"`, `"landlock"`).
    pub applied: Vec<&'static str>,
    /// Best-effort layers that are not (fully) in force, each with the
    /// reason (Linux: e.g. `namespaces (unshare: Operation not permitted)`
    /// where unprivileged user namespaces are restricted).
    pub skipped: Vec<String>,
}

/// The role this process was started for: `Some((kind, sandboxed))` for a
/// child started by [`OsProcessLauncher`], `None` for the browser.
pub fn child_process_type(args: &[String]) -> Option<(ProcessKind, bool)> {
    let value = child_process_role(args)?;
    let kind = ProcessKind::from_switch_value(value).or_else(|| {
        UTILITY_ROLES
            .contains(&value)
            .then_some(ProcessKind::Utility)
    })?;
    let sandboxed = !args.iter().any(|a| a == NO_SANDBOX_SWITCH);
    Some((kind, sandboxed))
}

/// The raw `--process-type` value: the kind's switch value, or a utility's
/// role such as [`MEDIA_PROCESS_TYPE`].
pub fn child_process_role(args: &[String]) -> Option<&str> {
    args.iter()
        .find_map(|a| a.strip_prefix(PROCESS_TYPE_SWITCH))
}

/// Applies the sandbox of `kind` to the calling (child) process. Call it
/// once, early, before starting threads. On Windows the sandbox was already
/// applied at process creation, so this only reports it.
pub fn lockdown(kind: ProcessKind) -> io::Result<Report> {
    let level = Level::for_kind(kind).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "the browser is not sandboxed")
    })?;
    lockdown_level(level)
}

/// Applies the sandbox of `level` to the calling (child) process (see
/// [`lockdown`]; for a utility whose role names its level).
pub fn lockdown_level(level: Level) -> io::Result<Report> {
    #[cfg(target_os = "linux")]
    {
        let r = linux::lockdown(level)?;
        let mut applied = vec!["no-new-privs"];
        if r.namespaces {
            applied.push("namespaces");
        }
        if r.filesystem {
            applied.push("landlock");
        }
        if r.syscalls_log_only {
            applied.push("seccomp-log-only");
        } else if r.syscalls {
            applied.push("seccomp");
        }
        Ok(Report {
            level,
            applied,
            skipped: r.skipped,
        })
    }
    #[cfg(target_os = "macos")]
    {
        macos::lockdown(level)
    }
    #[cfg(windows)]
    {
        // Before anything else: the test knob that fails here, and the
        // layers the parent chose (see `fallback`).
        let applied = fallback::child_layers()
            .unwrap_or_else(|| vec!["restricted-token", "low-integrity", "job"]);
        windows::lower_token()?;
        // The outermost layer of renderers (see `fallback`): a child that
        // cannot have it exits as if it could not start, and is started
        // again without it.
        if applied.contains(&"win32k-lockdown")
            && let Err(e) = windows::disable_win32k()
        {
            eprintln!(
                "rustomium: cannot turn win32k system calls off: {e} (loaded: {})",
                windows::win32k_modules().join(", ")
            );
            std::process::exit(fallback::WIN32K_LOCKDOWN_FAILED as i32);
        }
        os::signal_started();
        Ok(Report {
            level,
            applied,
            skipped: Vec::new(),
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Ok(Report {
            level,
            applied: Vec::new(),
            skipped: Vec::new(),
        })
    }
}

/// Starts each child as a separate OS process: the browser binary (or
/// another executable that dispatches on `--process-type`), sandboxed
/// according to [`Level::for_kind`].
#[derive(Debug, Clone)]
pub struct OsProcessLauncher {
    exe: PathBuf,
    sandbox: bool,
    process_type: Option<String>,
    level: Option<Level>,
    args: Option<Vec<String>>,
    extra_args: Vec<String>,
    env: Vec<(String, String)>,
    /// The sandbox tiers in use, shared with clones (see `fallback`).
    #[cfg(windows)]
    session: Arc<fallback::Session>,
}

impl OsProcessLauncher {
    /// A launcher that starts `exe`.
    pub fn new(exe: impl Into<PathBuf>) -> OsProcessLauncher {
        OsProcessLauncher {
            exe: exe.into(),
            sandbox: true,
            process_type: None,
            level: None,
            args: None,
            extra_args: Vec::new(),
            env: Vec::new(),
            #[cfg(windows)]
            session: Arc::default(),
        }
    }

    /// A launcher that starts the current executable.
    pub fn current_exe() -> io::Result<OsProcessLauncher> {
        Ok(OsProcessLauncher::new(std::env::current_exe()?))
    }

    /// Enables or disables the sandbox (enabled by default).
    pub fn sandboxed(mut self, sandbox: bool) -> OsProcessLauncher {
        self.sandbox = sandbox;
        self
    }

    /// Whether children are sandboxed.
    pub fn is_sandboxed(&self) -> bool {
        self.sandbox
    }

    /// The executable.
    pub fn exe(&self) -> &Path {
        &self.exe
    }

    /// Starts children with this `--process-type` value instead of the
    /// kind's own ([`UTILITY_ROLES`]: a utility's role, such as
    /// [`MEDIA_PROCESS_TYPE`]). The sandbox still follows the kind.
    pub fn process_type(mut self, value: impl Into<String>) -> OsProcessLauncher {
        self.process_type = Some(value.into());
        self
    }

    /// Sandboxes children at `level` instead of their kind's level (the
    /// capture process: [`Level::Device`]).
    pub fn level(mut self, level: Level) -> OsProcessLauncher {
        self.level = Some(level);
        self
    }

    /// Appends an argument after the process-type switch (e.g. options the
    /// child needs before it receives its first message).
    pub fn arg(mut self, arg: impl Into<String>) -> OsProcessLauncher {
        self.extra_args.push(arg.into());
        self
    }

    /// Replaces the whole argument list (no `--process-type`): for test
    /// harnesses that re-execute a test binary as the child.
    pub fn with_args(mut self, args: Vec<String>) -> OsProcessLauncher {
        self.args = Some(args);
        self
    }

    /// Sets an environment variable for children.
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> OsProcessLauncher {
        self.env.push((key.into(), value.into()));
        self
    }

    /// The level a `kind` child is sandboxed at (`None`: unsandboxed).
    #[cfg_attr(not(windows), allow(dead_code))]
    fn sandbox_level(&self, kind: ProcessKind) -> Option<Level> {
        self.level
            .or(Level::for_kind(kind))
            .filter(|_| self.sandbox)
    }

    /// The command for a `kind` child at sandbox tier `tier` (see
    /// `fallback`), and on Windows the configuration it gets.
    fn command(&self, kind: ProcessKind, tier: u8) -> io::Result<(os::Command, Option<Tier>)> {
        let mut cmd = os::Command::new(&self.exe);
        match &self.args {
            Some(args) => {
                for a in args {
                    cmd.arg(a.clone());
                }
            }
            None => {
                let value = self.process_type.as_deref().unwrap_or(kind.switch_value());
                cmd.arg(format!("{PROCESS_TYPE_SWITCH}{value}"));
                if !self.sandbox {
                    cmd.arg(NO_SANDBOX_SWITCH);
                }
            }
        }
        for a in &self.extra_args {
            cmd.arg(a.clone());
        }
        for (k, v) in &self.env {
            cmd.env(k.clone(), v.clone());
        }
        #[cfg(windows)]
        if let Some(level) = self.sandbox_level(kind)
            && let Some(config) = fallback::config(level, kind, tier)
        {
            use fallback::Config;
            let appcontainer = match config {
                Config::AppContainerLockdownWin32k
                | Config::AppContainerLockdown
                | Config::AppContainer => windows::appcontainer(&self.exe).ok(),
                _ => None,
            };
            let config = match (config, appcontainer) {
                // AppContainer: low integrity, no capabilities (so no
                // network), file access only where granted; renderers on
                // a token that opens no files at all once they run
                // (`windows::lockdown_tokens`).
                (
                    Config::AppContainerLockdownWin32k
                    | Config::AppContainerLockdown
                    | Config::AppContainer,
                    Some(sid),
                ) => {
                    if config != Config::AppContainer {
                        let (primary, initial) = windows::lockdown_tokens(&sid)?;
                        cmd.token(primary);
                        cmd.thread_token(initial);
                    }
                    cmd.appcontainer(sid);
                    config
                }
                // No AppContainer profile: the restricted token.
                (
                    Config::AppContainerLockdownWin32k
                    | Config::AppContainerLockdown
                    | Config::AppContainer,
                    None,
                ) => {
                    let (primary, initial) = windows::tokens(Level::Strict)?;
                    cmd.token(primary);
                    cmd.thread_token(initial.ok_or_else(|| io::Error::other("no initial token"))?);
                    Config::RestrictedUsers
                }
                (c, _) => {
                    let token_level = match c {
                        Config::RestrictedUsers => Level::Strict,
                        Config::LowIntegrity => Level::Medium,
                        _ => Level::Device,
                    };
                    let (primary, initial) = windows::tokens(token_level)?;
                    cmd.token(primary);
                    if let Some(initial) = initial {
                        cmd.thread_token(initial);
                    }
                    c
                }
            };
            cmd.job(windows::job(level)?);
            cmd.started_signal();
            cmd.env(fallback::TIER_ENV, tier.to_string());
            cmd.env(fallback::LAYERS_ENV, config.layers().join(","));
            return Ok((
                cmd,
                Some(Tier {
                    level,
                    tier,
                    config,
                }),
            ));
        }
        let _ = tier;
        Ok((cmd, None))
    }

    /// Starts a `kind` child at sandbox tier `tier` (retrying a transient
    /// "file not found", see [`ProcessLauncher::launch`]).
    fn spawn(
        &self,
        kind: ProcessKind,
        tier: u8,
    ) -> Result<(os::LinkEnd, os::OsChild, os::Transferer, Option<Tier>), LaunchError> {
        let err = |step: &'static str| {
            move |e: io::Error| {
                LaunchError::new(format!("{} process: {step}: {e}", kind.switch_value()))
            }
        };
        let mut attempt = 0;
        loop {
            let (parent, child) = os::os_link().map_err(err("link"))?;
            let (cmd, config) = self.command(kind, tier).map_err(err("sandbox"))?;
            match os::spawn(cmd, child) {
                Ok((process, transferer)) => return Ok((parent, process, transferer, config)),
                // Windows deletes an AppContainer's object directory once
                // no token of the container is left; while that deletion
                // completes, starting a process into the container fails
                // with "file not found" although the executable exists.
                // The browser keeps its first child's token for its
                // lifetime (see `os::spawn`), which covers its own
                // children; another browser closing its last renderer at
                // the moment of a first launch is retried.
                Err(e)
                    if cfg!(windows)
                        && e.raw_os_error() == Some(2)
                        && attempt < LAUNCH_RETRIES
                        && self.exe.is_file() =>
                {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(50 * attempt));
                }
                Err(e) => {
                    return Err(LaunchError::new(format!(
                        "{} process: start {}: {e}",
                        kind.switch_value(),
                        self.exe.display()
                    )));
                }
            }
        }
    }
}

/// The sandbox configuration a Windows child was started with.
#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
struct Tier {
    level: Level,
    tier: u8,
    config: fallback::Config,
}

#[cfg(not(windows))]
type Tier = std::convert::Infallible;

/// Attempts to start a child again after a transient "file not found"
/// (see `OsProcessLauncher::launch`).
const LAUNCH_RETRIES: u64 = 3;

impl ProcessLauncher for OsProcessLauncher {
    // Off Windows nothing retries a launch: the loop runs once.
    #[cfg_attr(not(windows), allow(clippy::never_loop))]
    fn launch<ToChild: Message, FromChild: Message>(
        &self,
        kind: ProcessKind,
        _main: ChildMain<ToChild, FromChild>,
    ) -> Result<ChildProcess<ToChild, FromChild>, LaunchError> {
        #[cfg(windows)]
        let mut tier = self
            .sandbox_level(kind)
            .map_or(0, |level| self.session.tier(level));
        #[cfg(not(windows))]
        let tier = 0;
        // Only Windows starts a child again (at a weaker tier).
        #[cfg_attr(not(windows), allow(clippy::never_loop))]
        let (parent, process) = loop {
            let (parent, process, transferer, config) = self.spawn(kind, tier)?;
            #[cfg(windows)]
            if let Some(t) = config
                && let Some(next) = self.check_start(kind, &process, t)
            {
                tier = next;
                continue;
            }
            let _ = config;
            break (parent, (process, transferer));
        };
        let (process, transferer) = process;
        let endpoint = parent
            .into_endpoint()
            .map_err(|e| LaunchError::new(format!("{} process: link: {e}", kind.switch_value())))?;
        Ok(ChildProcess::from_os(
            kind,
            endpoint,
            Arc::new(process),
            transferer,
        ))
    }
}

#[cfg(windows)]
impl OsProcessLauncher {
    /// For the first child of a sandbox tier: waits until it reaches
    /// `main`. If the OS could not start it in its sandbox, logs why and
    /// returns the weaker tier to retry at (see `fallback`); a child that
    /// died otherwise before `main` is only logged (its exit is reported
    /// as usual).
    fn check_start(&self, kind: ProcessKind, process: &os::OsChild, t: Tier) -> Option<u8> {
        if self.session.proven(t.level) {
            return None;
        }
        let code = match process.wait_started(fallback::START_TIMEOUT) {
            os::Started::Yes | os::Started::Unknown => {
                self.session.mark_started(t.level, t.tier);
                return None;
            }
            os::Started::Exited(code) => code,
        };
        eprintln!(
            "{}",
            fallback::describe_early_exit(kind, t.level, t.tier, t.config, code)
        );
        if !fallback::is_loader_failure(code) {
            return None;
        }
        let Some(next) = fallback::weaker(t.level, kind, t.tier) else {
            eprintln!(
                "rustomium: {} processes cannot start in any sandbox configuration on this \
                 system; start rustomium with --no-sandbox to run them without the sandbox",
                kind.switch_value()
            );
            return None;
        };
        let weaker = fallback::config(t.level, kind, next)?;
        self.session.weaken(t.level, t.tier, next);
        eprintln!(
            "rustomium: sandbox weakened for {:?}-level processes until the browser restarts: \
             now {} instead of {}, because a {} process could not start with it ({code:#x} {})",
            t.level,
            weaker.layers().join(", "),
            t.config.layers().join(", "),
            kind.switch_value(),
            fallback::status_name(code),
        );
        Some(next)
    }
}

#[cfg(test)]
mod tests;
