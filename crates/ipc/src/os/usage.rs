//! Resource usage of a process (the browser's task manager, UI-051): CPU
//! time and memory, read by the browser for its own process and its
//! children.
//!
//! - Windows: `GetProcessTimes` and `K32GetProcessMemoryInfo` on a handle
//!   opened with `PROCESS_QUERY_LIMITED_INFORMATION` (the FFI is in
//!   `windows.rs`). Private memory is the commit charge (`PrivateUsage`,
//!   what Task Manager calls "commit size" and `Get-Process` reports as
//!   `PrivateMemorySize64`).
//! - Linux: `/proc/<pid>/stat` (user + system time in clock ticks) and
//!   `/proc/<pid>/status` (`RssAnon` as private memory, `VmRSS` as the
//!   working set).
//! - Other systems: not implemented (`None`).

use std::time::Duration;

/// CPU time and memory of one process at one moment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProcessUsage {
    /// User plus kernel CPU time since the process started (all threads).
    pub cpu_time: Duration,
    /// Private memory: committed bytes no other process shares (Windows),
    /// resident anonymous memory (Linux).
    pub private_bytes: u64,
    /// Resident memory (working set / RSS), shared pages included.
    pub working_set: u64,
}

/// The usage of process `pid` now, or `None` if it does not exist (any
/// more, or a zombie on Linux), cannot be queried, or the platform is not
/// supported.
pub fn process_usage(pid: u32) -> Option<ProcessUsage> {
    if pid == 0 {
        return None;
    }
    platform_usage(pid)
}

#[cfg(windows)]
fn platform_usage(pid: u32) -> Option<ProcessUsage> {
    super::windows::process_usage(pid)
}

#[cfg(target_os = "linux")]
fn platform_usage(pid: u32) -> Option<ProcessUsage> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let ticks = parse_stat_ticks(&stat)?;
    let hz = super::unix::clock_ticks_per_second().max(1);
    let (private_bytes, working_set) = parse_status_memory(&status);
    Some(ProcessUsage {
        cpu_time: ticks_to_duration(ticks, hz),
        private_bytes,
        working_set,
    })
}

#[cfg(not(any(windows, target_os = "linux")))]
fn platform_usage(_pid: u32) -> Option<ProcessUsage> {
    // macOS and the BSDs: not implemented yet (proc_pidinfo / kvm).
    None
}

/// `utime + stime` (clock ticks) from a `/proc/<pid>/stat` line. The
/// command name (field 2) may contain spaces and parentheses, so fields
/// are counted after its last `)`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_stat_ticks(stat: &str) -> Option<u64> {
    let (_, rest) = stat.rsplit_once(')')?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // After the name: state(3) ppid(4) ... utime(14) stime(15); `rest`
    // starts at field 3. A zombie (Z, or X while it is reaped) has exited:
    // it only waits for its parent to collect the status, and a renderer
    // the browser killed may stay one until its handle is joined.
    if matches!(fields.first(), Some(&("Z" | "X"))) {
        return None;
    }
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(utime + stime)
}

/// `(private, resident)` bytes from `/proc/<pid>/status` (`RssAnon`,
/// `VmRSS`; 0 when missing, e.g. for kernel threads).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_status_memory(status: &str) -> (u64, u64) {
    let kib = |key: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
            .unwrap_or(0)
            * 1024
    };
    (kib("RssAnon:"), kib("VmRSS:"))
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn ticks_to_duration(ticks: u64, hz: u64) -> Duration {
    Duration::from_secs(ticks / hz) + Duration::from_nanos((ticks % hz) * 1_000_000_000 / hz)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat() {
        // The name contains a space and a parenthesis.
        let line = "1234 (rust omium) x) S 1 1234 1234 0 -1 4194560 1000 0 0 0 250 75 0 0 20 0 9 0 100 0 0";
        assert_eq!(parse_stat_ticks(line), Some(325));
        assert_eq!(parse_stat_ticks("1 (x) S 1"), None);
        assert_eq!(parse_stat_ticks("garbage"), None);
        let zombie =
            "1234 (rustomium) Z 1 1234 1234 0 -1 4194560 1000 0 0 0 250 75 0 0 20 0 1 0 100 0 0";
        assert_eq!(parse_stat_ticks(zombie), None);
    }

    #[test]
    fn parses_proc_status() {
        let status =
            "Name:\trustomium\nVmRSS:\t  20480 kB\nRssAnon:\t   8192 kB\nRssFile:\t 12288 kB\n";
        assert_eq!(parse_status_memory(status), (8192 * 1024, 20480 * 1024));
        assert_eq!(parse_status_memory("Name:\tkthreadd\n"), (0, 0));
    }

    #[test]
    fn converts_ticks() {
        assert_eq!(ticks_to_duration(250, 100), Duration::from_millis(2500));
        assert_eq!(ticks_to_duration(1, 3), Duration::from_nanos(333_333_333));
    }

    #[test]
    fn this_process_has_usage() {
        let me = std::process::id();
        if cfg!(any(windows, target_os = "linux")) {
            // Burn CPU until the OS counts some (Windows counts CPU time in
            // ~15.6 ms ticks, so a fixed short loop can still read zero).
            let start = std::time::Instant::now();
            let mut x = 0u64;
            let u = loop {
                for i in 0..1_000_000u64 {
                    x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(i));
                }
                let u = process_usage(me).expect("usage of this process");
                if u.cpu_time > Duration::ZERO || start.elapsed() > Duration::from_secs(5) {
                    break u;
                }
            };
            assert!(u.working_set > 1024 * 1024, "{u:?}");
            assert!(u.private_bytes > 0, "{u:?}");
            assert!(u.cpu_time > Duration::ZERO, "{u:?}");
        } else {
            assert_eq!(process_usage(me), None);
        }
        assert_eq!(process_usage(0), None);
    }
}

/// Opts this process out of execution-speed power throttling (Windows
/// EcoQoS, which the system applies to background processes and can slow a
/// benchmark child by ~40 %). Answers whether throttling is now off;
/// `false` on other platforms (nothing to turn off).
pub fn disable_power_throttling() -> bool {
    #[cfg(windows)]
    {
        super::windows::disable_power_throttling()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Installed physical memory in bytes, if the platform says (Windows:
/// `GetPerformanceInfo`; Linux: `MemTotal` of `/proc/meminfo`; others:
/// `None`). The browser sizes its renderer process budget by it.
pub fn physical_memory() -> Option<u64> {
    platform_physical_memory()
}

#[cfg(windows)]
fn platform_physical_memory() -> Option<u64> {
    super::windows::physical_memory()
}

#[cfg(target_os = "linux")]
fn platform_physical_memory() -> Option<u64> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kib: u64 = info
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    kib.checked_mul(1024)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn platform_physical_memory() -> Option<u64> {
    None
}

#[cfg(all(test, any(windows, target_os = "linux")))]
mod physical_tests {
    #[test]
    fn physical_memory_is_known() {
        let bytes = super::physical_memory().expect("physical memory");
        assert!(bytes >= 256 << 20, "{bytes}");
    }
}
