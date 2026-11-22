//! Session restore (FEA-003): an append-only command log, as Chrome's
//! session service keeps.
//!
//! The browser appends a command to `<profile>/Session.log` (one JSON
//! object per line) whenever its windows or tabs change: a tab's full
//! state (back/forward entries with titles and scroll positions), tab
//! order, closed tabs and windows, the active tab, and a final `exit`
//! marker on a normal exit. On the next start the log is replayed into a
//! [`SessionState`] — after a normal exit or a crash alike (a torn last
//! line is ignored) — moved to `Last Session.log`, and a new log begins
//! with a snapshot. The log is compacted (rewritten as a snapshot) when it
//! grows.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Commands before the log is rewritten as a snapshot.
const COMPACT_AFTER: usize = 2000;
/// Entries kept per tab.
const MAX_ENTRIES: usize = 100;

/// One back/forward entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EntryState {
    /// URL.
    pub url: String,
    /// Title.
    #[serde(default)]
    pub title: String,
    /// Vertical scroll offset (CSS px).
    #[serde(default)]
    pub scroll_y: f32,
}

/// One tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabState {
    /// The tab's id (unique within a run).
    pub id: u64,
    /// Back/forward entries.
    pub entries: Vec<EntryState>,
    /// The current entry.
    pub current: usize,
}

/// One window.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct WindowState {
    /// The window's id.
    pub id: u64,
    /// Tabs in order.
    pub tabs: Vec<TabState>,
    /// Id of the active tab.
    pub active: Option<u64>,
}

/// All windows.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionState {
    /// Windows in creation order.
    pub windows: Vec<WindowState>,
}

/// A log command.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Command {
    /// A window opened.
    Window {
        /// Window id.
        id: u64,
    },
    /// A window closed.
    CloseWindow {
        /// Window id.
        id: u64,
    },
    /// A tab's state (inserted at `index` if new).
    Tab {
        /// Window id.
        window: u64,
        /// Position for a new tab.
        index: usize,
        /// The tab.
        tab: TabState,
    },
    /// A tab closed.
    CloseTab {
        /// Tab id.
        id: u64,
    },
    /// The tabs of a window were reordered.
    Order {
        /// Window id.
        window: u64,
        /// Tab ids in the new order.
        tabs: Vec<u64>,
    },
    /// The active tab of a window changed.
    Active {
        /// Window id.
        window: u64,
        /// Tab id.
        tab: u64,
    },
    /// The browser exited normally.
    Exit,
}

impl SessionState {
    /// Applies one command.
    pub fn apply(&mut self, cmd: &Command) {
        match cmd {
            Command::Window { id } => {
                if !self.windows.iter().any(|w| w.id == *id) {
                    self.windows.push(WindowState {
                        id: *id,
                        ..WindowState::default()
                    });
                }
            }
            Command::CloseWindow { id } => self.windows.retain(|w| w.id != *id),
            Command::Tab { window, index, tab } => {
                let mut tab = tab.clone();
                if tab.entries.len() > MAX_ENTRIES {
                    let cut = tab.entries.len() - MAX_ENTRIES;
                    tab.entries.drain(..cut);
                    tab.current = tab.current.saturating_sub(cut);
                }
                tab.current = tab.current.min(tab.entries.len().saturating_sub(1));
                // A tab moved between windows leaves its old one.
                for w in &mut self.windows {
                    if w.id != *window {
                        w.tabs.retain(|t| t.id != tab.id);
                    }
                }
                if !self.windows.iter().any(|w| w.id == *window) {
                    self.windows.push(WindowState {
                        id: *window,
                        ..WindowState::default()
                    });
                }
                if let Some(w) = self.windows.iter_mut().find(|w| w.id == *window) {
                    match w.tabs.iter_mut().find(|t| t.id == tab.id) {
                        Some(t) => *t = tab,
                        None => {
                            let i = (*index).min(w.tabs.len());
                            w.tabs.insert(i, tab);
                        }
                    }
                }
            }
            Command::CloseTab { id } => {
                for w in &mut self.windows {
                    w.tabs.retain(|t| t.id != *id);
                    if w.active == Some(*id) {
                        w.active = w.tabs.first().map(|t| t.id);
                    }
                }
            }
            Command::Order { window, tabs } => {
                if let Some(w) = self.windows.iter_mut().find(|w| w.id == *window) {
                    let mut by_id: BTreeMap<u64, TabState> =
                        w.tabs.drain(..).map(|t| (t.id, t)).collect();
                    for id in tabs {
                        if let Some(t) = by_id.remove(id) {
                            w.tabs.push(t);
                        }
                    }
                    w.tabs.extend(by_id.into_values());
                }
            }
            Command::Active { window, tab } => {
                if let Some(w) = self.windows.iter_mut().find(|w| w.id == *window) {
                    w.active = Some(*tab);
                }
            }
            Command::Exit => {}
        }
    }

    /// The commands that rebuild this state.
    pub fn snapshot(&self) -> Vec<Command> {
        let mut out = Vec::new();
        for w in &self.windows {
            out.push(Command::Window { id: w.id });
            for (i, t) in w.tabs.iter().enumerate() {
                out.push(Command::Tab {
                    window: w.id,
                    index: i,
                    tab: t.clone(),
                });
            }
            if let Some(a) = w.active {
                out.push(Command::Active {
                    window: w.id,
                    tab: a,
                });
            }
        }
        out
    }

    /// Whether there is anything to restore.
    pub fn is_empty(&self) -> bool {
        self.windows.iter().all(|w| w.tabs.is_empty())
    }
}

/// Replays log text; returns the state and whether it ended with a
/// normal exit.
pub fn replay(text: &str) -> (SessionState, bool) {
    let mut state = SessionState::default();
    let mut clean = false;
    for line in text.lines() {
        let Ok(cmd) = serde_json::from_str::<Command>(line) else {
            // A torn or damaged line (crash during a write): skip it.
            continue;
        };
        clean = cmd == Command::Exit;
        if !clean {
            state.apply(&cmd);
        }
    }
    (state, clean)
}

/// The session log of a running browser.
#[derive(Debug)]
pub struct SessionLog {
    path: Option<PathBuf>,
    file: Option<std::fs::File>,
    state: SessionState,
    since_compact: usize,
}

/// What the previous run left.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Previous {
    /// The windows and tabs.
    pub state: SessionState,
    /// The previous run exited normally.
    pub clean_exit: bool,
}

impl SessionLog {
    /// Opens the log in `dir` (`None`: memory only, nothing restored):
    /// returns the previous session and a log for this run.
    pub fn open(dir: Option<&Path>) -> (SessionLog, Previous) {
        let Some(dir) = dir else {
            return (
                SessionLog {
                    path: None,
                    file: None,
                    state: SessionState::default(),
                    since_compact: 0,
                },
                Previous::default(),
            );
        };
        let path = dir.join("Session.log");
        let previous = std::fs::read(&path)
            .ok()
            .map(|b| {
                let (state, clean_exit) = replay(&String::from_utf8_lossy(&b));
                Previous { state, clean_exit }
            })
            .unwrap_or_default();
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::rename(&path, dir.join("Last Session.log"));
        let file = std::fs::File::create(&path).ok();
        (
            SessionLog {
                path: Some(path),
                file,
                state: SessionState::default(),
                since_compact: 0,
            },
            previous,
        )
    }

    /// The current state.
    pub fn state(&self) -> &SessionState {
        &self.state
    }

    /// Appends a command (and applies it).
    pub fn append(&mut self, cmd: Command) {
        // Unchanged tab states are not written again.
        if let Command::Tab { window, tab, .. } = &cmd
            && self
                .state
                .windows
                .iter()
                .any(|w| w.id == *window && w.tabs.iter().any(|t| t == tab))
        {
            return;
        }
        self.state.apply(&cmd);
        self.since_compact += 1;
        if self.since_compact >= COMPACT_AFTER {
            self.compact();
            return;
        }
        self.write(&cmd);
    }

    fn write(&mut self, cmd: &Command) {
        if let (Some(f), Ok(line)) = (self.file.as_mut(), serde_json::to_string(cmd)) {
            let _ = f.write_all(format!("{line}\n").as_bytes());
            let _ = f.flush();
        }
    }

    /// Rewrites the log as a snapshot of the current state (atomically).
    pub fn compact(&mut self) {
        self.since_compact = 0;
        let Some(path) = &self.path else {
            return;
        };
        let mut text = String::new();
        for c in self.state.snapshot() {
            if let Ok(line) = serde_json::to_string(&c) {
                text.push_str(&line);
                text.push('\n');
            }
        }
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, text).is_ok() {
            self.file = None;
            let _ = std::fs::rename(&tmp, path);
            self.file = std::fs::OpenOptions::new().append(true).open(path).ok();
        }
    }

    /// Marks a normal exit.
    pub fn exit(&mut self) {
        self.write(&Command::Exit);
        if let Some(f) = &self.file {
            let _ = f.sync_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(id: u64, urls: &[&str], current: usize) -> TabState {
        TabState {
            id,
            entries: urls
                .iter()
                .map(|u| EntryState {
                    url: (*u).into(),
                    title: format!("title of {u}"),
                    scroll_y: 42.0,
                })
                .collect(),
            current,
        }
    }

    #[test]
    fn round_trip_after_exit_and_crash() {
        let dir = crate::test_dir("session");
        {
            let (mut log, prev) = SessionLog::open(Some(&dir));
            assert!(prev.state.is_empty());
            log.append(Command::Window { id: 1 });
            log.append(Command::Tab {
                window: 1,
                index: 0,
                tab: tab(10, &["https://a/", "https://b/"], 1),
            });
            log.append(Command::Tab {
                window: 1,
                index: 1,
                tab: tab(11, &["https://c/"], 0),
            });
            log.append(Command::Order {
                window: 1,
                tabs: vec![11, 10],
            });
            log.append(Command::Active { window: 1, tab: 10 });
            log.append(Command::Window { id: 2 });
            log.append(Command::Tab {
                window: 2,
                index: 0,
                tab: tab(20, &["https://d/"], 0),
            });
            log.append(Command::CloseWindow { id: 2 });
            log.exit();
        }
        let (mut log, prev) = SessionLog::open(Some(&dir));
        assert!(prev.clean_exit);
        assert_eq!(prev.state.windows.len(), 1);
        let w = &prev.state.windows[0];
        assert_eq!(
            w.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![11, 10]
        );
        assert_eq!(w.active, Some(10));
        assert_eq!(w.tabs[1].current, 1);
        assert_eq!(w.tabs[1].entries[1].scroll_y, 42.0);
        // Crash: no exit marker, and a torn last line.
        log.append(Command::Window { id: 5 });
        log.append(Command::Tab {
            window: 5,
            index: 0,
            tab: tab(50, &["https://e/"], 0),
        });
        drop(log);
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join("Session.log"))
            .unwrap();
        f.write_all(b"{\"t\":\"tab\",\"window\":5,\"ind").unwrap();
        drop(f);
        let (_, prev) = SessionLog::open(Some(&dir));
        assert!(!prev.clean_exit);
        assert_eq!(prev.state.windows[0].tabs[0].entries[0].url, "https://e/");
    }

    #[test]
    fn compaction_keeps_state() {
        let dir = crate::test_dir("session-compact");
        let (mut log, _) = SessionLog::open(Some(&dir));
        log.append(Command::Window { id: 1 });
        for i in 0..(COMPACT_AFTER as u64 + 10) {
            log.append(Command::Tab {
                window: 1,
                index: 0,
                tab: tab(1, &["https://x/"], 0),
            });
            log.append(Command::Tab {
                window: 1,
                index: 0,
                tab: tab(1, &[&format!("https://x/{i}")], 0),
            });
        }
        let lines = std::fs::read_to_string(dir.join("Session.log"))
            .unwrap()
            .lines()
            .count();
        assert!(lines < COMPACT_AFTER, "{lines}");
        let (state, _) = replay(&std::fs::read_to_string(dir.join("Session.log")).unwrap());
        assert_eq!(state, *log.state());
    }

    #[test]
    fn private_sessions_write_nothing() {
        let (mut log, prev) = SessionLog::open(None);
        log.append(Command::Window { id: 1 });
        log.exit();
        assert!(prev.state.is_empty());
    }
}
