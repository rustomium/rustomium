//! The Web Locks lock manager (<https://w3c.github.io/web-locks/>): one per
//! storage key, shared by every renderer, so locks work across tabs and
//! processes. Requests are queued per lock name in arrival order and
//! granted in order: an exclusive request when no lock of the name is held,
//! a shared one when no exclusive lock is held (and every request before it
//! was granted). Locks of a client (a renderer connection) are released when
//! it goes away; renderers release those of a closed document or worker.

use std::collections::{BTreeMap, HashMap, VecDeque};

use crate::protocol::{Event, LockInfo};

/// One request (held or queued).
#[derive(Debug, Clone)]
struct Entry {
    client: u64,
    request: u64,
    exclusive: bool,
    client_id: String,
}

impl Entry {
    fn info(&self, name: &str) -> LockInfo {
        LockInfo {
            name: name.to_owned(),
            exclusive: self.exclusive,
            client_id: self.client_id.clone(),
        }
    }
}

/// The locks and queues of one lock name.
#[derive(Debug, Default)]
struct Resource {
    held: Vec<Entry>,
    queue: VecDeque<Entry>,
}

impl Resource {
    fn grantable(&self, exclusive: bool) -> bool {
        if exclusive {
            self.held.is_empty()
        } else {
            self.held.iter().all(|e| !e.exclusive)
        }
    }

    fn is_empty(&self) -> bool {
        self.held.is_empty() && self.queue.is_empty()
    }
}

/// The lock managers of all storage keys.
#[derive(Debug, Default)]
pub(crate) struct Locks {
    /// By storage key, then lock name (sorted for `query()` snapshots in
    /// a stable order).
    managers: HashMap<String, BTreeMap<String, Resource>>,
    /// Where each request is: (client, request) → (key, name).
    index: HashMap<(u64, u64), (String, String)>,
}

/// An event to send to a client.
pub(crate) type Out = Vec<(u64, Event)>;

impl Locks {
    /// "Request a lock" for `client` (see [`crate::protocol::Post::LockRequest`]).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request(
        &mut self,
        key: &str,
        client: u64,
        request: u64,
        name: String,
        exclusive: bool,
        if_available: bool,
        steal: bool,
        client_id: String,
        out: &mut Out,
    ) {
        if self.index.contains_key(&(client, request)) {
            return;
        }
        let entry = Entry {
            client,
            request,
            exclusive,
            client_id,
        };
        let manager = self.managers.entry(key.to_owned()).or_default();
        let res = manager.entry(name.clone()).or_default();
        if steal {
            // The held locks are released (their holders are told), and
            // this one takes their place before the queue.
            for e in res.held.drain(..) {
                self.index.remove(&(e.client, e.request));
                out.push((e.client, Event::LockStolen { request: e.request }));
            }
            res.held.push(entry);
            self.index
                .insert((client, request), (key.to_owned(), name.clone()));
            out.push((client, Event::LockGranted { request }));
            self.process(key, &name, out);
            return;
        }
        if if_available && !(res.queue.is_empty() && res.grantable(exclusive)) {
            out.push((client, Event::LockNotAvailable { request }));
            if res.is_empty() {
                manager.remove(&name);
            }
            return;
        }
        res.queue.push_back(entry);
        self.index
            .insert((client, request), (key.to_owned(), name.clone()));
        self.process(key, &name, out);
    }

    /// Grants the queued requests of `name` that can be, in order.
    fn process(&mut self, key: &str, name: &str, out: &mut Out) {
        let Some(manager) = self.managers.get_mut(key) else {
            return;
        };
        let Some(res) = manager.get_mut(name) else {
            return;
        };
        while let Some(first) = res.queue.front() {
            if !res.grantable(first.exclusive) {
                break;
            }
            let e = res.queue.pop_front().expect("front exists");
            out.push((e.client, Event::LockGranted { request: e.request }));
            res.held.push(e);
        }
        if res.is_empty() {
            manager.remove(name);
        }
        if manager.is_empty() {
            self.managers.remove(key);
        }
    }

    /// Releases a held lock or drops a queued request of `client` (the
    /// callback settled, the signal aborted, the realm went away).
    pub(crate) fn release(&mut self, client: u64, request: u64, out: &mut Out) {
        let Some((key, name)) = self.index.remove(&(client, request)) else {
            return;
        };
        if let Some(res) = self.managers.get_mut(&key).and_then(|m| m.get_mut(&name)) {
            res.held
                .retain(|e| !(e.client == client && e.request == request));
            res.queue
                .retain(|e| !(e.client == client && e.request == request));
        }
        self.process(&key, &name, out);
    }

    /// Releases everything a client holds or waits for (it went away).
    pub(crate) fn remove_client(&mut self, client: u64, out: &mut Out) {
        let requests: Vec<u64> = self
            .index
            .keys()
            .filter(|(c, _)| *c == client)
            .map(|(_, r)| *r)
            .collect();
        for r in requests {
            self.release(client, r, out);
        }
    }

    /// `query()`: the held and pending locks of `key`.
    pub(crate) fn snapshot(&self, key: &str) -> (Vec<LockInfo>, Vec<LockInfo>) {
        let mut held = Vec::new();
        let mut pending = Vec::new();
        if let Some(manager) = self.managers.get(key) {
            for (name, res) in manager {
                held.extend(res.held.iter().map(|e| e.info(name)));
                pending.extend(res.queue.iter().map(|e| e.info(name)));
            }
        }
        (held, pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn granted(out: &Out) -> Vec<u64> {
        out.iter()
            .filter_map(|(_, e)| match e {
                Event::LockGranted { request } => Some(*request),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn exclusive_locks_are_granted_in_order() {
        let mut l = Locks::default();
        let mut out = Vec::new();
        l.request(
            "o",
            1,
            1,
            "a".into(),
            true,
            false,
            false,
            "c1".into(),
            &mut out,
        );
        l.request(
            "o",
            2,
            2,
            "a".into(),
            true,
            false,
            false,
            "c2".into(),
            &mut out,
        );
        assert_eq!(granted(&out), vec![1]);
        out.clear();
        l.release(1, 1, &mut out);
        assert_eq!(granted(&out), vec![2]);
        let (held, pending) = l.snapshot("o");
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].client_id, "c2");
        assert!(pending.is_empty());
    }

    #[test]
    fn shared_locks_wait_behind_exclusive_requests() {
        let mut l = Locks::default();
        let mut out = Vec::new();
        l.request(
            "o",
            1,
            1,
            "a".into(),
            false,
            false,
            false,
            "c".into(),
            &mut out,
        );
        l.request(
            "o",
            1,
            2,
            "a".into(),
            false,
            false,
            false,
            "c".into(),
            &mut out,
        );
        l.request(
            "o",
            1,
            3,
            "a".into(),
            true,
            false,
            false,
            "c".into(),
            &mut out,
        );
        l.request(
            "o",
            1,
            4,
            "a".into(),
            false,
            false,
            false,
            "c".into(),
            &mut out,
        );
        assert_eq!(granted(&out), vec![1, 2]);
        out.clear();
        l.release(1, 1, &mut out);
        l.release(1, 2, &mut out);
        assert_eq!(granted(&out), vec![3]);
        out.clear();
        l.release(1, 3, &mut out);
        assert_eq!(granted(&out), vec![4]);
    }

    #[test]
    fn if_available_steal_and_client_removal() {
        let mut l = Locks::default();
        let mut out = Vec::new();
        l.request(
            "o",
            1,
            1,
            "a".into(),
            true,
            false,
            false,
            "c".into(),
            &mut out,
        );
        l.request(
            "o",
            2,
            2,
            "a".into(),
            true,
            true,
            false,
            "d".into(),
            &mut out,
        );
        assert!(matches!(
            out[1],
            (2, Event::LockNotAvailable { request: 2 })
        ));
        out.clear();
        l.request(
            "o",
            2,
            3,
            "a".into(),
            true,
            false,
            true,
            "d".into(),
            &mut out,
        );
        assert!(matches!(out[0], (1, Event::LockStolen { request: 1 })));
        assert_eq!(granted(&out), vec![3]);
        out.clear();
        l.request(
            "o",
            1,
            4,
            "a".into(),
            true,
            false,
            false,
            "c".into(),
            &mut out,
        );
        l.remove_client(2, &mut out);
        assert_eq!(granted(&out), vec![4]);
        // Other storage keys are separate.
        out.clear();
        l.request(
            "p",
            2,
            5,
            "a".into(),
            true,
            false,
            false,
            "d".into(),
            &mut out,
        );
        assert_eq!(granted(&out), vec![5]);
    }
}
