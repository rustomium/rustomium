//! The session history kept by `History` and the Navigation API
//! (`prelude.js`, `navigation.rs` in the bindings): entries, keys, the
//! `navigate` event and its interception, traversal, frames.

use std::collections::HashMap;

use rustomium_script::{FetchId, FetchResponse, Host, Page, PageOptions};

#[derive(Debug, Default)]
struct MapHost {
    files: HashMap<String, String>,
}

impl Host for MapHost {
    fn fetch(&mut self, url: &str, _id: FetchId) -> FetchResponse {
        let path = url.split(['?', '#']).next().unwrap_or(url);
        match self.files.iter().find(|(k, _)| path.ends_with(k.as_str())) {
            Some((_, v)) => FetchResponse::Ready(v.clone()),
            None => FetchResponse::Failed,
        }
    }

    fn fetch_sync(&mut self, url: &str) -> Option<String> {
        let path = url.split(['?', '#']).next().unwrap_or(url);
        self.files
            .iter()
            .find(|(k, _)| path.ends_with(k.as_str()))
            .map(|(_, v)| v.clone())
    }
}

fn run(files: &[(&str, &str)], html: &str) -> Vec<String> {
    let host = MapHost {
        files: files
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
    };
    let mut p = Page::new(PageOptions {
        url: "http://test/dir/page.html".into(),
        host: Box::new(host),
        ..PageOptions::default()
    });
    p.set_step_limit(Some(50_000_000));
    p.load(html, 0.0);
    p.run_until_idle();
    p.take_console()
        .into_iter()
        .filter(|m| m.level == "log" || m.level == "error")
        .map(|m| m.text)
        .collect()
}

/// pushState, fragment navigations and replace keep `entries()`,
/// `currentEntry`, keys and `history.length` consistent, and fire
/// `navigate` (cancelable) and `currententrychange` in order.
#[test]
fn same_document_entries_and_events() {
    let out = run(
        &[],
        "<script>
          onload = () => setTimeout(() => {
            const log = [];
            navigation.onnavigate = (e) => log.push('navigate ' + e.navigationType + ' ' + e.hashChange + ' ' + e.destination.sameDocument);
            navigation.oncurrententrychange = (e) => log.push('change ' + e.navigationType + ' ' + e.from.index);
            const first = navigation.currentEntry;
            history.pushState(1, '', '?a');
            location.hash = 'x';
            navigation.navigate('#y', { history: 'replace', state: 5 });
            const keys = navigation.entries().map((n) => n.key);
            console.log(log.join('|'));
            console.log(navigation.entries().length, history.length, navigation.currentEntry.index,
              navigation.currentEntry.getState(), location.search + location.hash,
              keys[0] === first.key, new Set(keys).size, navigation.canGoBack, navigation.canGoForward);
            // A canceled navigation changes nothing.
            navigation.onnavigate = (e) => e.preventDefault();
            location.hash = 'z';
            console.log(location.hash, navigation.entries().length);
          }, 0);
        </script>",
    );
    assert_eq!(
        out,
        [
            "navigate push false true|change push 0|navigate push true true|change push 1|navigate replace true true|change replace -1",
            "3 3 2 5 ?a#y true 3 true false",
            "#y 3",
        ]
    );
}

/// `intercept()` turns a navigation into a same-document one: it commits
/// before the handlers run, `finished` waits for them, and a newer
/// navigation aborts the older one (`AbortError`, `navigateerror`).
#[test]
fn intercept_commit_finish_and_abort() {
    let out = run(
        &[],
        "<script>
          onload = () => setTimeout(async () => {
            const log = [];
            let release;
            navigation.onnavigate = (e) => {
              const n = e.destination.url.split('/').pop();
              e.signal.onabort = () => log.push('abort ' + n);
              e.intercept({ handler: () => n === 'one' ? new Promise((r) => { release = r; }) : undefined });
            };
            navigation.onnavigatesuccess = () => log.push('success ' + location.pathname.split('/').pop());
            navigation.onnavigateerror = (e) => log.push('error ' + e.error.name);
            const one = navigation.navigate('one');
            one.committed.then(() => log.push('committed one ' + location.pathname.split('/').pop()));
            one.finished.catch((e) => log.push('finished one ' + e.name));
            await Promise.resolve();
            const two = navigation.navigate('two');
            await two.finished;
            release();
            console.log(log.join('|'));
            console.log(navigation.entries().length, navigation.transition);
          }, 0);
        </script>",
    );
    assert_eq!(
        out,
        [
            "committed one one|abort one|error AbortError|finished one AbortError|success two",
            "3 null",
        ]
    );
}

/// Same-document traversal: `navigation.back()` restores the URL and
/// `history.state`, fires `popstate`, and resolves with the entry.
#[test]
fn same_document_traversal() {
    let out = run(
        &[],
        "<script>
          onload = () => setTimeout(async () => {
            history.pushState('s1', '', '#1');
            history.pushState('s2', '', '#2');
            const log = [];
            onpopstate = (e) => log.push('popstate ' + e.state);
            navigation.onnavigate = (e) => log.push('navigate ' + e.navigationType + ' ' + e.destination.index + ' ' + e.cancelable);
            const r = navigation.back();
            const entry = await r.finished;
            log.push('finished ' + entry.index + ' ' + location.hash + ' ' + history.state);
            await navigation.traverseTo(navigation.entries()[0].key).finished;
            log.push('at ' + navigation.currentEntry.index + ' ' + location.hash + ' ' + history.state + ' ' + navigation.canGoForward);
            console.log(log.join('|'));
          }, 0);
        </script>",
    );
    assert_eq!(
        out,
        [
            "navigate traverse 1 true|popstate s1|finished 1 #1 s1|navigate traverse 0 true|popstate null|at 0  null true"
        ]
    );
}

/// A frame keeps its session history across its documents: a push adds an
/// entry, a reload keeps key and id, `activation` describes how the
/// document was reached, and `back()` loads the previous document.
#[test]
fn frame_session_history_across_documents() {
    let out = run(
        &[("blank.html", "<p>x</p>")],
        "<iframe id=i src=blank.html></iframe><script>
          const step = (f) => new Promise((r) => { i.onload = () => setTimeout(() => r(f()), 0); });
          onload = () => setTimeout(async () => {
            const w0 = i.contentWindow;
            const k0 = w0.navigation.currentEntry.key;
            w0.navigation.navigate('blank.html?2');
            await step(() => {});
            const n = i.contentWindow.navigation;
            console.log(n.entries().length, n.currentEntry.index, n.entries()[0].key === k0,
              n.activation.navigationType, n.activation.from.key === k0, n.canGoBack);
            const key = n.currentEntry.key, id = n.currentEntry.id;
            n.reload();
            await step(() => {});
            const m = i.contentWindow.navigation;
            console.log(m.currentEntry.key === key, m.currentEntry.id === id, m.activation.navigationType);
            m.back();
            await step(() => {});
            const b = i.contentWindow.navigation;
            console.log(b.currentEntry.index, b.currentEntry.key === k0, i.contentWindow.location.search === '',
              b.activation.navigationType, b.canGoForward);
          }, 0);
        </script>",
    );
    assert_eq!(
        out,
        [
            "2 1 true push true true",
            "true true reload",
            "0 true true traverse true"
        ]
    );
}

/// Removing a frame from its `navigate` listener rejects the navigation
/// with the frame realm's `AbortError`; `pageshow` follows `load`.
#[test]
fn detach_in_navigate_and_pageshow() {
    let out = run(
        &[("blank.html", "<p>x</p>")],
        "<iframe id=i src=blank.html></iframe><script>
          const log = [];
          addEventListener('pageshow', (e) => log.push('pageshow ' + e.persisted + ' ' + (e instanceof PageTransitionEvent)));
          onload = () => { log.push('load'); setTimeout(async () => {
            const w = i.contentWindow;
            w.navigation.onnavigate = () => i.remove();
            const r = w.navigation.navigate('#1');
            await r.committed.catch((e) => log.push('committed ' + e.name + ' ' + (e instanceof w.DOMException)));
            await r.finished.catch((e) => log.push('finished ' + e.name));
            console.log(log.join('|'));
          }, 0); };
        </script>",
    );
    assert_eq!(
        out,
        ["load|pageshow false true|committed AbortError true|finished AbortError"]
    );
}

/// A navigable keeps at most 50 session history entries: pushes past the
/// limit drop the oldest (which are disposed), so a page that keeps
/// changing `location.hash` (perf.webkit.org's router) does not make
/// every same-document navigation walk and save an ever longer list.
#[test]
fn session_history_is_bounded() {
    let out = run(
        &[],
        "<script>
          onload = () => setTimeout(() => {
            const first = navigation.currentEntry;
            let disposed = 0;
            first.ondispose = () => disposed++;
            for (let i = 0; i < 300; i++) {
              if (i % 2) location.hash = 'h' + i;
              else history.pushState({ i }, '', '?p' + i);
            }
            const e = navigation.entries();
            console.log(history.length, e.length, navigation.currentEntry.index, disposed,
              history.state, e[0].url.slice(e[0].url.indexOf('?')));
            history.back();
            setTimeout(() => console.log(location.search + location.hash, history.state && history.state.i), 0);
          }, 0);
        </script>",
    );
    assert_eq!(out, ["50 50 49 1 null ?p250", "?p298 298"]);
}
