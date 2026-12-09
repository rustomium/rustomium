//! Linux sandbox, entered by the child itself right after start (while it
//! is still single-threaded):
//!
//! 1. **Namespaces** (best effort): a new user namespace plus a new network
//!    namespace for strict children, so they have no network interfaces at
//!    all. (No PID namespace: after `unshare(CLONE_NEWPID)` a process can no
//!    longer create threads; seccomp already forbids `execve`.) Distributions that restrict unprivileged user
//!    namespaces (Ubuntu 24.04 AppArmor policy) make this fail; the other
//!    layers still apply.
//! 2. **Landlock** (best effort, kernel 5.13+): strict children may only
//!    read system directories (libraries, `/etc`, `/usr/share`) and use
//!    `/dev/null`; the user's home, the font directories (installed fonts
//!    come from the browser's font service, D-31) and the font
//!    configuration are out of reach and nothing is writable.
//!    TCP bind/connect are denied too where the kernel supports it (ABI 4).
//!    Medium children may read everything but write nothing.
//! 3. **seccomp-bpf** (always): an allowlist of system calls; anything else
//!    fails with `EPERM`. Strict children may only create `AF_UNIX`
//!    sockets and cannot `execve`, `ptrace`, mount or load modules.
//!
//! `PR_SET_NO_NEW_PRIVS` is set first (required for unprivileged seccomp).

use std::collections::BTreeMap;
use std::io;

use landlock::{
    ABI, Access, AccessFs, AccessNet, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus,
    path_beneath_rules,
};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};

use crate::Level;

/// The layers that took effect.
#[derive(Debug)]
pub(crate) struct Applied {
    pub(crate) namespaces: bool,
    pub(crate) filesystem: bool,
    pub(crate) syscalls: bool,
    /// The seccomp filter only logs (see [`SECCOMP_LOG_ENV`]).
    pub(crate) syscalls_log_only: bool,
    /// Best-effort layers that did not (fully) apply, and why.
    pub(crate) skipped: Vec<String>,
}

/// Test knob: `1` makes the user namespace step fail as it does where
/// unprivileged user namespaces are restricted (Ubuntu 24.04's AppArmor
/// policy, `kernel.unprivileged_userns_clone=0`), so the remaining layers
/// can be checked on any machine.
pub(crate) const FORCE_NO_USERNS_ENV: &str = "RUSTOMIUM_SANDBOX_FORCE_NO_USERNS";
/// Debugging knob: `1` lets system calls outside the seccomp allowlist
/// through and has the kernel log each one (audit records `type=1326`,
/// visible in `dmesg` or the audit log) instead of failing them with
/// `EPERM`: how missing allowlist entries are found. It weakens the
/// sandbox, like `--no-sandbox`, and is read only from the environment
/// the browser gives its children.
pub(crate) const SECCOMP_LOG_ENV: &str = "RUSTOMIUM_SANDBOX_SECCOMP_LOG";

fn env_flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| v == "1")
}

fn os_err(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

/// Number of threads of this process (from `/proc/self/status`).
fn thread_count() -> Option<usize> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix("Threads:"))
        .and_then(|n| n.trim().parse().ok())
}

/// Enters new user and network namespaces (strict children only):
/// `Ok(true)` when it did, `Ok(false)` when the level gets none, and why
/// not when it could not.
fn namespaces(level: Level, force_fail: bool) -> Result<bool, String> {
    if level != Level::Strict {
        return Ok(false);
    }
    if force_fail {
        return Err(format!("unshare: refused ({FORCE_NO_USERNS_ENV})"));
    }
    match thread_count() {
        Some(1) => {}
        n => return Err(format!("the process already runs threads ({n:?})")),
    }
    // SAFETY: getuid/getgid have no preconditions.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    // SAFETY: unshare only changes this (single-threaded) process's
    // namespace membership; no Rust invariants depend on it.
    if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET) } != 0 {
        // EPERM/EACCES: unprivileged user namespaces are restricted
        // (AppArmor, sysctl); ENOSPC: the namespace limit is reached.
        return Err(format!("unshare: {}", io::Error::last_os_error()));
    }
    // Map our ids so files keep their apparent owners (best effort).
    let _ = std::fs::write("/proc/self/setgroups", "deny");
    let _ = std::fs::write("/proc/self/uid_map", format!("{uid} {uid} 1"));
    let _ = std::fs::write("/proc/self/gid_map", format!("{gid} {gid} 1"));
    Ok(true)
}

/// Directories a strict child may read. The entries of `/usr`, `/etc`
/// and `/usr/local` are expanded (see [`strict_read_paths`]) so the font
/// directories and the font configuration among them can be left out.
const STRICT_READ: &[&str] = &[
    "/usr",
    "/lib",
    "/lib32",
    "/lib64",
    "/etc",
    "/opt",
    "/nix/store",
    "/proc/self",
    "/sys/devices/system/cpu",
    "/sys/fs/cgroup",
    "/dev/urandom",
];

/// Directories whose entries are listed one by one, and the entries of
/// each that need further expansion.
const EXPANDED: &[(&str, &[&str])] = &[
    ("/usr", &["share", "local"]),
    ("/usr/local", &["share"]),
    ("/usr/share", &[]),
    ("/usr/local/share", &[]),
    ("/etc", &[]),
];

/// Whether an entry of an expanded directory holds fonts or font
/// configuration (`fonts`, `fontconfig`, `fonts-*`, `consolefonts`,
/// `X11` font paths are below `fonts` too).
fn is_font_entry(name: &str) -> bool {
    name.to_ascii_lowercase().contains("font")
}

/// The paths of [`STRICT_READ`] with the [`EXPANDED`] directories replaced
/// by their entries, minus font entries.
pub(crate) fn strict_read_paths() -> Vec<std::path::PathBuf> {
    fn expand(dir: &str, out: &mut Vec<std::path::PathBuf>) {
        let further = EXPANDED
            .iter()
            .find(|(d, _)| *d == dir)
            .map_or(&[][..], |(_, f)| *f);
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if is_font_entry(name) {
                continue;
            }
            let path = std::path::Path::new(dir).join(name);
            if further.contains(&name) {
                expand(&path.to_string_lossy(), out);
            } else {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    for p in STRICT_READ {
        if EXPANDED.iter().any(|(d, _)| d == p) {
            expand(p, &mut out);
        } else {
            out.push(std::path::PathBuf::from(p));
        }
    }
    out
}

/// How far Landlock took effect.
#[derive(Debug, PartialEq, Eq)]
enum LandlockStatus {
    Full,
    /// The kernel's Landlock lacks some of the rights asked for (older
    /// ABI: e.g. no TCP rules before ABI 4); the others are enforced.
    Partial,
    /// The kernel has no Landlock (or it is disabled).
    NotEnforced,
}

fn landlock(level: Level) -> Result<LandlockStatus, io::Error> {
    let abi = ABI::V5;
    let mut ruleset = Ruleset::default()
        .handle_access(AccessFs::from_all(abi))
        .map_err(os_err)?;
    if level == Level::Strict {
        ruleset = ruleset
            .handle_access(AccessNet::from_all(abi))
            .map_err(os_err)?;
    }
    let mut created = ruleset.create().map_err(os_err)?;
    created = match level {
        Level::Strict => created
            .add_rules(path_beneath_rules(
                strict_read_paths(),
                AccessFs::from_read(abi),
            ))
            .map_err(os_err)?
            .add_rules(path_beneath_rules(["/dev/null"], AccessFs::from_all(abi)))
            .map_err(os_err)?,
        Level::Medium | Level::Gpu | Level::Device => created
            .add_rules(path_beneath_rules(["/"], AccessFs::from_read(abi)))
            .map_err(os_err)?
            .add_rules(path_beneath_rules(["/dev/null"], AccessFs::from_all(abi)))
            .map_err(os_err)?,
    };
    let status = created.restrict_self().map_err(os_err)?;
    Ok(match status.ruleset {
        RulesetStatus::FullyEnforced => LandlockStatus::Full,
        RulesetStatus::PartiallyEnforced => LandlockStatus::Partial,
        RulesetStatus::NotEnforced => LandlockStatus::NotEnforced,
    })
}

/// System calls every sandboxed child may make.
fn base_syscalls() -> Vec<i64> {
    let mut v = vec![
        libc::SYS_read,
        libc::SYS_write,
        libc::SYS_readv,
        libc::SYS_writev,
        libc::SYS_pread64,
        libc::SYS_pwrite64,
        libc::SYS_close,
        libc::SYS_close_range,
        libc::SYS_fstat,
        libc::SYS_newfstatat,
        libc::SYS_statx,
        libc::SYS_lseek,
        libc::SYS_openat,
        libc::SYS_faccessat,
        libc::SYS_faccessat2,
        libc::SYS_readlinkat,
        libc::SYS_getdents64,
        libc::SYS_fcntl,
        libc::SYS_dup,
        libc::SYS_dup3,
        libc::SYS_pipe2,
        libc::SYS_fstatfs,
        libc::SYS_statfs,
        libc::SYS_getcwd,
        libc::SYS_ftruncate,
        libc::SYS_memfd_create,
        // Unfiltered: oxide-js's JIT maps its code PROT_EXEC (mmap, then
        // mprotect from read-write to read-execute).
        libc::SYS_mmap,
        libc::SYS_mprotect,
        libc::SYS_munmap,
        libc::SYS_mremap,
        libc::SYS_madvise,
        libc::SYS_mincore,
        libc::SYS_brk,
        libc::SYS_membarrier,
        libc::SYS_rt_sigaction,
        libc::SYS_rt_sigprocmask,
        libc::SYS_rt_sigreturn,
        libc::SYS_sigaltstack,
        libc::SYS_tgkill,
        libc::SYS_futex,
        libc::SYS_set_robust_list,
        libc::SYS_get_robust_list,
        libc::SYS_rseq,
        libc::SYS_set_tid_address,
        libc::SYS_clone,
        libc::SYS_clone3,
        libc::SYS_exit,
        libc::SYS_exit_group,
        libc::SYS_sched_yield,
        libc::SYS_sched_getaffinity,
        libc::SYS_sched_setaffinity,
        libc::SYS_sched_getparam,
        libc::SYS_sched_getscheduler,
        libc::SYS_nanosleep,
        libc::SYS_clock_nanosleep,
        libc::SYS_clock_gettime,
        libc::SYS_clock_getres,
        libc::SYS_gettimeofday,
        libc::SYS_getpid,
        libc::SYS_getppid,
        libc::SYS_gettid,
        libc::SYS_getuid,
        libc::SYS_geteuid,
        libc::SYS_getgid,
        libc::SYS_getegid,
        libc::SYS_getresuid,
        libc::SYS_getresgid,
        libc::SYS_getrandom,
        libc::SYS_uname,
        libc::SYS_sysinfo,
        libc::SYS_prlimit64,
        libc::SYS_getrlimit,
        libc::SYS_getrusage,
        libc::SYS_prctl,
        libc::SYS_restart_syscall,
        libc::SYS_epoll_create1,
        libc::SYS_epoll_ctl,
        libc::SYS_epoll_pwait,
        libc::SYS_epoll_pwait2,
        libc::SYS_eventfd2,
        libc::SYS_ppoll,
        libc::SYS_pselect6,
        libc::SYS_timerfd_create,
        libc::SYS_timerfd_settime,
        libc::SYS_sendmsg,
        libc::SYS_recvmsg,
        libc::SYS_recvfrom,
        libc::SYS_shutdown,
        libc::SYS_getsockopt,
        libc::SYS_setsockopt,
        libc::SYS_getsockname,
        libc::SYS_getpeername,
        libc::SYS_socketpair,
    ];
    #[cfg(target_arch = "x86_64")]
    v.extend([
        libc::SYS_open,
        libc::SYS_stat,
        libc::SYS_lstat,
        libc::SYS_access,
        libc::SYS_readlink,
        libc::SYS_getdents,
        libc::SYS_dup2,
        libc::SYS_pipe,
        libc::SYS_poll,
        libc::SYS_select,
        libc::SYS_epoll_wait,
        libc::SYS_epoll_create,
        libc::SYS_eventfd,
        libc::SYS_arch_prctl,
        libc::SYS_time,
    ]);
    v
}

/// Additional system calls for medium children (the network service).
fn network_syscalls() -> Vec<i64> {
    vec![
        libc::SYS_socket,
        libc::SYS_ioctl,
        libc::SYS_sendto,
        libc::SYS_connect,
        libc::SYS_bind,
        libc::SYS_listen,
        libc::SYS_accept4,
        libc::SYS_sendmmsg,
        libc::SYS_recvmmsg,
    ]
}

#[cfg(target_arch = "x86_64")]
const ARCH: Option<TargetArch> = Some(TargetArch::x86_64);
#[cfg(target_arch = "aarch64")]
const ARCH: Option<TargetArch> = Some(TargetArch::aarch64);
#[cfg(target_arch = "riscv64")]
const ARCH: Option<TargetArch> = Some(TargetArch::riscv64);
#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
)))]
const ARCH: Option<TargetArch> = None;

fn seccomp_program(level: Level) -> Result<Option<BpfProgram>, io::Error> {
    let Some(arch) = ARCH else {
        return Ok(None);
    };
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    for nr in base_syscalls() {
        rules.insert(nr, Vec::new());
    }
    // setpriority(PRIO_PROCESS, 0, nice): the calling thread's own nice
    // value only (background compilation threads lower theirs); never
    // another thread or process.
    let dword_eq = |index: u8, value: u64| {
        SeccompCondition::new(index, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, value)
            .map_err(os_err)
    };
    rules.insert(
        libc::SYS_setpriority,
        vec![
            SeccompRule::new(vec![
                dword_eq(0, libc::PRIO_PROCESS as u64)?,
                dword_eq(1, 0)?,
            ])
            .map_err(os_err)?,
        ],
    );
    match level {
        Level::Medium | Level::Gpu | Level::Device => {
            for nr in network_syscalls() {
                rules.insert(nr, Vec::new());
            }
        }
        Level::Strict => {
            let arg = |index: u8, value: u64| {
                SeccompCondition::new(index, SeccompCmpArgLen::Qword, SeccompCmpOp::Eq, value)
                    .and_then(|c| SeccompRule::new(vec![c]))
                    .map_err(os_err)
            };
            // ioctl: only the harmless terminal query and descriptor flags
            // (no TIOCSTI input injection into a terminal). The request
            // constants are `c_ulong` or `c_int` depending on the libc.
            #[allow(clippy::unnecessary_cast)]
            rules.insert(
                libc::SYS_ioctl,
                vec![
                    arg(1, libc::TCGETS as u64)?,
                    arg(1, libc::FIONBIO as u64)?,
                    arg(1, libc::FIOCLEX as u64)?,
                    arg(1, libc::FIONCLEX as u64)?,
                ],
            );
            // sendto: only on connected sockets (no destination address), so
            // no datagrams to other local services.
            rules.insert(libc::SYS_sendto, vec![arg(4, 0)?]);
            // socket(AF_UNIX, ...) only.
            let unix_only = SeccompCondition::new(
                0,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::Eq,
                libc::AF_UNIX as u64,
            )
            .map_err(os_err)?;
            rules.insert(
                libc::SYS_socket,
                vec![SeccompRule::new(vec![unix_only]).map_err(os_err)?],
            );
        }
    }
    let mismatch = if env_flag(SECCOMP_LOG_ENV) {
        SeccompAction::Log
    } else {
        SeccompAction::Errno(libc::EPERM as u32)
    };
    let filter = SeccompFilter::new(rules, mismatch, SeccompAction::Allow, arch).map_err(os_err)?;
    let program: BpfProgram = filter.try_into().map_err(os_err)?;
    Ok(Some(program))
}

pub(crate) fn lockdown(level: Level) -> io::Result<Applied> {
    // SAFETY: prctl(PR_SET_NO_NEW_PRIVS, 1) only affects this process's
    // ability to gain privileges through execve.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut skipped = Vec::new();
    let namespaces = namespaces(level, env_flag(FORCE_NO_USERNS_ENV)).unwrap_or_else(|why| {
        skipped.push(format!("namespaces ({why})"));
        false
    });
    let filesystem = match landlock(level) {
        Ok(LandlockStatus::Full) => true,
        Ok(LandlockStatus::Partial) => {
            skipped.push("part of landlock (rights this kernel lacks)".to_owned());
            true
        }
        Ok(LandlockStatus::NotEnforced) => {
            skipped.push("landlock (not supported by this kernel)".to_owned());
            false
        }
        Err(e) => {
            skipped.push(format!("landlock ({e})"));
            false
        }
    };
    let syscalls = match seccomp_program(level)? {
        Some(program) => {
            seccompiler::apply_filter_all_threads(&program).map_err(os_err)?;
            true
        }
        None => false,
    };
    Ok(Applied {
        namespaces,
        filesystem,
        syscalls,
        syscalls_log_only: syscalls && env_flag(SECCOMP_LOG_ENV),
        skipped,
    })
}
