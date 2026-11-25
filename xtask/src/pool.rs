//! Crash-isolated parallel execution of test jobs in worker processes.
//!
//! A runner that is too large to trust in one process (`cargo xtask wpt`,
//! `cargo xtask reftest`) starts one worker process per core (the xtask
//! executable itself, with `--worker`; `XTASK_JOBS` overrides the count),
//! sends each worker one job at a time as a JSON line on its stdin, and reads
//! the result back from its stdout. Consecutive jobs are handed out in
//! chunks, so a worker sees neighbouring tests (which share references and
//! support files it may cache).
//!
//! What this isolates:
//!
//! - **Aborts** (stack overflow, `abort()`, out of memory): the worker dies,
//!   the job it was running is reported as [`JobResult::Died`] with the exit
//!   status and the end of its stderr, and a fresh worker takes over the rest
//!   of its chunk.
//! - **Hangs** in native code, which no step budget or interrupt can stop:
//!   a job that runs past its hard deadline is reported as
//!   [`JobResult::Killed`] and its worker is killed and replaced.
//! - **Panics** are caught inside the worker ([`serve`]), with the panic
//!   location, and do not cost a process.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Prefix of a result line on a worker's stdout (other output is ignored).
const MARK: &str = "\u{1}XTASK-RESULT ";

/// Bytes of a worker's stderr kept for crash reports.
const STDERR_TAIL: usize = 4096;

/// How one job ended.
#[derive(Debug)]
pub(crate) enum JobResult {
    /// The worker's answer.
    Done(Value),
    /// The worker process died while running the job.
    Died(String),
    /// The job ran past its hard deadline; its worker was killed.
    Killed(String),
}

/// Number of worker processes: `XTASK_JOBS`, else the number of cores.
pub(crate) fn worker_count() -> usize {
    std::env::var("XTASK_JOBS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()))
}

enum Event {
    Line(String),
    Eof,
}

struct Worker {
    child: Child,
    stdin: Option<ChildStdin>,
    /// Incremented on every respawn; events of earlier processes are stale.
    generation: u64,
    stderr: Arc<Mutex<VecDeque<u8>>>,
    /// The job being run and when it was sent.
    current: Option<(usize, Instant)>,
    /// Jobs of this worker's chunk not yet sent.
    queue: VecDeque<usize>,
    finished: bool,
}

/// Runs `jobs` in `workers` worker processes started as `<current exe>
/// <worker_args>` (which must call [`serve`]). `deadline(i)` is the hard
/// time limit of job `i`; `label(i)` names it in progress and crash
/// messages. Results are in job order.
pub(crate) fn run(
    worker_args: &[String],
    jobs: &[Value],
    workers: usize,
    chunk: usize,
    deadline: &dyn Fn(usize) -> Duration,
    label: &dyn Fn(usize) -> String,
) -> Vec<JobResult> {
    let mut results: Vec<Option<JobResult>> = (0..jobs.len()).map(|_| None).collect();
    if jobs.is_empty() {
        return Vec::new();
    }
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            let msg = format!("cannot find the xtask executable: {e}");
            return jobs.iter().map(|_| JobResult::Died(msg.clone())).collect();
        }
    };
    let chunk = chunk.max(1);
    let mut chunks: VecDeque<VecDeque<usize>> = (0..jobs.len())
        .collect::<Vec<_>>()
        .chunks(chunk)
        .map(|c| c.iter().copied().collect())
        .collect();
    let (tx, rx) = mpsc::channel::<(usize, u64, Event)>();
    let forward_stderr = [
        "WPT_LOG",
        "WPT_TRACE_JOBS",
        "XTASK_WORKER_STDERR",
        "XTASK_PANIC_BACKTRACE",
    ]
    .iter()
    .any(|v| std::env::var_os(v).is_some());

    let spawn = |slot: usize, generation: u64| -> Result<Worker, String> {
        let mut child = Command::new(&exe)
            .args(worker_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot start worker process: {e}"))?;
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr_pipe = child.stderr.take().expect("piped stderr");
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let text = String::from_utf8_lossy(&line).into_owned();
                        if tx.send((slot, generation, Event::Line(text))).is_err() {
                            return;
                        }
                    }
                }
            }
            let _ = tx.send((slot, generation, Event::Eof));
        });
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let tail2 = tail.clone();
        std::thread::spawn(move || {
            let mut pipe = stderr_pipe;
            let mut buf = [0u8; 4096];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if forward_stderr {
                            let _ = std::io::stderr().write_all(&buf[..n]);
                        }
                        let mut t = tail2
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        t.extend(&buf[..n]);
                        while t.len() > STDERR_TAIL {
                            t.pop_front();
                        }
                    }
                }
            }
        });
        let stdin = child.stdin.take();
        Ok(Worker {
            child,
            stdin,
            generation,
            stderr: tail,
            current: None,
            queue: VecDeque::new(),
            finished: false,
        })
    };

    // Sends the next job to worker `w`, taking a new chunk when its own is
    // done; closes its stdin (the worker then exits) when no work is left.
    let dispatch = |w: &mut Worker, chunks: &mut VecDeque<VecDeque<usize>>| {
        if w.queue.is_empty()
            && let Some(c) = chunks.pop_front()
        {
            w.queue = c;
        }
        let Some(i) = w.queue.pop_front() else {
            w.stdin = None;
            w.finished = true;
            return;
        };
        let line = json!({ "i": i, "job": jobs[i] }).to_string() + "\n";
        w.current = Some((i, Instant::now()));
        if let Some(stdin) = w.stdin.as_mut() {
            // A failed write means the worker died; its EOF reports that.
            let _ = stdin
                .write_all(line.as_bytes())
                .and_then(|()| stdin.flush());
        }
    };

    let count = workers.clamp(1, chunks.len());
    let mut pool: Vec<Worker> = Vec::with_capacity(count);
    for slot in 0..count {
        match spawn(slot, 0) {
            Ok(mut w) => {
                dispatch(&mut w, &mut chunks);
                pool.push(w);
            }
            Err(e) => {
                eprintln!("xtask: {e}");
                return jobs.iter().map(|_| JobResult::Died(e.clone())).collect();
            }
        }
    }

    let tail_of = |w: &Worker| -> String {
        let t = w
            .stderr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bytes: Vec<u8> = t.iter().copied().collect();
        let text = String::from_utf8_lossy(&bytes);
        let text = text.trim();
        // The last few lines say why the process died.
        let lines: Vec<&str> = text.lines().rev().take(6).collect();
        lines.into_iter().rev().collect::<Vec<_>>().join(" | ")
    };

    let started = Instant::now();
    let mut done = 0usize;
    let mut last_progress = Instant::now();
    let (mut died, mut killed) = (0usize, 0usize);
    while pool.iter().any(|w| !w.finished || w.current.is_some()) {
        let event = rx.recv_timeout(Duration::from_millis(500));
        if let Ok((slot, generation, event)) = event {
            let w = &mut pool[slot];
            if generation != w.generation {
                continue;
            }
            match event {
                Event::Line(text) => {
                    let Some(pos) = text.find(MARK) else { continue };
                    let Ok(v) = serde_json::from_str::<Value>(text[pos + MARK.len()..].trim())
                    else {
                        continue;
                    };
                    let i = v["i"].as_u64().map_or(usize::MAX, |i| i as usize);
                    if w.current.is_some_and(|(c, _)| c == i) {
                        results[i] = Some(JobResult::Done(v["result"].clone()));
                        done += 1;
                        w.current = None;
                        if v["exit"].as_bool() == Some(true) {
                            // The worker exits (e.g. a runaway thread is
                            // left behind); a fresh one continues.
                            let _ = w.child.wait();
                            respawn(&spawn, &mut pool, slot, &mut chunks, &dispatch);
                        } else {
                            dispatch(w, &mut chunks);
                        }
                    }
                }
                Event::Eof => {
                    let status = w
                        .child
                        .wait()
                        .map_or_else(|e| format!("cannot wait: {e}"), |s| describe_status(&s));
                    if let Some((i, _)) = w.current.take() {
                        let msg = format!(
                            "worker process died ({status}) while running {}; stderr: {}",
                            label(i),
                            tail_of(w)
                        );
                        eprintln!("xtask: CRASH {}: {status}", label(i));
                        results[i] = Some(JobResult::Died(msg));
                        done += 1;
                        died += 1;
                        respawn(&spawn, &mut pool, slot, &mut chunks, &dispatch);
                    } else if !w.finished {
                        // Died between jobs: carry on with a new process.
                        respawn(&spawn, &mut pool, slot, &mut chunks, &dispatch);
                    }
                }
            }
        }
        // Hard deadlines.
        for slot in 0..pool.len() {
            let Some((i, since)) = pool[slot].current else {
                continue;
            };
            let limit = deadline(i);
            if since.elapsed() < limit {
                continue;
            }
            let w = &mut pool[slot];
            let _ = w.child.kill();
            let _ = w.child.wait();
            w.current = None;
            eprintln!(
                "xtask: HUNG  {} (killed after {}s)",
                label(i),
                limit.as_secs()
            );
            results[i] = Some(JobResult::Killed(format!(
                "hung: no result after {}s, worker process killed",
                limit.as_secs()
            )));
            done += 1;
            killed += 1;
            respawn(&spawn, &mut pool, slot, &mut chunks, &dispatch);
        }
        if last_progress.elapsed() >= Duration::from_secs(30) {
            last_progress = Instant::now();
            eprintln!(
                "xtask: {done}/{} jobs done ({:.0}s)",
                jobs.len(),
                started.elapsed().as_secs_f64()
            );
        }
    }
    if died + killed > 0 {
        eprintln!(
            "xtask: {died} job(s) crashed their worker process, {killed} hung and were killed"
        );
    }
    results
        .into_iter()
        .enumerate()
        .map(|(i, r)| {
            r.unwrap_or_else(|| JobResult::Died(format!("{}: no result (lost job)", label(i))))
        })
        .collect()
}

/// Replaces worker `slot` by a fresh process that continues its chunk.
fn respawn(
    spawn: &dyn Fn(usize, u64) -> Result<Worker, String>,
    pool: &mut [Worker],
    slot: usize,
    chunks: &mut VecDeque<VecDeque<usize>>,
    dispatch: &dyn Fn(&mut Worker, &mut VecDeque<VecDeque<usize>>),
) {
    let old = &mut pool[slot];
    let queue = std::mem::take(&mut old.queue);
    let generation = old.generation + 1;
    if queue.is_empty() && chunks.is_empty() {
        old.finished = true;
        old.stdin = None;
        return;
    }
    match spawn(slot, generation) {
        Ok(mut w) => {
            w.queue = queue;
            dispatch(&mut w, chunks);
            pool[slot] = w;
        }
        Err(e) => {
            // Give the work back; the other workers take it.
            eprintln!("xtask: {e}");
            if !queue.is_empty() {
                chunks.push_front(queue);
            }
            old.finished = true;
            old.stdin = None;
            old.generation = generation;
        }
    }
}

fn describe_status(status: &std::process::ExitStatus) -> String {
    match status.code() {
        // NTSTATUS codes of common crashes.
        Some(c) if c as u32 == 0xC000_00FD => "stack overflow (0xC00000FD)".to_owned(),
        Some(c) if c as u32 == 0xC000_0005 => "access violation (0xC0000005)".to_owned(),
        Some(c) if c as u32 == 0xC000_0409 => "abort / fail-fast (0xC0000409)".to_owned(),
        Some(c) if c as u32 == 0xC000_0017 => "out of memory (0xC0000017)".to_owned(),
        Some(c) if !(0..=255).contains(&c) => format!("exit code {:#010X}", c as u32),
        Some(c) => format!("exit code {c}"),
        None => status.to_string(),
    }
}

thread_local! {
    /// The message and location of the last panic on this thread.
    static LAST_PANIC: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The message and location of the last panic on this thread, if
/// [`serve`]'s panic hook recorded one (forgetting it).
pub(crate) fn take_last_panic() -> Option<String> {
    LAST_PANIC.with(|p| p.borrow_mut().take())
}

/// The worker side: reads jobs from stdin and answers each with
/// `handler(job)` on stdout, on a thread with a large stack. A panic in the
/// handler is answered with `on_panic(job, "<message> at <file:line>")`.
/// The handler returns its result and whether the worker should exit after
/// answering (e.g. a test thread could not be stopped).
pub(crate) fn serve(
    handler: impl Fn(&Value) -> (Value, bool) + Send + 'static,
    on_panic: impl Fn(&Value, String) -> Value + Send + 'static,
) -> std::process::ExitCode {
    std::panic::set_hook(Box::new(|info| {
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panic with non-string payload".into());
        let at = info
            .location()
            .map(|l| format!(" at {}:{}", l.file(), l.line()))
            .unwrap_or_default();
        // `XTASK_PANIC_BACKTRACE=1` (with `XTASK_WORKER_STDERR=1`): where
        // the panic came from.
        if std::env::var_os("XTASK_PANIC_BACKTRACE").is_some() {
            eprintln!(
                "{msg}{at}
{}",
                std::backtrace::Backtrace::force_capture()
            );
        }
        LAST_PANIC.with(|p| *p.borrow_mut() = Some(format!("{msg}{at}")));
    }));
    let worker = std::thread::Builder::new()
        .name("xtask worker".into())
        // Generous stack: engines under test recurse deeply.
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            let stdin = std::io::stdin();
            for line in stdin.lock().lines() {
                let Ok(line) = line else { break };
                let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let job = &msg["job"];
                LAST_PANIC.with(|p| p.borrow_mut().take());
                let (result, exit) =
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(job))) {
                        Ok(r) => r,
                        Err(payload) => {
                            let msg =
                                LAST_PANIC
                                    .with(|p| p.borrow_mut().take())
                                    .unwrap_or_else(|| {
                                        payload
                                            .downcast_ref::<&str>()
                                            .map(|s| (*s).to_owned())
                                            .or_else(|| payload.downcast_ref::<String>().cloned())
                                            .unwrap_or_else(|| "panic".into())
                                    });
                            (on_panic(job, msg), false)
                        }
                    };
                let out = json!({ "i": msg["i"], "result": result, "exit": exit });
                let mut stdout = std::io::stdout().lock();
                let ok = writeln!(stdout, "\n{MARK}{out}").and_then(|()| stdout.flush());
                if ok.is_err() || exit {
                    break;
                }
            }
        });
    match worker.map(|h| h.join()) {
        Ok(Ok(())) => std::process::ExitCode::SUCCESS,
        _ => std::process::ExitCode::FAILURE,
    }
}
