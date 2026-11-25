//! The task manager's page requests (UI-051, `rustomium://tasks`): its
//! actions are queued here by `profile::internal_page` and carried out by
//! the window's event loop (`window/tasks.rs`), which owns the tabs.

use std::sync::{Mutex, PoisonError};

use rustomium_features::tasks::{self, Row, TaskAction};

use crate::profile::Internal;

/// Actions the page asked for, not carried out yet.
static ACTIONS: Mutex<Vec<TaskAction>> = Mutex::new(Vec::new());

/// The last sample's rows (the page starts with them), empty while no
/// task manager is open.
static LATEST: Mutex<Vec<Row>> = Mutex::new(Vec::new());

/// `--task-snapshot <ms>`: print the table after this long and exit.
static SNAPSHOT_MS: Mutex<Option<u64>> = Mutex::new(None);

/// The page for a `rustomium://tasks` URL (`None`: not one). Actions are
/// queued and answered with the table (the tab shows the table again).
pub(crate) fn internal_page(url: &str) -> Option<Internal> {
    let request = tasks::parse_request(url)?;
    if let Some(action) = request.action {
        ACTIONS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(action);
        return Some(Internal::Redirect(tasks::view_url(
            request.sort,
            request.desc,
            None,
        )));
    }
    let rows = LATEST
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    Some(Internal::Html(tasks::tasks_page(
        &rows,
        request.sort,
        request.desc,
        request.message.as_deref(),
    )))
}

/// The queued actions.
pub(crate) fn take_actions() -> Vec<TaskAction> {
    std::mem::take(&mut *ACTIONS.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Remembers the last sample's rows (empty: sampling stopped).
pub(crate) fn set_latest(rows: Vec<Row>) {
    *LATEST.lock().unwrap_or_else(PoisonError::into_inner) = rows;
}

/// Asks for `--task-snapshot`.
pub(crate) fn set_snapshot(ms: u64) {
    *SNAPSHOT_MS.lock().unwrap_or_else(PoisonError::into_inner) = Some(ms);
}

/// The `--task-snapshot` delay, if asked for.
pub(crate) fn snapshot() -> Option<u64> {
    *SNAPSHOT_MS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The snapshot was printed.
pub(crate) fn snapshot_done() {
    *SNAPSHOT_MS.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_are_queued_and_answered_with_the_table() {
        take_actions();
        match internal_page("rustomium://tasks/end?pid=42&sort=cpu&desc=1") {
            Some(Internal::Redirect(to)) => {
                assert_eq!(to, "rustomium://tasks/?sort=cpu&desc=1");
            }
            _ => panic!("expected a redirect"),
        }
        assert_eq!(take_actions(), [TaskAction::End { pid: 42 }]);
        assert!(take_actions().is_empty());
        match internal_page("rustomium://tasks/") {
            Some(Internal::Html(html)) => assert!(html.contains("Task manager")),
            _ => panic!("expected the page"),
        }
        assert!(internal_page("rustomium://settings/").is_none());
    }
}
