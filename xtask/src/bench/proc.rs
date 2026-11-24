//! Child processes: running with a timeout, killing whole process trees,
//! and memory snapshots of a process tree (Windows: CIM via PowerShell;
//! Linux: `/proc`).

use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

/// Result of [`run`].
#[derive(Debug)]
pub(crate) struct RunOutput {
    /// Exit code, `None` if killed (timeout) or terminated by a signal.
    pub(crate) code: Option<i32>,
    pub(crate) timed_out: bool,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    /// When the process was spawned.
    pub(crate) spawned_at: SystemTime,
    /// Spawn to exit.
    pub(crate) wall: Duration,
}

/// Runs `cmd` to completion or until `timeout` (then kills its tree).
pub(crate) fn run(cmd: &mut Command, timeout: Duration) -> Result<RunOutput, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let spawned_at = SystemTime::now();
    let start = Instant::now();
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot run {:?}: {e}", cmd.get_program()))?;
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let deadline = start + timeout;
    let (code, timed_out) = loop {
        match child.try_wait() {
            Ok(Some(status)) => break (status.code(), false),
            Ok(None) if Instant::now() >= deadline => {
                kill_tree(&mut child);
                break (None, true);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            Err(e) => return Err(format!("wait failed: {e}")),
        }
    };
    let wall = start.elapsed();
    Ok(RunOutput {
        code,
        timed_out,
        stdout: out.recv_timeout(Duration::from_secs(5)).unwrap_or_default(),
        stderr: err.recv_timeout(Duration::from_secs(5)).unwrap_or_default(),
        spawned_at,
        wall,
    })
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut s = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut s);
        }
        let _ = tx.send(String::from_utf8_lossy(&s).into_owned());
    });
    rx
}

/// Streams the lines of a pipe with their arrival time.
pub(crate) fn lines_with_time(
    pipe: impl Read + Send + 'static,
) -> mpsc::Receiver<(Instant, String)> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(pipe).lines() {
            let Ok(line) = line else { break };
            if tx.send((Instant::now(), line)).is_err() {
                break;
            }
        }
    });
    rx
}

/// Kills `child` and all its descendants.
pub(crate) fn kill_tree(child: &mut Child) {
    if cfg!(windows) {
        let _ = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Waits up to `timeout` for `child` to exit, then kills its tree.
pub(crate) fn wait_or_kill(child: &mut Child, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    kill_tree(child);
}

/// Memory of a process and all its descendants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MemSnapshot {
    pub(crate) processes: usize,
    /// Sum of current working sets (resident set sizes), bytes.
    pub(crate) working_set: u64,
    /// Sum of each process's peak working set (high-water mark), bytes.
    pub(crate) peak_working_set: u64,
    /// Sum of private (committed, unshared) memory, bytes (Windows:
    /// PrivatePageCount; Linux: RssAnon).
    pub(crate) private: u64,
}

/// Snapshots the memory of `pid`'s process tree.
pub(crate) fn snapshot_tree(pid: u32) -> Result<MemSnapshot, String> {
    if cfg!(windows) {
        snapshot_windows(pid)
    } else if cfg!(target_os = "linux") {
        snapshot_linux(pid)
    } else {
        Err("memory snapshots are implemented for Windows and Linux only".into())
    }
}

fn snapshot_windows(pid: u32) -> Result<MemSnapshot, String> {
    // Win32_Process: WorkingSetSize and PrivatePageCount are in bytes,
    // PeakWorkingSetSize in KiB.
    // A child must be younger than its parent (PIDs are reused).
    let script = format!(
        "$ErrorActionPreference='Stop';\
         $all=@(Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,WorkingSetSize,PeakWorkingSetSize,PrivatePageCount,CreationDate);\
         $root=$all | Where-Object {{ $_.ProcessId -eq {pid} }} | Select-Object -First 1;\
         if(-not $root){{ 'NONE'; exit }};\
         $tree=New-Object System.Collections.ArrayList; [void]$tree.Add($root); $i=0;\
         while($i -lt $tree.Count){{ $c=$tree[$i]; foreach($p in $all){{ if($p.ParentProcessId -eq $c.ProcessId -and $p.ProcessId -ne $c.ProcessId -and $p.CreationDate -ge $c.CreationDate){{ [void]$tree.Add($p) }} }}; $i++ }};\
         $ws=($tree | Measure-Object WorkingSetSize -Sum).Sum; $pk=($tree | Measure-Object PeakWorkingSetSize -Sum).Sum;\
         $pv=($tree | Measure-Object PrivatePageCount -Sum).Sum;\
         \"$($tree.Count) $ws $pk $pv\""
    );
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run powershell: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    parse_windows_snapshot(text.trim()).ok_or_else(|| {
        format!(
            "unexpected memory snapshot output {:?} {}",
            text.trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        )
    })
}

/// Parses `"<count> <ws bytes> <peak KiB> [<private bytes>]"`.
pub(crate) fn parse_windows_snapshot(text: &str) -> Option<MemSnapshot> {
    let mut it = text.split_whitespace().map(str::parse::<u64>);
    let (Some(Ok(n)), Some(Ok(ws)), Some(Ok(peak_kib))) = (it.next(), it.next(), it.next()) else {
        return None;
    };
    Some(MemSnapshot {
        processes: n as usize,
        working_set: ws,
        peak_working_set: peak_kib * 1024,
        private: it.next().and_then(Result::ok).unwrap_or(0),
    })
}

fn snapshot_linux(pid: u32) -> Result<MemSnapshot, String> {
    let mut parents = Vec::new();
    for entry in std::fs::read_dir("/proc")
        .map_err(|e| e.to_string())?
        .flatten()
    {
        let Some(p) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{p}/stat")) else {
            continue;
        };
        // Field 4 (after the parenthesized command) is the parent PID.
        let ppid = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        parents.push((p, ppid));
    }
    let mut tree = vec![pid];
    let mut i = 0;
    while i < tree.len() {
        let cur = tree[i];
        tree.extend(parents.iter().filter(|(_, pp)| *pp == cur).map(|(p, _)| *p));
        i += 1;
    }
    let mut snap = MemSnapshot {
        processes: 0,
        working_set: 0,
        peak_working_set: 0,
        private: 0,
    };
    for p in tree {
        let Ok(status) = std::fs::read_to_string(format!("/proc/{p}/status")) else {
            continue;
        };
        let kib = |key: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(key))
                .and_then(|v| v.split_whitespace().next())
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0)
                * 1024
        };
        snap.processes += 1;
        snap.working_set += kib("VmRSS:");
        snap.peak_working_set += kib("VmHWM:");
        snap.private += kib("RssAnon:");
    }
    if snap.processes == 0 {
        return Err(format!("process {pid} not found"));
    }
    Ok(snap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_snapshot_line() {
        assert_eq!(
            parse_windows_snapshot("3 1048576 2048"),
            Some(MemSnapshot {
                processes: 3,
                working_set: 1_048_576,
                peak_working_set: 2_097_152,
                private: 0,
            })
        );
        assert_eq!(
            parse_windows_snapshot("2 10 1 4096").map(|s| s.private),
            Some(4096)
        );
        assert_eq!(parse_windows_snapshot("NONE"), None);
        assert_eq!(parse_windows_snapshot(""), None);
    }

    #[test]
    fn run_times_out_gracefully() {
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("powershell");
            c.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"]);
            c
        } else {
            let mut c = Command::new("sleep");
            c.arg("30");
            c
        };
        let out = run(&mut cmd, Duration::from_millis(300)).unwrap();
        assert!(out.timed_out);
        assert!(out.wall < Duration::from_secs(20));
        assert!(
            run(
                &mut Command::new("definitely-not-a-program-xyz"),
                Duration::from_secs(1)
            )
            .is_err()
        );
    }
}
