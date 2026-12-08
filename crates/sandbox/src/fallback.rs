//! Windows: sandboxed children that the OS cannot start.
//!
//! A sandboxed child that dies before its `main` (the loader or a DLL's
//! initialization failed under its token: STATUS_DLL_INIT_FAILED,
//! STATUS_ACCESS_DENIED, STATUS_DLL_NOT_FOUND) has run no web content, so
//! starting it again with a weaker sandbox gives nothing to an attacker.
//! [`crate::OsProcessLauncher`] waits for the first child of each level to
//! reach `main` ([`rustomium_ipc::os::signal_started`]); if it dies of
//! such a loader error first, the launcher logs what it was started with
//! and retries one [`Config`] weaker, and the children of that level keep
//! the weaker configuration for the rest of the session (it is not
//! stored: each browser start tries the full sandbox again). Any other
//! early exit is only logged. The tiers, strongest first, drop the newest
//! and least compatible layer first:
//!
//! | Level | Tiers |
//! |---|---|
//! | Strict | AppContainer + lockdown token + win32k lockdown (renderers), AppContainer + lockdown token (renderers), AppContainer, restricted token (restricting SID `Users`), limited low-integrity token |
//! | Medium | limited low-integrity token, limited medium-integrity token |
//! | Gpu | limited low-integrity token, limited medium-integrity token |
//! | Device | limited medium-integrity token |
//!
//! Every tier keeps the job object; none is "no sandbox" (that takes
//! `--no-sandbox`).
//!
//! The win32k lockdown is applied by the child itself (see
//! [`crate::windows::disable_win32k`]): a child that cannot turn win32k
//! system calls off exits with [`WIN32K_LOCKDOWN_FAILED`] before it reports
//! that it runs, which counts as a loader failure, so the launcher drops
//! that layer first.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

use rustomium_ipc::ProcessKind;

use crate::Level;

/// The tier a child was started at (read back by the child for
/// [`crate::Report`] and [`FORCE_FAIL_ENV`]).
pub(crate) const TIER_ENV: &str = "RUSTOMIUM_SANDBOX_TIER";
/// The layers of the child's [`Config`], comma-separated.
pub(crate) const LAYERS_ENV: &str = "RUSTOMIUM_SANDBOX_LAYERS";
/// Test knob: `n` makes sandboxed children started at a tier below `n`
/// exit with STATUS_DLL_INIT_FAILED before they report that they run, as
/// if the OS had failed to initialize them.
pub(crate) const FORCE_FAIL_ENV: &str = "RUSTOMIUM_SANDBOX_FORCE_DLLINIT_FAIL";

/// How long a launch waits for a child to reach `main` before it carries
/// on (a slow start is not a failed one).
pub(crate) const START_TIMEOUT: Duration = Duration::from_secs(10);

/// STATUS_DLL_INIT_FAILED.
pub(crate) const DLL_INIT_FAILED: u32 = 0xC000_0142;

/// The exit code of a child that could not turn win32k system calls off
/// (an error code of our own: customer bit set).
pub(crate) const WIN32K_LOCKDOWN_FAILED: u32 = 0xE057_0032;

/// Turns the win32k lockdown of renderers off (`0`) or on (anything else;
/// the default).
pub(crate) const WIN32K_ENV: &str = "RUSTOMIUM_WIN32K_LOCKDOWN";

/// One Windows sandbox configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Config {
    /// [`Config::AppContainerLockdown`] without win32k system calls
    /// (`ProcessSystemCallDisablePolicy`, set by the child before it runs
    /// web content); renderers only.
    AppContainerLockdownWin32k,
    /// AppContainer on a token that opens no files once started
    /// (`windows::lockdown_tokens`); renderers only.
    AppContainerLockdown,
    /// AppContainer on the browser's token.
    AppContainer,
    /// Restricted token whose restricting SID is `Users`, low integrity.
    RestrictedUsers,
    /// Admin groups deny-only, privileges removed, low integrity.
    LowIntegrity,
    /// As [`Config::LowIntegrity`] at medium integrity.
    MediumIntegrity,
}

impl Config {
    /// The layers in force, for logs and [`crate::Report`].
    pub(crate) fn layers(self) -> &'static [&'static str] {
        match self {
            Config::AppContainerLockdownWin32k => &[
                "appcontainer",
                "lockdown-token",
                "win32k-lockdown",
                "low-integrity",
                "job",
            ],
            Config::AppContainerLockdown => {
                &["appcontainer", "lockdown-token", "low-integrity", "job"]
            }
            Config::AppContainer => &["appcontainer", "low-integrity", "job"],
            Config::RestrictedUsers => &["restricted-token", "low-integrity", "job"],
            Config::LowIntegrity => &["limited-token", "low-integrity", "job"],
            Config::MediumIntegrity => &["limited-token", "job"],
        }
    }
}

/// The tiers of `level`, strongest first.
fn tiers(level: Level) -> &'static [Config] {
    match level {
        Level::Strict => &[
            Config::AppContainerLockdownWin32k,
            Config::AppContainerLockdown,
            Config::AppContainer,
            Config::RestrictedUsers,
            Config::LowIntegrity,
        ],
        Level::Medium | Level::Gpu => &[Config::LowIntegrity, Config::MediumIntegrity],
        Level::Device => &[Config::MediumIntegrity],
    }
}

/// Whether renderers get the win32k lockdown ([`WIN32K_ENV`]).
pub(crate) fn win32k_lockdown() -> bool {
    std::env::var_os(WIN32K_ENV).is_none_or(|v| v != "0")
}

/// The configuration of a `kind` child of `level` at `tier` (`None`: no
/// such tier). The lockdown token and the win32k lockdown are for
/// renderers only; [`WIN32K_ENV`] and the debugging variables
/// `RUSTOMIUM_NO_RENDERER_LOCKDOWN` and `RUSTOMIUM_NO_APPCONTAINER` drop
/// those layers.
pub(crate) fn config(level: Level, kind: ProcessKind, tier: u8) -> Option<Config> {
    let mut c = *tiers(level).get(usize::from(tier))?;
    if c == Config::AppContainerLockdownWin32k
        && (kind != ProcessKind::Renderer || !win32k_lockdown())
    {
        c = Config::AppContainerLockdown;
    }
    if matches!(
        c,
        Config::AppContainerLockdown | Config::AppContainerLockdownWin32k
    ) && (kind != ProcessKind::Renderer
        || std::env::var_os("RUSTOMIUM_NO_RENDERER_LOCKDOWN").is_some())
    {
        c = Config::AppContainer;
    }
    if c == Config::AppContainer && std::env::var_os("RUSTOMIUM_NO_APPCONTAINER").is_some() {
        c = Config::RestrictedUsers;
    }
    Some(c)
}

/// The first tier after `tier` whose configuration differs from `tier`'s.
pub(crate) fn weaker(level: Level, kind: ProcessKind, tier: u8) -> Option<u8> {
    let now = config(level, kind, tier)?;
    (tier + 1..=u8::MAX)
        .map_while(|t| config(level, kind, t).map(|c| (t, c)))
        .find(|&(_, c)| c != now)
        .map(|(t, _)| t)
}

/// Whether exit code `code`, before `main`, is the loader failing under
/// the sandbox.
pub(crate) fn is_loader_failure(code: u32) -> bool {
    matches!(
        code,
        DLL_INIT_FAILED
            | WIN32K_LOCKDOWN_FAILED
            | 0xC000_0022 /* ACCESS_DENIED */
            | 0xC000_0135 /* DLL_NOT_FOUND */
    )
}

/// A readable name for an exit code of a child that died early.
pub(crate) fn status_name(code: u32) -> &'static str {
    match code {
        DLL_INIT_FAILED => "STATUS_DLL_INIT_FAILED",
        WIN32K_LOCKDOWN_FAILED => "win32k lockdown failed",
        0xC000_0022 => "STATUS_ACCESS_DENIED",
        0xC000_0135 => "STATUS_DLL_NOT_FOUND",
        0xC000_0005 => "STATUS_ACCESS_VIOLATION",
        0xC000_0008 => "STATUS_INVALID_HANDLE",
        0xC000_0409 => "STATUS_STACK_BUFFER_OVERRUN",
        0xC000_007B => "STATUS_INVALID_IMAGE_FORMAT",
        _ => "",
    }
}

/// The tier of each level and whether a child of that tier has reached
/// `main`, shared by a launcher and its clones (one browser session).
#[derive(Debug, Default)]
pub(crate) struct Session {
    tier: [AtomicU8; 4],
    started: [AtomicBool; 4],
}

fn index(level: Level) -> usize {
    match level {
        Level::Strict => 0,
        Level::Medium => 1,
        Level::Device => 2,
        Level::Gpu => 3,
    }
}

impl Session {
    pub(crate) fn tier(&self, level: Level) -> u8 {
        self.tier[index(level)].load(Ordering::Relaxed)
    }

    /// Whether a child at the current tier of `level` reached `main`.
    pub(crate) fn proven(&self, level: Level) -> bool {
        self.started[index(level)].load(Ordering::Relaxed)
    }

    /// A child at `tier` reached `main` (or took too long to tell).
    pub(crate) fn mark_started(&self, level: Level, tier: u8) {
        if self.tier(level) == tier {
            self.started[index(level)].store(true, Ordering::Relaxed);
        }
    }

    /// Moves `level` from `from` to the weaker tier `to` (unless another
    /// launch already moved it further).
    pub(crate) fn weaken(&self, level: Level, from: u8, to: u8) {
        let i = index(level);
        if self.tier[i].fetch_max(to, Ordering::Relaxed) == from {
            self.started[i].store(false, Ordering::Relaxed);
        }
    }
}

/// The child side, before it reports that it runs: the test knob
/// [`FORCE_FAIL_ENV`], and the layers its parent started it with.
pub(crate) fn child_layers() -> Option<Vec<&'static str>> {
    let tier: Option<u8> = std::env::var(TIER_ENV).ok().and_then(|t| t.parse().ok());
    let fail_below: Option<u8> = std::env::var(FORCE_FAIL_ENV)
        .ok()
        .and_then(|t| t.parse().ok());
    if let (Some(tier), Some(n)) = (tier, fail_below)
        && tier < n
    {
        std::process::exit(DLL_INIT_FAILED as i32);
    }
    let layers = std::env::var(LAYERS_ENV).ok()?;
    let known = [
        Config::AppContainerLockdownWin32k,
        Config::RestrictedUsers,
        Config::LowIntegrity,
    ]
    .iter()
    .flat_map(|c| c.layers().iter().copied())
    .collect::<Vec<_>>();
    Some(
        layers
            .split(',')
            .filter_map(|l| known.iter().find(|k| **k == l).copied())
            .collect(),
    )
}

/// The log line for a `kind` child that exited with `code` before `main`.
pub(crate) fn describe_early_exit(
    kind: ProcessKind,
    level: Level,
    tier: u8,
    config: Config,
    code: u32,
) -> String {
    let name = status_name(code);
    format!(
        "rustomium: a {} process exited with {code:#x}{}{name} before it started: \
         sandbox {level:?} tier {tier} ({}; no alternate desktop), Windows build {}; if this repeats, starting rustomium          with --no-sandbox shows whether the sandbox is the cause",
        kind.switch_value(),
        if name.is_empty() { "" } else { " " },
        config.layers().join(", "),
        rustomium_ipc::os::os_build().map_or("unknown".into(), |b| b.to_string()),
    )
}
