//! Media jobs of a realm (`MediaRecorder` recordings, WebCodecs codecs): they run in the
//! media process (never in the renderer), started through the embedder's
//! [`MediaJobs`] ([`crate::ViewHost::media_jobs`], or the worker
//! environment's), and their events come back on any thread as agent
//! messages ([`crate::workers::agent::AgentMessage::MediaJob`]) that
//! become tasks calling the realm's hook.

use std::sync::Arc;

use oxide_js::vm::{RealmId, Value, Vm};
pub use rustomium_media::jobs::{JobCommand, JobEvent};

use crate::state::env;

/// Takes a job's events (from any thread).
pub type JobSink = Arc<dyn Fn(JobEvent) + Send + Sync>;

/// The embedder's side of media jobs.
pub trait MediaJobs: Send + Sync + std::fmt::Debug {
    /// A new job whose events go to `sink`: its id (`None`: no more jobs).
    fn start(&self, sink: JobSink) -> Option<u64>;
    /// A command for job `job` ([`JobCommand::Close`] ends it: no more
    /// events).
    fn command(&self, job: u64, cmd: JobCommand);
}

/// A job of this environment: the realm and the hook its events call.
#[derive(Debug, Clone)]
pub(crate) struct JobEntry {
    realm: RealmId,
    hook: &'static str,
    /// Answers awaited (the agent cluster counts as busy meanwhile, so a
    /// test runner on virtual time waits for them).
    pending: u32,
    /// The cluster counts as busy while the job runs (a recording: its
    /// data comes on its own).
    held: bool,
}

/// The media jobs of the calling realm's embedder.
pub(crate) fn host_jobs(vm: &Vm) -> Option<Arc<dyn MediaJobs>> {
    crate::view::host_of(vm)?.media_jobs()
}

/// Starts a job for the current realm whose events call its realm hook
/// `hook` with `(job, kind, ...)`; `hold`: the agent cluster counts as
/// busy until it ends. Returns the job id.
pub(crate) fn start(vm: &mut Vm, hook: &'static str, hold: bool) -> Option<u64> {
    let jobs = host_jobs(vm)?;
    let agent = crate::workers::agent(vm)?;
    let inbox = agent.inbox.clone();
    let job_cell = Arc::new(std::sync::OnceLock::<u64>::new());
    let cell = job_cell.clone();
    let sink: JobSink = Arc::new(move |event| {
        if let Some(&job) = cell.get() {
            inbox.push(crate::workers::agent::AgentMessage::MediaJob { job, event });
        }
    });
    let job = jobs.start(sink)?;
    let _ = job_cell.set(job);
    let realm = vm.realm;
    env(vm).state.borrow_mut().media_jobs.insert(
        job,
        JobEntry {
            realm,
            hook,
            pending: 0,
            held: hold,
        },
    );
    if hold && let Some(a) = crate::workers::agent(vm) {
        a.cluster().add_busy();
    }
    Some(job)
}

/// An answer of job `job` is awaited (see [`JobEntry`]).
pub(crate) fn expect(vm: &Vm, job: u64) {
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    let Some(e) = st.media_jobs.get_mut(&job) else {
        return;
    };
    e.pending += 1;
    drop(st);
    if let Some(a) = crate::workers::agent(vm) {
        a.cluster().add_busy();
    }
}

fn release(vm: &Vm, pending: u32) {
    if let Some(a) = crate::workers::agent(vm) {
        let c = a.cluster();
        for _ in 0..pending {
            c.remove_busy();
        }
    }
}

/// Sends a command to job `job` of this environment.
pub(crate) fn command(vm: &Vm, job: u64, cmd: JobCommand) {
    if !env(vm).state.borrow().media_jobs.contains_key(&job) {
        return;
    }
    if let Some(jobs) = host_jobs(vm) {
        jobs.command(job, cmd);
    }
}

/// Ends job `job` (no more events).
pub(crate) fn close(vm: &Vm, job: u64) {
    let Some(e) = env(vm).state.borrow_mut().media_jobs.remove(&job) else {
        return;
    };
    release(vm, e.pending + u32::from(e.held));
    if let Some(jobs) = host_jobs(vm) {
        jobs.command(job, JobCommand::Close);
    }
}

/// Whether this environment has media jobs running or feeds media-process
/// sources (canvas capture): the WPT runner keeps to real time meanwhile,
/// as recordings and RTP senders do.
pub fn active(env: &crate::Env) -> bool {
    env.state
        .try_borrow()
        .is_ok_and(|st| !st.media_jobs.is_empty() || st.pushed_sources > 0)
}

/// Ends the jobs of a discarded realm.
pub(crate) fn discard_realm(vm: &Vm, realm: RealmId) {
    let (gone, pending) = {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        let ids: Vec<u64> = st
            .media_jobs
            .iter()
            .filter(|(_, e)| e.realm == realm)
            .map(|(id, _)| *id)
            .collect();
        let mut pending = 0;
        for id in &ids {
            pending += st
                .media_jobs
                .remove(id)
                .map_or(0, |e| e.pending + u32::from(e.held));
        }
        (ids, pending)
    };
    release(vm, pending);
    if let Some(jobs) = host_jobs(vm) {
        for job in gone {
            jobs.command(job, JobCommand::Close);
        }
    }
}

/// Delivers an event of job `job` (a task): calls its realm's hook with
/// `(job, 'started')`, `(job, 'data', ArrayBuffer, timecode, last)` or
/// `(job, 'error', name, message)`.
pub(crate) fn deliver(vm: &mut Vm, job: u64, event: JobEvent) {
    let entry = {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        let Some(e) = st.media_jobs.get_mut(&job) else {
            return;
        };
        let answered = e.pending > 0 && event.is_answer();
        if answered {
            e.pending -= 1;
        }
        let entry = e.clone();
        drop(st);
        if answered {
            release(vm, 1);
        }
        entry
    };
    let Some(hook) = crate::frames::realm_hook(vm, entry.realm, entry.hook) else {
        return;
    };
    let id = Value::Number(job as f64);
    let args = match event {
        JobEvent::RecordStarted => vec![id, Value::str("started")],
        JobEvent::Data {
            bytes,
            timecode_ms,
            last,
        } => {
            let buffer = crate::new_array_buffer(vm, bytes);
            vec![
                id,
                Value::str("data"),
                buffer,
                Value::Number(timecode_ms),
                Value::Bool(last),
            ]
        }
        JobEvent::Error { name, message } => vec![
            id,
            Value::str("error"),
            Value::str(&name),
            Value::str(&message),
        ],
        JobEvent::Picture {
            width,
            height,
            format,
            data,
            timestamp,
            cicp,
        } => {
            let buffer = crate::new_array_buffer(vm, data);
            vec![
                id,
                Value::str("picture"),
                buffer,
                Value::Number(f64::from(width)),
                Value::Number(f64::from(height)),
                Value::str(&format),
                Value::Number(timestamp as f64),
                Value::Number(f64::from(cicp[0])),
                Value::Number(f64::from(cicp[1])),
                Value::Number(f64::from(cicp[2])),
                Value::Number(f64::from(cicp[3])),
            ]
        }
        JobEvent::Audio {
            samples,
            rate,
            channels,
            timestamp,
        } => {
            let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
            let buffer = crate::new_array_buffer(vm, bytes);
            vec![
                id,
                Value::str("audio"),
                buffer,
                Value::Number(f64::from(rate)),
                Value::Number(f64::from(channels)),
                Value::Number(timestamp as f64),
            ]
        }
        JobEvent::Chunk {
            data,
            key,
            timestamp,
            duration,
            description,
        } => {
            let buffer = crate::new_array_buffer(vm, data);
            let description = match description {
                Some(d) => crate::new_array_buffer(vm, d),
                None => Value::Null,
            };
            vec![
                id,
                Value::str("chunk"),
                buffer,
                Value::Bool(key),
                Value::Number(timestamp as f64),
                Value::Number(duration as f64),
                description,
            ]
        }
        JobEvent::Done => vec![id, Value::str("done")],
        JobEvent::Flushed { id: flush } => {
            vec![id, Value::str("flushed"), Value::Number(flush as f64)]
        }
    };
    let saved = vm.realm;
    vm.realm = entry.realm;
    if let Err(t) = vm.call(&hook, Value::Undefined, &args) {
        let _ = crate::dom::events::report_exception(vm, t);
    }
    let _ = vm.run_jobs();
    vm.realm = saved;
}

/// Registers the realm hook `name` (`N.jobHook(name, fn)` of a prelude).
pub(crate) fn set_hook(vm: &mut Vm, name: &str, f: Value) {
    let realm = vm.realm;
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    st.realm_hooks
        .retain(|(r, n, _)| !(*r == realm && n == name));
    st.realm_hooks.push((realm, name.to_owned(), f));
}
