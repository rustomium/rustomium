//! The task manager in the windowed browser (UI-051): Shift+Esc opens
//! `rustomium://tasks` (or shows it if it is open). While such a page is
//! open the browser samples its processes once a second (CPU and memory
//! from the OS, bytes from the network service, the script heap, frame
//! origins and frame counts from the tabs) and updates the page's table
//! in place; nothing is sampled otherwise. The page's actions (End
//! process, show a tab) arrive through `taskmgr.rs`.
//!
//! `--task-snapshot <ms>` prints the same table on standard output after
//! `<ms>` and exits; the `tasks` automation command answers with the
//! rows and the peaks as JSON (automation samples all the time, without
//! asking renderers for their figures, which costs them work).

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use rustomium_features::tasks::{
    self, Measured, NetBytes, NetSource, ProcessInfo, ProcessType, Row, Sampler, TaskAction,
    TaskTab,
};
use rustomium_net::NetClient;
use winit::event_loop::ActiveEventLoop;

use super::App;

/// How often the table updates.
const INTERVAL: Duration = Duration::from_secs(1);
/// How long the message of an action stays.
const NOTE_FOR: Duration = Duration::from_secs(10);

#[derive(Default)]
struct State {
    sampler: Option<Sampler>,
    rows: Vec<Row>,
    samples: u64,
    next: Option<Instant>,
    /// What the last action did, and until when it shows.
    note: Option<(String, Instant)>,
}

thread_local! {
    // The event loop's thread owns the windows and tabs.
    static STATE: RefCell<State> = RefCell::default();
}

/// Whether `url` is the task manager.
fn is_tasks_url(url: &str) -> bool {
    url.starts_with(tasks::TASKS_URL) || url == "rustomium://tasks"
}

impl App {
    /// Carries out the page's actions and samples once a second while a
    /// task manager is open (or `--task-snapshot` or automation wants
    /// figures). Returns when to come back.
    pub(super) fn tick_task_manager(&mut self, event_loop: &ActiveEventLoop) -> Option<Instant> {
        let actions = crate::taskmgr::take_actions();
        if !actions.is_empty() {
            for action in actions {
                self.task_action(action);
            }
            // Report ended renderers right away (sad tab).
            self.poll_all();
        }
        let now = Instant::now();
        let snapshot_at = crate::taskmgr::snapshot()
            .zip(self.opened_at)
            .map(|(ms, opened)| opened + Duration::from_millis(ms));
        let page_open = self.task_manager_tab().is_some();
        if !page_open && snapshot_at.is_none() && self.automation.is_none() {
            STATE.with_borrow_mut(|s| {
                if s.sampler.is_some() {
                    *s = State::default();
                    crate::taskmgr::set_latest(Vec::new());
                }
            });
            return None;
        }
        let due = STATE.with_borrow(|s| s.next.is_none_or(|n| now >= n));
        if due {
            self.sample_tasks(now, page_open || snapshot_at.is_some());
            STATE.with_borrow_mut(|s| s.next = Some(now + INTERVAL));
        }
        let (next, samples) = STATE.with_borrow(|s| (s.next, s.samples));
        if let Some(at) = snapshot_at {
            // CPU and rates need two samples.
            if now >= at && samples >= 2 {
                let rows = STATE.with_borrow(|s| s.rows.clone());
                print!("{}", tasks::text_table(&rows));
                use std::io::Write as _;
                let _ = std::io::stdout().flush();
                crate::taskmgr::snapshot_done();
                event_loop.exit();
                return None;
            }
            return next.map(|n| n.min(at.max(now + Duration::from_millis(10))));
        }
        next
    }

    /// The window and tab showing the task manager, if one does.
    fn task_manager_tab(&self) -> Option<(usize, u64)> {
        self.windows.iter().enumerate().find_map(|(i, state)| {
            state
                .tabs
                .iter()
                .find(|t| is_tasks_url(&t.url))
                .map(|t| (i, t.id))
                .or_else(|| {
                    state
                        .shell
                        .tabs()
                        .iter()
                        .find(|t| is_tasks_url(&t.url))
                        .map(|t| (i, t.id))
                })
        })
    }

    /// Shift+Esc: shows the task manager, opening it if needed.
    pub(super) fn open_task_manager(&mut self) {
        match self.task_manager_tab() {
            Some((_, id)) => self.focus_task_tab(id),
            None => self.open_page(tasks::TASKS_URL),
        }
    }

    /// Activates tab `id` and focuses its window.
    fn focus_task_tab(&mut self, id: u64) {
        let found = self
            .windows
            .iter()
            .position(|w| w.shell.tab_index(id).is_some());
        let Some(i) = found else {
            return;
        };
        self.current = i;
        let state = &mut self.windows[i];
        if let Some(index) = state.shell.tab_index(id) {
            state.shell.activate_tab(index);
        }
        Self::update_chrome(state);
        state.window.focus_window();
        state.window.request_redraw();
        self.update_visibility();
    }

    fn task_action(&mut self, action: TaskAction) {
        match action {
            TaskAction::Focus { tab } => self.focus_task_tab(tab),
            TaskAction::End { pid } => {
                let message = self.end_process(pid);
                eprintln!("rustomium: task manager: {message}");
                STATE.with_borrow_mut(|s| s.note = Some((message, Instant::now() + NOTE_FOR)));
            }
        }
    }

    /// Ends renderer or media process `pid` (never the browser or the
    /// network service: only processes the task manager offers to end).
    fn end_process(&mut self, pid: u32) -> String {
        for state in &mut self.windows {
            let ids: Vec<(u64, String)> = state
                .shell
                .tabs()
                .iter()
                .map(|t| (t.id, t.title.clone()))
                .collect();
            for tab in &mut state.tabs {
                if tab.renderer_pid() == Some(pid) {
                    let title = ids
                        .iter()
                        .find(|(id, _)| *id == tab.id)
                        .map_or_else(|| tab.url.clone(), |(_, t)| t.clone());
                    tab.end_renderer();
                    return format!("Ended renderer process {pid} (tab \u{201c}{title}\u{201d})");
                }
                let kept = (tab.parked_renderers().chain(tab.kept_frame_renderers()))
                    .find(|r| r.pid() == Some(pid));
                if let Some(r) = kept {
                    r.terminate();
                    return format!("Ended renderer process {pid} (kept for Back and Forward)");
                }
                if let Some(url) = tab.end_frame_renderer(pid) {
                    return format!("Ended frame renderer process {pid} ({url})");
                }
            }
        }
        if crate::media::terminate_media(pid) {
            return format!("Ended media process {pid}");
        }
        format!("Process {pid} cannot be ended (it is not a renderer or media process)")
    }

    /// The live network service (the browser's, or the one that replaced
    /// it after a crash).
    fn live_net(&self) -> Option<NetClient> {
        self.net
            .iter()
            .chain(
                self.windows
                    .iter()
                    .flat_map(|w| w.tabs.iter().map(crate::tab::Tab::net)),
            )
            .find(|n| n.is_alive())
            .cloned()
    }

    /// What the browser knows about its processes now.
    fn task_processes(&self, net: Option<&NetClient>) -> Vec<ProcessInfo> {
        let mut out = Vec::new();
        let mut browser = ProcessInfo::new(ProcessType::Browser, Some(std::process::id()));
        // The control connection: downloads and other fetches of the browser.
        browser.net = NetSource::Connections(vec![0]);
        out.push(browser);
        if let Some(n) = net {
            let mut p = ProcessInfo::new(ProcessType::Network, n.pid());
            p.net = NetSource::Total;
            out.push(p);
        }
        let mut tabs_of: HashMap<u64, Vec<TaskTab>> = HashMap::new();
        for state in &self.windows {
            for tab in &state.tabs {
                let Some(r) = tab.renderer() else {
                    continue;
                };
                let title = state
                    .shell
                    .tabs()
                    .iter()
                    .find(|t| t.id == tab.id)
                    .map_or_else(|| tab.title.clone(), |t| t.title.clone());
                let info = TaskTab {
                    id: tab.id,
                    title,
                    url: tab.url.clone(),
                };
                tabs_of.entry(r.id()).or_default().push(info.clone());
                let mut p = ProcessInfo::new(ProcessType::Renderer, r.pid());
                p.thread_id = r.id();
                p.tabs = vec![info];
                if let Some((heap, frames)) = tab.task_stats() {
                    p.js_heap = *heap;
                    p.frames.clone_from(frames);
                }
                p.frames_presented = Some(tab.frames_presented());
                p.net = r
                    .net_connection()
                    .map_or(NetSource::None, |c| NetSource::Connections(vec![c.0]));
                p.can_end = r.pid().is_some();
                out.push(p);
                // Those of the sites it left (`tab/kept.rs`).
                for r in tab.parked_renderers().chain(tab.kept_frame_renderers()) {
                    let site = r.site_lock().map_or_else(String::new, ToString::to_string);
                    let info = TaskTab {
                        id: tab.id,
                        title: format!("Back/forward cache: {site}"),
                        url: site,
                    };
                    tabs_of.entry(r.id()).or_default().push(info.clone());
                    let mut p = ProcessInfo::new(ProcessType::Renderer, r.pid());
                    p.thread_id = r.id();
                    p.tabs = vec![info];
                    p.net = r
                        .net_connection()
                        .map_or(NetSource::None, |c| NetSource::Connections(vec![c.0]));
                    p.can_end = r.pid().is_some();
                    out.push(p);
                }
                // Its out-of-process iframes (docs/design-oopif.md).
                for (fr, url, stats) in tab.frame_renderers() {
                    let site = fr
                        .site_lock()
                        .map_or_else(|| url.to_owned(), ToString::to_string);
                    let frame_info = TaskTab {
                        id: tab.id,
                        title: format!("Subframe: {site}"),
                        url: url.to_owned(),
                    };
                    tabs_of.entry(fr.id()).or_default().push(frame_info.clone());
                    let mut p = ProcessInfo::new(ProcessType::Renderer, fr.pid());
                    p.thread_id = fr.id();
                    p.tabs = vec![frame_info];
                    if let Some((heap, frames)) = stats {
                        p.js_heap = *heap;
                        p.frames.clone_from(frames);
                    }
                    p.net = fr
                        .net_connection()
                        .map_or(NetSource::None, |c| NetSource::Connections(vec![c.0]));
                    p.can_end = fr.pid().is_some();
                    out.push(p);
                }
            }
        }
        for (renderer, pid, connection) in crate::media::media_processes() {
            let mut p = ProcessInfo::new(ProcessType::Media, pid);
            p.thread_id = renderer;
            p.tabs = tabs_of.get(&renderer).cloned().unwrap_or_default();
            p.net = connection.map_or(NetSource::None, |c| NetSource::Connections(vec![c.0]));
            p.can_end = pid.is_some();
            out.push(p);
        }
        out
    }

    /// Takes a sample, asks for the next figures (`renderer_stats`: from
    /// the renderers too), and updates the open task manager pages.
    fn sample_tasks(&mut self, now: Instant, renderer_stats: bool) {
        let net = self.live_net();
        let processes = self.task_processes(net.as_ref());
        let bytes = net
            .as_ref()
            .and_then(NetClient::last_traffic)
            .map(|r| NetBytes {
                total: r.received + r.sent,
                by_connection: r
                    .connections
                    .iter()
                    .map(|c| (c.connection.0, c.received + c.sent))
                    .collect(),
            });
        let mut usage = |pid: u32| {
            rustomium_ipc::os::process_usage(pid).map(|u| Measured {
                cpu_time: u.cpu_time,
                private_bytes: u.private_bytes,
                working_set: u.working_set,
            })
        };
        let (rows, note) = STATE.with_borrow_mut(|s| {
            let rows = s.sampler.get_or_insert_with(Sampler::new).sample(
                now,
                processes,
                &mut usage,
                bytes.as_ref(),
            );
            s.rows.clone_from(&rows);
            s.samples += 1;
            if s.note.as_ref().is_some_and(|(_, until)| now >= *until) {
                s.note = None;
            }
            (rows, s.note.as_ref().map(|(m, _)| m.clone()))
        });
        // The next sample's figures (answers arrive in the meantime).
        if let Some(n) = &net {
            n.request_traffic();
        }
        for state in &mut self.windows {
            for tab in &mut state.tabs {
                if renderer_stats {
                    tab.request_task_stats();
                }
                if is_tasks_url(&tab.url) {
                    let request = tasks::parse_request(&tab.url);
                    let (sort, desc) =
                        request.map_or((tasks::SortKey::default(), false), |r| (r.sort, r.desc));
                    tab.update_task_manager(tasks::NOTE_ELEMENT, tasks::note_html(note.as_deref()));
                    tab.update_task_manager(
                        tasks::ROWS_ELEMENT,
                        tasks::rows_html(&rows, sort, desc),
                    );
                }
            }
        }
        crate::taskmgr::set_latest(rows);
    }

    /// The `tasks` automation command: rows and peaks as JSON (one line).
    pub(super) fn automation_tasks(&mut self) -> String {
        if STATE.with_borrow(|s| s.sampler.is_none()) {
            self.sample_tasks(Instant::now(), false);
        }
        STATE.with_borrow(|s| {
            let peaks = s.sampler.as_ref().map(Sampler::peaks).unwrap_or_default();
            tasks::json(&s.rows, &peaks)
        })
    }
}
