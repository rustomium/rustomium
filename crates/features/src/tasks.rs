//! The browser's task manager (UI-051): `rustomium://tasks`, opened with
//! Shift+Esc, and its text form (`rustomium --task-snapshot`, the
//! `tasks` automation command).
//!
//! The browser describes its processes ([`ProcessInfo`]: which tabs and
//! frames a renderer hosts, which network connections are whose) and a
//! [`Sampler`] turns them, with the operating system's CPU and memory
//! figures ([`Measured`]) and the network service's byte counts
//! ([`NetBytes`]), into table [`Row`]s: CPU % (one core = 100), private
//! memory and working set, network bytes per second and in total, the
//! script heap and the frame rate. Rates come from the difference between
//! two samples, so the first sample of a process shows none.
//!
//! The page acts through `rustomium://tasks/...` URLs like the other
//! internal pages ([`parse_request`]): `end?pid=` ends a renderer or media
//! process, `focus?tab=` shows a tab. Web pages cannot navigate to
//! internal pages, so they cannot trigger these.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::pages::{encode_component, escape, query_param};

/// The URL of the task manager.
pub const TASKS_URL: &str = "rustomium://tasks/";

/// What a process does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProcessType {
    /// The browser process (UI; it also composites and drives the GPU
    /// unless a GPU process exists).
    Browser,
    /// A GPU / compositor process.
    Gpu,
    /// The network service.
    Network,
    /// A renderer (one site's documents and scripts).
    Renderer,
    /// A media process (decoders for one renderer).
    Media,
    /// Another utility process.
    Utility,
}

impl ProcessType {
    /// The name shown in the table.
    pub fn label(self) -> &'static str {
        match self {
            ProcessType::Browser => "Browser",
            ProcessType::Gpu => "GPU",
            ProcessType::Network => "Network",
            ProcessType::Renderer => "Renderer",
            ProcessType::Media => "Media",
            ProcessType::Utility => "Utility",
        }
    }
}

/// Identifies a process between samples: its OS process id, or (a
/// "process" that is a thread of the browser, `--single-process`) its kind
/// and an id the browser chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProcessKey {
    /// An OS process.
    Pid(u32),
    /// A thread of the browser process.
    Thread(ProcessType, u64),
}

/// A tab a process works for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskTab {
    /// The browser's tab id.
    pub id: u64,
    /// Its title (empty: none yet).
    pub title: String,
    /// Its committed URL.
    pub url: String,
}

impl TaskTab {
    /// The title, else the URL.
    fn name(&self) -> &str {
        if self.title.trim().is_empty() {
            &self.url
        } else {
            &self.title
        }
    }
}

/// Where a process's network bytes are found in [`NetBytes`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum NetSource {
    /// It has none.
    #[default]
    None,
    /// The bytes of these network service connections.
    Connections(Vec<u64>),
    /// Every connection's bytes (the network service itself).
    Total,
}

/// What the browser knows about one of its processes.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ProcessInfo {
    /// What it does.
    pub kind: Option<ProcessType>,
    /// Its OS process id (`None`: a thread of the browser).
    pub pid: Option<u32>,
    /// For threads: an id unique among the browser's threads of this kind.
    pub thread_id: u64,
    /// The tabs it works for (a media process: its renderer's tabs).
    pub tabs: Vec<TaskTab>,
    /// Origins of the documents in its pages' frames (renderers).
    pub frames: Vec<String>,
    /// Its network bytes.
    pub net: NetSource,
    /// Estimated script heap bytes (renderers that reported it).
    pub js_heap: Option<u64>,
    /// Frames presented so far (renderers), for the frame rate.
    pub frames_presented: Option<u64>,
    /// "End process" is offered (renderers and media processes that are
    /// OS processes; never the browser).
    pub can_end: bool,
}

impl ProcessInfo {
    /// A process of `kind`.
    pub fn new(kind: ProcessType, pid: Option<u32>) -> ProcessInfo {
        ProcessInfo {
            kind: Some(kind),
            pid,
            ..ProcessInfo::default()
        }
    }

    fn kind(&self) -> ProcessType {
        self.kind.unwrap_or(ProcessType::Utility)
    }

    /// Its identity between samples.
    pub fn key(&self) -> ProcessKey {
        match self.pid {
            Some(pid) => ProcessKey::Pid(pid),
            None => ProcessKey::Thread(self.kind(), self.thread_id),
        }
    }
}

/// The operating system's figures for one process (see
/// `rustomium_ipc::os::process_usage`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Measured {
    /// CPU time since the process started.
    pub cpu_time: Duration,
    /// Private memory.
    pub private_bytes: u64,
    /// Working set (resident memory).
    pub working_set: u64,
}

/// The network service's byte counts (received + sent).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetBytes {
    /// Every connection since the service started.
    pub total: u64,
    /// Open connections.
    pub by_connection: HashMap<u64, u64>,
}

/// One row of the table.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    /// What the process does.
    pub kind: ProcessType,
    /// Its OS process id (`None`: a thread of the browser).
    pub pid: Option<u32>,
    /// The task column: what it works for.
    pub task: String,
    /// The second line: sites and frames.
    pub detail: String,
    /// Its tabs.
    pub tabs: Vec<TaskTab>,
    /// Frame origins (renderers).
    pub frames: Vec<String>,
    /// CPU use since the previous sample, % of one core.
    pub cpu: Option<f64>,
    /// Private memory, bytes.
    pub private_bytes: Option<u64>,
    /// Working set, bytes.
    pub working_set: Option<u64>,
    /// Network bytes per second since the previous sample.
    pub net_rate: Option<f64>,
    /// Network bytes so far.
    pub net_total: Option<u64>,
    /// Script heap estimate, bytes.
    pub js_heap: Option<u64>,
    /// Frames per second since the previous sample.
    pub fps: Option<f64>,
    /// "End process" is offered.
    pub can_end: bool,
    #[serde(skip)]
    key: Option<ProcessKey>,
}

/// The highest figures a process reached while sampled.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Peak {
    /// What the process does.
    pub kind: ProcessType,
    /// Its OS process id.
    pub pid: Option<u32>,
    /// The task column of its last sample.
    pub task: String,
    /// Highest CPU %.
    pub cpu: f64,
    /// Highest private memory, bytes.
    pub private_bytes: u64,
    /// Highest working set, bytes.
    pub working_set: u64,
    /// Samples taken.
    pub samples: u64,
    /// Whether it was still running at the last sample.
    pub running: bool,
}

#[derive(Debug, Clone, Copy)]
struct Previous {
    at: Instant,
    cpu: Option<Duration>,
    net: Option<u64>,
    frames: Option<u64>,
}

/// CPU use between two samples: CPU time used over wall time, in % of one
/// core (a process keeping two cores busy shows 200).
pub fn cpu_percent(before: Duration, after: Duration, wall: Duration) -> Option<f64> {
    if wall.is_zero() {
        return None;
    }
    Some(after.saturating_sub(before).as_secs_f64() / wall.as_secs_f64() * 100.0)
}

/// A count's rate per second between two samples (a counter that went
/// back, such as a restarted service's, counts from zero).
pub fn per_second(before: u64, after: u64, wall: Duration) -> Option<f64> {
    if wall.is_zero() {
        return None;
    }
    let delta = if after >= before {
        after - before
    } else {
        after
    };
    Some(delta as f64 / wall.as_secs_f64())
}

/// Turns process descriptions into table rows, keeping what rates need
/// from one sample to the next, and the peaks.
#[derive(Debug, Default)]
pub struct Sampler {
    previous: HashMap<ProcessKey, Previous>,
    peaks: BTreeMap<ProcessKey, Peak>,
}

impl Sampler {
    /// A sampler with no history.
    pub fn new() -> Sampler {
        Sampler::default()
    }

    /// Samples `processes` at `now`: `usage` gives the OS figures of a
    /// process id, `net` the network service's byte counts (if it
    /// answered). Processes with the same id are merged (their tabs,
    /// frames and connections). Rows come in the default order (see
    /// [`sort_rows`]).
    pub fn sample(
        &mut self,
        now: Instant,
        processes: Vec<ProcessInfo>,
        usage: &mut dyn FnMut(u32) -> Option<Measured>,
        net: Option<&NetBytes>,
    ) -> Vec<Row> {
        let mut rows = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for p in merge(processes) {
            let key = p.key();
            seen.insert(key);
            let measured = p.pid.and_then(&mut *usage);
            let net_total = match (&p.net, net) {
                (NetSource::None, _) | (_, None) => None,
                (NetSource::Total, Some(n)) => Some(n.total),
                (NetSource::Connections(ids), Some(n)) => {
                    Some(ids.iter().filter_map(|c| n.by_connection.get(c)).sum())
                }
            };
            let prev = self.previous.get(&key).copied();
            let wall = prev.map(|p| now.saturating_duration_since(p.at));
            let cpu = match (prev.and_then(|p| p.cpu), measured, wall) {
                (Some(before), Some(m), Some(wall)) => cpu_percent(before, m.cpu_time, wall),
                _ => None,
            };
            let rate = |before: Option<u64>, after: Option<u64>| match (before, after, wall) {
                (Some(b), Some(a), Some(w)) => per_second(b, a, w),
                _ => None,
            };
            let net_rate = rate(prev.and_then(|p| p.net), net_total);
            let fps = rate(prev.and_then(|p| p.frames), p.frames_presented);
            self.previous.insert(
                key,
                Previous {
                    at: now,
                    cpu: measured.map(|m| m.cpu_time),
                    net: net_total,
                    frames: p.frames_presented,
                },
            );
            let kind = p.kind();
            let row = Row {
                kind,
                pid: p.pid,
                task: task_label(kind, &p.tabs),
                detail: detail(kind, &p.tabs, &p.frames),
                tabs: p.tabs,
                frames: p.frames,
                cpu,
                private_bytes: measured.map(|m| m.private_bytes),
                working_set: measured.map(|m| m.working_set),
                net_rate,
                net_total,
                js_heap: p.js_heap,
                fps,
                can_end: p.can_end && p.pid.is_some() && kind != ProcessType::Browser,
                key: Some(key),
            };
            let peak = self.peaks.entry(key).or_insert_with(|| Peak {
                kind,
                pid: row.pid,
                task: String::new(),
                cpu: 0.0,
                private_bytes: 0,
                working_set: 0,
                samples: 0,
                running: true,
            });
            peak.task.clone_from(&row.task);
            peak.cpu = peak.cpu.max(row.cpu.unwrap_or(0.0));
            peak.private_bytes = peak.private_bytes.max(row.private_bytes.unwrap_or(0));
            peak.working_set = peak.working_set.max(row.working_set.unwrap_or(0));
            peak.samples += 1;
            peak.running = true;
            rows.push(row);
        }
        // Processes that are gone start over if their id comes back.
        self.previous.retain(|k, _| seen.contains(k));
        for (k, peak) in &mut self.peaks {
            if !seen.contains(k) {
                peak.running = false;
            }
        }
        sort_rows(&mut rows, SortKey::Kind, false);
        rows
    }

    /// The peaks of every process sampled so far (running or not), in the
    /// default order.
    pub fn peaks(&self) -> Vec<Peak> {
        let mut out: Vec<Peak> = self.peaks.values().cloned().collect();
        out.sort_by_key(|a| (a.kind, a.pid));
        out
    }
}

/// Merges descriptions of the same process.
fn merge(processes: Vec<ProcessInfo>) -> Vec<ProcessInfo> {
    let mut out: Vec<ProcessInfo> = Vec::new();
    for p in processes {
        let Some(into) = out.iter_mut().find(|o| o.key() == p.key()) else {
            out.push(p);
            continue;
        };
        for t in p.tabs {
            if !into.tabs.iter().any(|x| x.id == t.id) {
                into.tabs.push(t);
            }
        }
        for f in p.frames {
            if !into.frames.contains(&f) {
                into.frames.push(f);
            }
        }
        into.net = match (std::mem::take(&mut into.net), p.net) {
            (NetSource::Total, _) | (_, NetSource::Total) => NetSource::Total,
            (NetSource::Connections(mut a), NetSource::Connections(b)) => {
                a.extend(b.into_iter().filter(|c| !a.contains(c)).collect::<Vec<_>>());
                NetSource::Connections(a)
            }
            (NetSource::None, n) | (n, NetSource::None) => n,
        };
        into.js_heap = match (into.js_heap, p.js_heap) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        into.frames_presented = match (into.frames_presented, p.frames_presented) {
            (Some(a), Some(b)) => Some(a + b),
            (a, b) => a.or(b),
        };
        into.can_end |= p.can_end;
    }
    out
}

/// The host of `url` (the site shown under a tab).
fn host(url: &str) -> Option<String> {
    let u = rustomium_url::Url::parse(url).ok()?;
    let h = u.hostname();
    if h.is_empty() {
        Some(u.scheme().to_owned())
    } else {
        Some(h)
    }
}

/// The task column of a process.
pub fn task_label(kind: ProcessType, tabs: &[TaskTab]) -> String {
    let names = || {
        tabs.iter()
            .map(|t| format!("Tab: {}", t.name()))
            .collect::<Vec<_>>()
            .join("; ")
    };
    match kind {
        ProcessType::Browser => "Browser".into(),
        ProcessType::Gpu => "GPU process".into(),
        ProcessType::Network => "Network service".into(),
        ProcessType::Utility => "Utility".into(),
        ProcessType::Renderer if tabs.is_empty() => "Renderer (no tab)".into(),
        ProcessType::Renderer => names(),
        ProcessType::Media if tabs.is_empty() => "Media".into(),
        ProcessType::Media => format!("Media: {}", names()),
    }
}

/// The second line: the sites of the tabs and the frames' origins.
fn detail(kind: ProcessType, tabs: &[TaskTab], frames: &[String]) -> String {
    let mut sites: Vec<String> = Vec::new();
    for t in tabs {
        if let Some(h) = host(&t.url)
            && !sites.contains(&h)
        {
            sites.push(h);
        }
    }
    let mut out = sites.join(", ");
    if !frames.is_empty() {
        if !out.is_empty() {
            out.push_str(" · ");
        }
        let _ = write!(out, "frames: {}", frames.join(", "));
    }
    if kind == ProcessType::Browser && out.is_empty() {
        out.push_str("UI, compositor and GPU");
    }
    out
}

/// A column to sort by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortKey {
    /// The task column.
    Task,
    /// Process type (then process id): the default order.
    #[default]
    Kind,
    /// Process id.
    Pid,
    /// CPU %.
    Cpu,
    /// Private memory.
    Memory,
    /// Working set.
    WorkingSet,
    /// Network bytes per second.
    Network,
    /// Script heap.
    JsHeap,
    /// Frame rate.
    Fps,
}

const SORT_KEYS: [(SortKey, &str); 9] = [
    (SortKey::Task, "task"),
    (SortKey::Kind, "kind"),
    (SortKey::Pid, "pid"),
    (SortKey::Cpu, "cpu"),
    (SortKey::Memory, "memory"),
    (SortKey::WorkingSet, "ws"),
    (SortKey::Network, "net"),
    (SortKey::JsHeap, "js"),
    (SortKey::Fps, "fps"),
];

impl SortKey {
    /// Its name in URLs.
    pub fn name(self) -> &'static str {
        SORT_KEYS
            .iter()
            .find(|(k, _)| *k == self)
            .map_or("kind", |(_, n)| n)
    }

    /// The key named `name`.
    pub fn parse(name: &str) -> Option<SortKey> {
        SORT_KEYS.iter().find(|(_, n)| *n == name).map(|(k, _)| *k)
    }
}

/// Sorts `rows` by `key` (descending with `desc`). Missing figures sort
/// last either way; ties keep the default order.
pub fn sort_rows(rows: &mut [Row], key: SortKey, desc: bool) {
    use std::cmp::Ordering;
    let default = |a: &Row, b: &Row| (a.kind, a.pid, a.key).cmp(&(b.kind, b.pid, b.key));
    let num = |a: Option<f64>, b: Option<f64>| match (a, b) {
        (Some(a), Some(b)) => {
            let o = a.partial_cmp(&b).unwrap_or(Ordering::Equal);
            if desc { o.reverse() } else { o }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    };
    let bytes = |v: Option<u64>| v.map(|b| b as f64);
    rows.sort_by(|a, b| {
        let primary = match key {
            SortKey::Task => {
                let o = a.task.to_lowercase().cmp(&b.task.to_lowercase());
                if desc { o.reverse() } else { o }
            }
            SortKey::Kind => {
                let o = a.kind.cmp(&b.kind);
                if desc { o.reverse() } else { o }
            }
            SortKey::Pid => num(a.pid.map(f64::from), b.pid.map(f64::from)),
            SortKey::Cpu => num(a.cpu, b.cpu),
            SortKey::Memory => num(bytes(a.private_bytes), bytes(b.private_bytes)),
            SortKey::WorkingSet => num(bytes(a.working_set), bytes(b.working_set)),
            SortKey::Network => num(a.net_rate, b.net_rate),
            SortKey::JsHeap => num(bytes(a.js_heap), bytes(b.js_heap)),
            SortKey::Fps => num(a.fps, b.fps),
        };
        primary.then_with(|| default(a, b))
    });
}

/// What a `rustomium://tasks/...` URL asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskAction {
    /// End this renderer or media process.
    End {
        /// Its process id.
        pid: u32,
    },
    /// Show this tab.
    Focus {
        /// The tab id.
        tab: u64,
    },
}

/// A parsed `rustomium://tasks/...` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRequest {
    /// The action, if the URL is one.
    pub action: Option<TaskAction>,
    /// The table's sort column.
    pub sort: SortKey,
    /// Sorted descending.
    pub desc: bool,
    /// A message to show at the top (after an action).
    pub message: Option<String>,
}

/// Parses a task manager URL (`None`: not one).
pub fn parse_request(url: &str) -> Option<TaskRequest> {
    let rest = url.strip_prefix("rustomium://tasks")?;
    let path = rest
        .trim_start_matches('/')
        .split(['?', '#'])
        .next()
        .unwrap_or("");
    let num = |name: &str| query_param(url, name).and_then(|v| v.parse::<u64>().ok());
    let action = match path {
        "end" => num("pid")
            .and_then(|p| u32::try_from(p).ok())
            .map(|pid| TaskAction::End { pid }),
        "focus" => num("tab").map(|tab| TaskAction::Focus { tab }),
        _ => None,
    };
    Some(TaskRequest {
        action,
        sort: query_param(url, "sort")
            .and_then(|s| SortKey::parse(&s))
            .unwrap_or_default(),
        desc: query_param(url, "desc").is_some_and(|d| d == "1"),
        message: query_param(url, "message").filter(|m| !m.is_empty()),
    })
}

/// The query string that keeps the sort order.
fn sort_query(sort: SortKey, desc: bool) -> String {
    format!("sort={}&desc={}", sort.name(), u8::from(desc))
}

/// The task manager URL with this sort order (and message).
pub fn view_url(sort: SortKey, desc: bool, message: Option<&str>) -> String {
    let mut url = format!("{TASKS_URL}?{}", sort_query(sort, desc));
    if let Some(m) = message {
        let _ = write!(url, "&message={}", encode_component(m));
    }
    url
}

/// `bytes` in MB (MiB, as Windows Task Manager counts them).
pub fn format_mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

/// A byte rate.
pub fn format_rate(per_second: f64) -> String {
    if per_second < 1024.0 {
        format!("{per_second:.0} B/s")
    } else if per_second < 1024.0 * 1024.0 {
        format!("{:.1} KB/s", per_second / 1024.0)
    } else {
        format!("{:.1} MB/s", per_second / (1024.0 * 1024.0))
    }
}

/// A byte count.
pub fn format_total(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format_mb(bytes)
    }
}

const DASH: &str = "\u{2013}";

/// The cells of a row, as shown in the page and the text table.
fn cells(r: &Row) -> [String; 9] {
    let opt = |v: Option<String>| v.unwrap_or_else(|| DASH.to_owned());
    [
        r.kind.label().to_owned(),
        opt(r.pid.map(|p| p.to_string())),
        opt(r.cpu.map(|c| format!("{c:.1}"))),
        opt(r.private_bytes.map(format_mb)),
        opt(r.working_set.map(format_mb)),
        opt(r.net_rate.map(format_rate)),
        opt(r.net_total.map(format_total)),
        opt(r.js_heap.map(format_mb)),
        opt(r.fps.map(|f| format!("{f:.0}"))),
    ]
}

/// Columns after the task column: (sort key, heading, numeric).
const COLUMNS: [(SortKey, &str, bool); 9] = [
    (SortKey::Kind, "Process", false),
    (SortKey::Pid, "PID", true),
    (SortKey::Cpu, "CPU %", true),
    (SortKey::Memory, "Private memory", true),
    (SortKey::WorkingSet, "Working set", true),
    (SortKey::Network, "Network", true),
    (SortKey::Network, "Network total", true),
    (SortKey::JsHeap, "JS heap", true),
    (SortKey::Fps, "FPS", true),
];

/// The table rows (the `<tbody>` content), sorted.
pub fn rows_html(rows: &[Row], sort: SortKey, desc: bool) -> String {
    let mut rows = rows.to_vec();
    sort_rows(&mut rows, sort, desc);
    let query = sort_query(sort, desc);
    let mut out = String::new();
    if rows.is_empty() {
        out.push_str("<tr><td colspan=11 class=muted>Measuring\u{2026}</td></tr>");
    }
    for r in &rows {
        let tab = r.tabs.first().map(|t| t.id);
        let _ = write!(
            out,
            "<tr{}><td class=task>",
            tab.map_or(String::new(), |t| format!(" data-tab={t}"))
        );
        match tab {
            Some(t) => {
                let _ = write!(
                    out,
                    "<a href=\"rustomium://tasks/focus?tab={t}&amp;{}\">{}</a>",
                    escape(&query),
                    escape(&r.task)
                );
            }
            None => out.push_str(&escape(&r.task)),
        }
        if !r.detail.is_empty() {
            let _ = write!(out, "<div class=url>{}</div>", escape(&r.detail));
        }
        out.push_str("</td>");
        for (i, cell) in cells(r).iter().enumerate() {
            let class = if COLUMNS[i].2 { " class=n" } else { "" };
            let _ = write!(out, "<td{class}>{}</td>", escape(cell));
        }
        out.push_str("<td>");
        if let (true, Some(pid)) = (r.can_end, r.pid) {
            // A link, not a form: the forms engine submits only to
            // http(s), data: and file: actions.
            let _ = write!(
                out,
                "<a class=end href=\"rustomium://tasks/end?pid={pid}&amp;{}\">End process</a>",
                escape(&query)
            );
        }
        out.push_str("</td></tr>");
    }
    out
}

/// The element of the page whose content [`rows_html`] replaces.
pub const ROWS_ELEMENT: &str = "task-rows";

/// The element of the page whose content [`note_html`] replaces.
pub const NOTE_ELEMENT: &str = "task-note";

/// The message box (what an action did), empty without a message.
pub fn note_html(message: Option<&str>) -> String {
    crate::pages::note_html(message)
}

/// Keeps the table still while the mouse button is down (a live update
/// between press and release would swallow the click; the browser's update
/// skips an element with `data-hold`), and shows a row's tab on
/// double-click.
const SCRIPT: &str = "(function(){\
var b=document.getElementById('task-rows');\
document.addEventListener('mousedown',function(){b.setAttribute('data-hold','1');});\
document.addEventListener('mouseup',function(){setTimeout(function(){b.removeAttribute('data-hold');},400);});\
document.addEventListener('dblclick',function(e){var t=e.target;\
while(t&&t.getAttribute&&!t.getAttribute('data-tab'))t=t.parentNode;\
if(t&&t.getAttribute){location.replace('rustomium://tasks/focus?tab='+t.getAttribute('data-tab')+'&'+document.body.getAttribute('data-sort'));}});\
})();";

/// `rustomium://tasks`: the table, live-updated by the browser while the
/// page is open.
pub fn tasks_page(rows: &[Row], sort: SortKey, desc: bool, message: Option<&str>) -> String {
    let mut body = format!("<div id={NOTE_ELEMENT}>{}</div>", note_html(message));
    body.push_str(
        "<style>main{max-width:1200px} table{border-collapse:collapse;width:100%;font-size:13px}\
         th,td{padding:4px 8px;border-bottom:1px solid rgba(127,127,127,0.25);vertical-align:top;text-align:left}\
         th a{color:inherit;text-decoration:none} td.n,th.n{text-align:right;white-space:nowrap}\
         td.task{max-width:420px} td.task a{color:inherit;text-decoration:none} tr:hover{background:rgba(127,127,127,0.1)}\
         th{white-space:nowrap} a.end{display:inline-block;white-space:nowrap;padding:2px 10px;font-size:12px;\
         border:1px solid rgba(127,127,127,0.5);border-radius:4px;color:inherit;text-decoration:none;\
         background:rgba(127,127,127,0.12)} a.end:hover{background:rgba(127,127,127,0.25)}</style>",
    );
    body.push_str(
        "<p class=muted>Updated every second while this page is open. CPU: 100 % is one core. \
         Memory: private memory and working set. Network: response and request body bytes. \
         Double-click a row to show its tab.</p><table id=tasks><thead><tr>",
    );
    let header = |key: SortKey, label: &str, numeric: bool| {
        let active = key == sort;
        let next_desc = if active { !desc } else { numeric };
        let arrow = match (active, desc) {
            (false, _) => "",
            (true, true) => " \u{25bc}",
            (true, false) => " \u{25b2}",
        };
        format!(
            "<th{}><a href=\"{}\">{}{arrow}</a></th>",
            if numeric { " class=n" } else { "" },
            escape(&view_url(key, next_desc, None)),
            escape(label)
        )
    };
    body.push_str(&header(SortKey::Task, "Task", false));
    for (i, (key, label, numeric)) in COLUMNS.iter().enumerate() {
        // "Network total" sorts with "Network" (one link is enough).
        if i == 6 {
            let _ = write!(body, "<th class=n>{}</th>", escape(label));
        } else {
            body.push_str(&header(*key, label, *numeric));
        }
    }
    body.push_str("<th></th></tr></thead>");
    let _ = write!(
        body,
        "<tbody id={ROWS_ELEMENT}>{}</tbody></table><script>{SCRIPT}</script>",
        rows_html(rows, sort, desc)
    );
    let html = crate::pages::page_html("Task manager", &body);
    // The double-click handler keeps the sort order.
    html.replacen(
        "<body>",
        &format!("<body data-sort=\"{}\">", escape(&sort_query(sort, desc))),
        1,
    )
}

/// The table as aligned text (`--task-snapshot`).
pub fn text_table(rows: &[Row]) -> String {
    let mut lines: Vec<[String; 10]> = vec![[
        "Task".into(),
        "Process".into(),
        "PID".into(),
        "CPU %".into(),
        "Private".into(),
        "Working set".into(),
        "Network".into(),
        "Net total".into(),
        "JS heap".into(),
        "FPS".into(),
    ]];
    for r in rows {
        let c = cells(r);
        let mut task = r.task.clone();
        if !r.detail.is_empty() {
            let _ = write!(task, " ({})", r.detail);
        }
        if task.chars().count() > 60 {
            task = task.chars().take(59).collect::<String>() + "\u{2026}";
        }
        lines.push([
            task,
            c[0].clone(),
            c[1].clone(),
            c[2].clone(),
            c[3].clone(),
            c[4].clone(),
            c[5].clone(),
            c[6].clone(),
            c[7].clone(),
            c[8].clone(),
        ]);
    }
    let mut widths = [0usize; 10];
    for l in &lines {
        for (w, cell) in widths.iter_mut().zip(l) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    for l in &lines {
        let mut line = String::new();
        for (i, cell) in l.iter().enumerate() {
            let pad = widths[i] - cell.chars().count();
            if i > 0 {
                line.push_str("  ");
            }
            // Text columns left, figures right.
            if i <= 1 {
                line.push_str(cell);
                line.push_str(&" ".repeat(pad));
            } else {
                line.push_str(&" ".repeat(pad));
                line.push_str(cell);
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// The rows and peaks as JSON (the `tasks` automation command).
pub fn json(rows: &[Row], peaks: &[Peak]) -> String {
    #[derive(Serialize)]
    struct Out<'a> {
        rows: &'a [Row],
        peaks: &'a [Peak],
    }
    serde_json::to_string(&Out { rows, peaks }).unwrap_or_else(|_| "null".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(id: u64, title: &str, url: &str) -> TaskTab {
        TaskTab {
            id,
            title: title.into(),
            url: url.into(),
        }
    }

    fn mb(n: u64) -> u64 {
        n * 1024 * 1024
    }

    /// A browser, a network service, two renderers (one with an iframe),
    /// and a media process for the second renderer's tab.
    fn processes(frames: u64) -> Vec<ProcessInfo> {
        let mut browser = ProcessInfo::new(ProcessType::Browser, Some(10));
        browser.net = NetSource::Connections(vec![0]);
        let mut net = ProcessInfo::new(ProcessType::Network, Some(11));
        net.net = NetSource::Total;
        let mut a = ProcessInfo::new(ProcessType::Renderer, Some(20));
        a.tabs = vec![tab(1, "Example Domain", "https://example.com/")];
        a.net = NetSource::Connections(vec![1]);
        a.js_heap = Some(mb(2));
        a.frames_presented = Some(frames);
        a.can_end = true;
        let mut b = ProcessInfo::new(ProcessType::Renderer, Some(21));
        b.tabs = vec![tab(2, "", "https://www.wikipedia.org/")];
        b.frames = vec!["https://ads.example".into()];
        b.net = NetSource::Connections(vec![2]);
        b.can_end = true;
        let mut media = ProcessInfo::new(ProcessType::Media, Some(30));
        media.tabs = b.tabs.clone();
        media.net = NetSource::Connections(vec![3]);
        media.can_end = true;
        vec![b, media, a, net, browser]
    }

    fn usage(cpu_ms: u64) -> impl FnMut(u32) -> Option<Measured> {
        move |pid| {
            (pid != 99).then(|| Measured {
                cpu_time: Duration::from_millis(cpu_ms * u64::from(pid)),
                private_bytes: mb(u64::from(pid)),
                working_set: mb(2 * u64::from(pid)),
            })
        }
    }

    fn bytes(conns: &[(u64, u64)]) -> NetBytes {
        NetBytes {
            total: conns.iter().map(|c| c.1).sum::<u64>() + 1000,
            by_connection: conns.iter().copied().collect(),
        }
    }

    #[test]
    fn sampling_math() {
        let s = Duration::from_secs(1);
        assert_eq!(
            cpu_percent(Duration::ZERO, Duration::from_millis(250), s),
            Some(25.0)
        );
        // Two cores busy for the whole interval.
        assert_eq!(
            cpu_percent(s, Duration::from_secs(5), Duration::from_secs(2)),
            Some(200.0)
        );
        assert_eq!(cpu_percent(s, Duration::ZERO, s), Some(0.0));
        assert_eq!(cpu_percent(Duration::ZERO, s, Duration::ZERO), None);
        assert_eq!(
            per_second(100, 1124, Duration::from_millis(500)),
            Some(2048.0)
        );
        // A restarted counter counts from zero.
        assert_eq!(per_second(5000, 300, s), Some(300.0));
        assert_eq!(format_mb(mb(3) / 2), "1.5 MB");
        assert_eq!(format_rate(2048.0), "2.0 KB/s");
        assert_eq!(format_rate(10.0), "10 B/s");
        assert_eq!(format_total(512), "512 B");
    }

    #[test]
    fn rows_attribute_tabs_frames_media_and_network() {
        let mut sampler = Sampler::new();
        let t0 = Instant::now();
        let first = sampler.sample(
            t0,
            processes(10),
            &mut usage(100),
            Some(&bytes(&[(0, 50), (1, 4000), (2, 0), (3, 0)])),
        );
        // Default order: browser, network, renderers by pid, media.
        let kinds: Vec<(ProcessType, Option<u32>)> =
            first.iter().map(|r| (r.kind, r.pid)).collect();
        assert_eq!(
            kinds,
            [
                (ProcessType::Browser, Some(10)),
                (ProcessType::Network, Some(11)),
                (ProcessType::Renderer, Some(20)),
                (ProcessType::Renderer, Some(21)),
                (ProcessType::Media, Some(30)),
            ]
        );
        // No rates in the first sample.
        assert!(
            first
                .iter()
                .all(|r| r.cpu.is_none() && r.net_rate.is_none())
        );
        assert_eq!(first[2].task, "Tab: Example Domain");
        assert_eq!(first[2].detail, "example.com");
        // A tab without a title shows its URL; frames are listed.
        assert_eq!(first[3].task, "Tab: https://www.wikipedia.org/");
        assert_eq!(
            first[3].detail,
            "www.wikipedia.org · frames: https://ads.example"
        );
        assert_eq!(first[4].task, "Media: Tab: https://www.wikipedia.org/");
        assert_eq!(first[0].detail, "UI, compositor and GPU");
        assert_eq!(first[2].private_bytes, Some(mb(20)));
        assert_eq!(first[2].working_set, Some(mb(40)));
        assert_eq!(first[1].net_total, Some(5050));
        assert_eq!(first[0].net_total, Some(50));
        // End process: renderers and media only.
        let ends: Vec<bool> = first.iter().map(|r| r.can_end).collect();
        assert_eq!(ends, [false, false, true, true, true]);

        let second = sampler.sample(
            t0 + Duration::from_millis(500),
            processes(40),
            &mut usage(110),
            Some(&bytes(&[(0, 50), (1, 6048), (2, 512), (3, 0)])),
        );
        let r = &second[2];
        // pid 20: 2000 ms -> 2200 ms of CPU in 500 ms.
        assert!((r.cpu.unwrap() - 40.0).abs() < 1e-9, "{r:?}");
        assert_eq!(r.net_rate, Some(4096.0));
        assert_eq!(r.fps, Some(60.0));
        assert_eq!(r.js_heap, Some(mb(2)));
        assert_eq!(second[3].net_rate, Some(1024.0));
        assert_eq!(second[1].net_rate, Some(2560.0 * 2.0));
        assert_eq!(second[4].fps, None);
        let peaks = sampler.peaks();
        assert_eq!(peaks.len(), 5);
        assert!(peaks.iter().all(|p| p.samples == 2 && p.running));
        assert!((peaks[2].cpu - 40.0).abs() < 1e-9);
    }

    #[test]
    fn processes_that_end_or_cannot_be_measured() {
        let mut sampler = Sampler::new();
        let t0 = Instant::now();
        let mut procs = processes(0);
        // A process the OS no longer knows: no figures.
        procs.push(ProcessInfo::new(ProcessType::Utility, Some(99)));
        let rows = sampler.sample(t0, procs, &mut usage(1), None);
        let gone = rows.iter().find(|r| r.pid == Some(99)).unwrap();
        assert_eq!((gone.cpu, gone.private_bytes), (None, None));
        // Without the network service's answer there are no network figures.
        assert!(rows.iter().all(|r| r.net_total.is_none()));
        // Renderer 21 ended: it leaves the table, its peak is kept.
        let procs: Vec<ProcessInfo> = processes(0)
            .into_iter()
            .filter(|p| p.pid != Some(21))
            .collect();
        let rows = sampler.sample(t0 + Duration::from_secs(1), procs, &mut usage(1), None);
        assert!(rows.iter().all(|r| r.pid != Some(21)));
        let peak = sampler
            .peaks()
            .into_iter()
            .find(|p| p.pid == Some(21))
            .unwrap();
        assert!(!peak.running);
        assert_eq!(peak.private_bytes, mb(21));
    }

    #[test]
    fn same_process_rows_merge_and_threads_have_no_figures() {
        let mut a = ProcessInfo::new(ProcessType::Renderer, Some(20));
        a.tabs = vec![tab(1, "A", "https://a.example/")];
        a.net = NetSource::Connections(vec![1]);
        let mut b = a.clone();
        b.tabs = vec![tab(2, "B", "https://a.example/x")];
        b.net = NetSource::Connections(vec![2]);
        // --single-process: renderers are threads of the browser.
        let mut t = ProcessInfo::new(ProcessType::Renderer, None);
        t.thread_id = 7;
        t.tabs = vec![tab(3, "C", "https://c.example/")];
        t.can_end = true;
        let rows = Sampler::new().sample(
            Instant::now(),
            vec![a, b, t],
            &mut usage(1),
            Some(&bytes(&[(1, 10), (2, 20)])),
        );
        assert_eq!(rows.len(), 2);
        let merged = rows.iter().find(|r| r.pid == Some(20)).unwrap();
        assert_eq!(merged.task, "Tab: A; Tab: B");
        assert_eq!(merged.detail, "a.example");
        assert_eq!(merged.net_total, Some(30));
        let thread = rows.iter().find(|r| r.pid.is_none()).unwrap();
        assert_eq!(thread.private_bytes, None);
        // A thread cannot be ended on its own.
        assert!(!thread.can_end);
    }

    #[test]
    fn sorting() {
        let mut sampler = Sampler::new();
        let t0 = Instant::now();
        sampler.sample(t0, processes(0), &mut usage(10), None);
        let mut rows = sampler.sample(
            t0 + Duration::from_secs(1),
            processes(0),
            &mut usage(20),
            None,
        );
        sort_rows(&mut rows, SortKey::Cpu, true);
        let pids: Vec<Option<u32>> = rows.iter().map(|r| r.pid).collect();
        assert_eq!(pids, [Some(30), Some(21), Some(20), Some(11), Some(10)]);
        sort_rows(&mut rows, SortKey::Memory, false);
        assert_eq!(rows[0].pid, Some(10));
        // Missing figures last, in both directions.
        sort_rows(&mut rows, SortKey::JsHeap, false);
        assert_eq!(rows[0].pid, Some(20));
        sort_rows(&mut rows, SortKey::JsHeap, true);
        assert_eq!(rows[0].pid, Some(20));
        sort_rows(&mut rows, SortKey::Task, false);
        assert_eq!(rows[0].task, "Browser");
        assert_eq!(SortKey::parse("ws"), Some(SortKey::WorkingSet));
        assert_eq!(SortKey::parse("bogus"), None);
    }

    #[test]
    fn urls() {
        assert_eq!(
            parse_request("rustomium://tasks/"),
            Some(TaskRequest {
                action: None,
                sort: SortKey::Kind,
                desc: false,
                message: None
            })
        );
        let r = parse_request("rustomium://tasks/end?pid=1234&sort=cpu&desc=1").unwrap();
        assert_eq!(r.action, Some(TaskAction::End { pid: 1234 }));
        assert_eq!((r.sort, r.desc), (SortKey::Cpu, true));
        let r = parse_request("rustomium://tasks/focus?tab=7").unwrap();
        assert_eq!(r.action, Some(TaskAction::Focus { tab: 7 }));
        assert_eq!(
            parse_request("rustomium://tasks/end?pid=99999999999")
                .unwrap()
                .action,
            None
        );
        assert_eq!(parse_request("rustomium://history/"), None);
        let url = view_url(SortKey::Memory, true, Some("Ended a & b"));
        assert_eq!(
            url,
            "rustomium://tasks/?sort=memory&desc=1&message=Ended%20a%20%26%20b"
        );
        assert_eq!(
            parse_request(&url).unwrap().message.as_deref(),
            Some("Ended a & b")
        );
    }

    #[test]
    fn page_and_text() {
        let mut sampler = Sampler::new();
        let mut procs = processes(0);
        procs[0].tabs[0].title = "<script>alert(1)</script>".into();
        let rows = sampler.sample(Instant::now(), procs, &mut usage(1), None);
        let html = tasks_page(&rows, SortKey::Cpu, true, Some("Ended process 21"));
        assert!(!html.contains("<script>alert"));
        assert!(html.contains("&lt;script&gt;alert(1)"));
        assert!(html.contains("<tbody id=task-rows>"));
        assert!(html.contains("Ended process 21"));
        assert!(html.contains("data-sort=\"sort=cpu&amp;desc=1\""));
        // End process for renderers and media, not for the browser.
        assert_eq!(html.matches("End process</a>").count(), 3);
        assert!(html.contains("href=\"rustomium://tasks/end?pid=20&amp;sort=cpu&amp;desc=1\""));
        assert!(!html.contains("end?pid=10&"));
        assert!(html.contains("rustomium://tasks/focus?tab=1&amp;sort=cpu&amp;desc=1"));
        // The active column toggles; others start descending (figures).
        assert!(html.contains("href=\"rustomium://tasks/?sort=cpu&amp;desc=0\">CPU % \u{25bc}"));
        assert!(
            html.contains("href=\"rustomium://tasks/?sort=memory&amp;desc=1\">Private memory<")
        );
        let text = text_table(&rows);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 6);
        assert!(lines[0].starts_with("Task") && lines[0].ends_with("FPS"));
        assert!(lines[1].starts_with("Browser (UI, compositor and GPU)"));
        assert!(text.contains("20.0 MB"));
        let json = json(&rows, &sampler.peaks());
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["rows"][2]["kind"], "renderer");
        assert_eq!(v["rows"][2]["pid"], 20);
        assert_eq!(v["peaks"].as_array().unwrap().len(), 5);
        assert_eq!(
            rows_html(&[], SortKey::Kind, false)
                .matches("Measuring")
                .count(),
            1
        );
    }
}
