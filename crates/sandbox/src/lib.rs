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
//! | Renderer | Strict | restricted token (restricting SID `Users`, user and groups deny-only), low integrity, job (1 process, UI limits, 4 GiB) | user+net namespaces*, Landlock read-only system dirs*, seccomp allowlist (`AF_UNIX` sockets only, no `execve`) | Seatbelt: no IP sockets, writes, exec/fork, home reads |
//! | Network | Medium | low integrity, privileges removed, job (1 process, UI limits, 2 GiB) | Landlock read-only `/`*, seccomp allowlist with sockets | Seatbelt: no writes, no exec |
//!
//! \* best effort: skipped where the kernel or distribution does not allow it.
//!
//! On Windows the sandbox is applied by the parent when it creates the
//! child (the token and the job are set before the child runs a single
//! instruction); on Linux and macOS the child applies it to itself in
//! [`lockdown`] before it starts any thread.

// This crate is one of the few allowed to use `unsafe`; every block needs a `// SAFETY:` comment.

pub mod keystore;
pub mod known_folders;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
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

/// How tightly a process is sandboxed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Level {
    /// Renderers and other handlers of untrusted content: no file system
    /// beyond read-only system files, no network, no child processes.
    Strict,
    /// Service processes (network): may read files and use the network,
    /// may not write the profile or start programs.
    Medium,
}

impl Level {
    /// The level for a process kind (`None` for the browser).
    pub fn for_kind(kind: ProcessKind) -> Option<Level> {
        match kind {
            ProcessKind::Browser => None,
            ProcessKind::Renderer | ProcessKind::Utility => Some(Level::Strict),
            ProcessKind::Gpu | ProcessKind::Network | ProcessKind::Storage => Some(Level::Medium),
        }
    }

    /// Memory cap for one process of this level, in bytes.
    pub fn memory_limit(self) -> usize {
        const GIB: usize = 1024 * 1024 * 1024;
        let gib: usize = match self {
            Level::Strict => 4,
            Level::Medium => 2,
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
}

/// The role this process was started for: `Some((kind, sandboxed))` for a
/// child started by [`OsProcessLauncher`], `None` for the browser.
pub fn child_process_type(args: &[String]) -> Option<(ProcessKind, bool)> {
    let kind = args
        .iter()
        .find_map(|a| a.strip_prefix(PROCESS_TYPE_SWITCH))
        .and_then(ProcessKind::from_switch_value)?;
    let sandboxed = !args.iter().any(|a| a == NO_SANDBOX_SWITCH);
    Some((kind, sandboxed))
}

/// Applies the sandbox of `kind` to the calling (child) process. Call it
/// once, early, before starting threads. On Windows the sandbox was already
/// applied at process creation, so this only reports it.
pub fn lockdown(kind: ProcessKind) -> io::Result<Report> {
    let level = Level::for_kind(kind).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "the browser is not sandboxed")
    })?;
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
        if r.syscalls {
            applied.push("seccomp");
        }
        Ok(Report { level, applied })
    }
    #[cfg(target_os = "macos")]
    {
        macos::lockdown(level)
    }
    #[cfg(windows)]
    {
        windows::lower_token()?;
        Ok(Report {
            level,
            applied: vec!["restricted-token", "low-integrity", "job"],
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Ok(Report {
            level,
            applied: Vec::new(),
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
    args: Option<Vec<String>>,
    extra_args: Vec<String>,
    env: Vec<(String, String)>,
}

impl OsProcessLauncher {
    /// A launcher that starts `exe`.
    pub fn new(exe: impl Into<PathBuf>) -> OsProcessLauncher {
        OsProcessLauncher {
            exe: exe.into(),
            sandbox: true,
            args: None,
            extra_args: Vec::new(),
            env: Vec::new(),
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

    fn command(&self, kind: ProcessKind) -> io::Result<os::Command> {
        let mut cmd = os::Command::new(&self.exe);
        match &self.args {
            Some(args) => {
                for a in args {
                    cmd.arg(a.clone());
                }
            }
            None => {
                cmd.arg(format!("{PROCESS_TYPE_SWITCH}{}", kind.switch_value()));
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
        if self.sandbox
            && let Some(level) = Level::for_kind(kind)
        {
            let appcontainer = match level {
                Level::Strict if std::env::var_os("RUSTOMIUM_NO_APPCONTAINER").is_none() => {
                    windows::appcontainer(&self.exe).ok()
                }
                _ => None,
            };
            match appcontainer {
                // AppContainer: low integrity, no capabilities (so no
                // network), file access only where granted.
                Some(sid) => {
                    cmd.appcontainer(sid);
                }
                None => {
                    let (primary, initial) = windows::tokens(level)?;
                    cmd.token(primary);
                    if let Some(initial) = initial {
                        cmd.thread_token(initial);
                    }
                }
            }
            cmd.job(windows::job(level)?);
        }
        Ok(cmd)
    }
}

impl ProcessLauncher for OsProcessLauncher {
    fn launch<ToChild: Message, FromChild: Message>(
        &self,
        kind: ProcessKind,
        _main: ChildMain<ToChild, FromChild>,
    ) -> Result<ChildProcess<ToChild, FromChild>, LaunchError> {
        let err = |e: io::Error| LaunchError::new(format!("{} process: {e}", kind.switch_value()));
        let (parent, child) = os::os_link().map_err(err)?;
        let cmd = self.command(kind).map_err(err)?;
        let (process, transferer) = os::spawn(cmd, child).map_err(err)?;
        let endpoint = parent.into_endpoint().map_err(err)?;
        Ok(ChildProcess::from_os(
            kind,
            endpoint,
            Arc::new(process),
            transferer,
        ))
    }
}

#[cfg(test)]
mod tests;
