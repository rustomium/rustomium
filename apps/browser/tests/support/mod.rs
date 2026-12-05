//! Running the `rustomium` binary from integration tests with bounded
//! waits: a browser that never exits, or a process that inherited its
//! output pipes and keeps them open, fails the test with what it printed
//! instead of hanging the whole test run.

use std::io::Read;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// The `rustomium` binary, keeping its per-user files (default profile,
/// logs, the GPU crash guard's status, the codec probe) in the target
/// directory instead of the user's `%LOCALAPPDATA%\rustOmium`.
pub(crate) fn browser() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustomium"));
    cmd.env(
        "RUSTOMIUM_DATA_DIR",
        std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("harness-data"),
    );
    cmd
}

/// What a bounded run produced.
pub(crate) struct Output {
    pub(crate) status: ExitStatus,
    #[allow(dead_code)] // not every test reads it
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

/// How long the output pipes may stay open once the process has exited
/// (only another process holding them keeps them open).
const PIPE_GRACE: Duration = Duration::from_secs(10);

/// Runs `cmd` (stdin closed, output captured) and waits at most `limit`
/// for it to exit; panics, after killing it, if it does not.
pub(crate) fn run(cmd: &mut Command, limit: Duration) -> Output {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run rustomium");
    let reader = |mut pipe: Box<dyn Read + Send>| {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
        rx
    };
    let stdout = reader(Box::new(child.stdout.take().expect("stdout")));
    let stderr = reader(Box::new(child.stderr.take().expect("stderr")));
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait for rustomium") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let err = stderr.recv_timeout(PIPE_GRACE).unwrap_or_default();
            panic!(
                "rustomium did not exit within {limit:?} (killed); stderr:\n{}",
                String::from_utf8_lossy(&err)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let collect = |rx: mpsc::Receiver<Vec<u8>>, name: &str| {
        rx.recv_timeout(PIPE_GRACE).unwrap_or_else(|_| {
            panic!(
                "rustomium exited ({status}) but its {name} stayed open for {PIPE_GRACE:?}: \
                 another process inherited the pipe"
            )
        })
    };
    Output {
        status,
        stdout: collect(stdout, "stdout"),
        stderr: collect(stderr, "stderr"),
    }
}
