//! The built-in developer tools (F12): pages o `rustomium://devtools`
//! (`rustomium_features::devtools`) connected to in-process clients of
//! the protocol hub (`rustomium_devtools::Hub::connect_local`).
//!
//! A frontend is a tab of its own (in a developer tools window, or a
//! headless tab with `--auto-open-devtools-for-tabs`) whose renderer has
//! the host bridge (`Tab::set_devtools_frontend`). Its page posts batches
//! of protocol commands ([`Frontends::message`]); they run on the local
//! client attached to the inspected tab, and what the hub queued for the
//! client goes back to the page in batches ([`Frontends::deliver`]).
//!
//! Security: the bridge exists only in frontend renderers (each tab has
//! its own renderer process; web pages cannot navigate to `rustomium:`
//! pages, and frontend tabs never navigate elsewhere), only messages from
//! the frontend document reach the hub (`Tab::poll` checks the tab, its
//! URL and its renderer's lock), the browser alone decides which tab a
//! frontend inspects, and the hub only runs the console and network
//! methods for local clients (`rustomium_devtools::builtin_method_allowed`).

use rustomium_devtools::{Host, Hub};

use super::Browser;

/// Most commands taken from one message of a frontend page.
const MAX_COMMANDS: usize = 1000;
/// Largest batch posted to a frontend page at once (JSON bytes; one big
/// message goes alone).
const MAX_BATCH: usize = 4 * 1024 * 1024;
/// Most messages of a frontend page kept before its client is connected.
const MAX_INBOX: usize = 100;

/// One developer tools page.
#[derive(Debug)]
struct Frontend {
    /// The tab showing the page.
    page: u64,
    /// The tab it inspects.
    inspected: u64,
    /// Its client of the hub (`None`: not connected yet).
    client: Option<u64>,
    /// Messages of the page not handled yet.
    inbox: Vec<String>,
    /// The page loaded a new document: start over with a new client.
    reset: bool,
}

/// The open developer tools pages.
#[derive(Debug, Default)]
pub(crate) struct Frontends {
    list: Vec<Frontend>,
    /// Pages whose inspected tab went away (their windows close).
    closed: Vec<u64>,
}

impl Frontends {
    /// Attaches page tab `page` to tab `inspected` (connected at the next
    /// [`Frontends::receive`]).
    pub(crate) fn attach(&mut self, page: u64, inspected: u64) {
        self.list.retain(|f| f.page != page);
        self.list.push(Frontend {
            page,
            inspected,
            client: None,
            inbox: Vec::new(),
            reset: false,
        });
    }

    /// The page closed.
    pub(crate) fn detach(&mut self, hub: &mut Hub, host: &mut dyn Host, page: u64) {
        let Some(i) = self.list.iter().position(|f| f.page == page) else {
            return;
        };
        let f = self.list.remove(i);
        if let Some(c) = f.client {
            hub.disconnect_local(host, c);
        }
    }

    /// A message of page `page` (a command or an array of commands).
    pub(crate) fn message(&mut self, page: u64, data: String) {
        if let Some(f) = self.list.iter_mut().find(|f| f.page == page)
            && f.inbox.len() < MAX_INBOX
        {
            f.inbox.push(data);
        }
    }

    /// Page `page` loaded a new document (reloaded, or its renderer was
    /// replaced): it gets a fresh session.
    pub(crate) fn reloaded(&mut self, page: u64) {
        if let Some(f) = self.list.iter_mut().find(|f| f.page == page) {
            f.reset = true;
            f.inbox.clear();
        }
    }

    /// The page showing the tools of tab `inspected`, if open.
    pub(crate) fn page_of(&self, inspected: u64) -> Option<u64> {
        self.list
            .iter()
            .find(|f| f.inspected == inspected)
            .map(|f| f.page)
    }

    /// Whether any page is open.
    pub(crate) fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// Pages whose inspected tab went away since the last call.
    pub(crate) fn take_closed(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.closed)
    }

    /// Connects new pages and runs the pages' commands.
    pub(crate) fn receive(&mut self, hub: &mut Hub, host: &mut dyn Host) {
        let mut gone = Vec::new();
        for f in &mut self.list {
            if f.reset {
                f.reset = false;
                if let Some(c) = f.client.take() {
                    hub.disconnect_local(host, c);
                }
            }
            if f.client.is_none() {
                f.client = hub.connect_local(host, f.inspected);
                if f.client.is_none() {
                    gone.push(f.page);
                    continue;
                }
            }
            let Some(client) = f.client else { continue };
            for data in std::mem::take(&mut f.inbox) {
                for command in commands(&data) {
                    if !hub.local_message(host, client, &command) {
                        break;
                    }
                }
            }
        }
        self.close(&gone);
    }

    /// Posts what the hub queued to the pages.
    pub(crate) fn deliver(&mut self, hub: &mut Hub, browser: &mut dyn Browser) {
        let mut gone = Vec::new();
        for f in &self.list {
            let Some(client) = f.client else { continue };
            let Some(out) = hub.take_local(client) else {
                gone.push(f.page);
                continue;
            };
            let mut messages = out.messages;
            if out.dropped > 0 {
                messages.push(format!(
                    "{{\"method\":\"Rustomium.eventsDropped\",\"params\":{{\"count\":{}}}}}",
                    out.dropped
                ));
            }
            if let Some(tab) = browser.tab_mut(f.page) {
                for batch in batches(messages) {
                    tab.devtools_post(batch);
                }
            }
            if out.closed {
                gone.push(f.page);
            }
        }
        self.close(&gone);
    }

    fn close(&mut self, pages: &[u64]) {
        for page in pages {
            if let Some(i) = self.list.iter().position(|f| f.page == *page) {
                self.list.remove(i);
                self.closed.push(*page);
            }
        }
    }
}

/// The commands of a page message: a JSON object, or an array of them
/// (at most [`MAX_COMMANDS`]).
fn commands(data: &str) -> Vec<String> {
    match serde_json::from_str::<serde_json::Value>(data) {
        Ok(serde_json::Value::Array(list)) => list
            .into_iter()
            .take(MAX_COMMANDS)
            .map(|c| c.to_string())
            .collect(),
        Ok(v @ serde_json::Value::Object(_)) => vec![v.to_string()],
        // The hub answers malformed messages with an error.
        _ => vec![data.to_owned()],
    }
}

/// Network events the pages do not use (`loadingFinished` carries the
/// size): left out, there can be thousands.
fn unused(message: &str) -> bool {
    message.starts_with("{\"method\":\"Network.dataReceived\"")
}

/// Joins messages into JSON arrays of at most [`MAX_BATCH`] bytes.
fn batches(messages: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut batch = String::new();
    for m in messages {
        if unused(&m) {
            continue;
        }
        if !batch.is_empty() && batch.len() + m.len() + 2 > MAX_BATCH {
            batch.push(']');
            out.push(std::mem::take(&mut batch));
        }
        batch.push(if batch.is_empty() { '[' } else { ',' });
        batch.push_str(&m);
    }
    if !batch.is_empty() {
        batch.push(']');
        out.push(batch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_messages_become_commands() {
        assert_eq!(
            commands(r#"[{"id":1,"method":"Runtime.enable"},{"id":2,"method":"Log.enable"}]"#),
            vec![
                r#"{"id":1,"method":"Runtime.enable"}"#.to_owned(),
                r#"{"id":2,"method":"Log.enable"}"#.to_owned()
            ]
        );
        assert_eq!(commands(r#"{"id":3,"method":"x"}"#).len(), 1);
        assert_eq!(commands("nonsense"), vec!["nonsense".to_owned()]);
        let many = format!(
            "[{}]",
            vec![r#"{"id":1,"method":"m"}"#; MAX_COMMANDS + 5].join(",")
        );
        assert_eq!(commands(&many).len(), MAX_COMMANDS);
    }

    #[test]
    fn messages_go_out_in_bounded_batches() {
        assert!(batches(Vec::new()).is_empty());
        let out = batches(vec![
            r#"{"id":1,"result":{}}"#.into(),
            r#"{"method":"Network.dataReceived","params":{}}"#.into(),
            r#"{"method":"Network.loadingFinished","params":{}}"#.into(),
        ]);
        assert_eq!(
            out,
            vec![r#"[{"id":1,"result":{}},{"method":"Network.loadingFinished","params":{}}]"#]
        );
        let big = format!("{{\"id\":1,\"result\":\"{}\"}}", "x".repeat(MAX_BATCH / 3));
        let out = batches(vec![big.clone(), big.clone(), big.clone(), big]);
        assert_eq!(out.len(), 2);
        for b in &out {
            assert!(b.len() <= MAX_BATCH);
            assert!(serde_json::from_str::<serde_json::Value>(b).is_ok());
        }
    }

    #[test]
    fn frontends_follow_their_pages() {
        let mut f = Frontends::default();
        f.attach(10, 1);
        f.attach(11, 2);
        assert_eq!(f.page_of(2), Some(11));
        assert_eq!(f.page_of(3), None);
        for i in 0..MAX_INBOX + 10 {
            f.message(10, format!("{i}"));
        }
        assert_eq!(f.list[0].inbox.len(), MAX_INBOX);
        f.reloaded(10);
        assert!(f.list[0].inbox.is_empty() && f.list[0].reset);
        f.close(&[10]);
        assert_eq!(f.take_closed(), vec![10]);
        assert!(f.take_closed().is_empty());
        assert!(!f.is_empty());
    }
}
