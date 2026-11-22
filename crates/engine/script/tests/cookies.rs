//! `document.cookie`, `navigator.cookieEnabled` and the Cookie Store API on
//! top of the embedder's cookie interface ([`ViewHost::cookies`] /
//! [`ViewHost::set_cookie`]). The fake host below is a minimal jar (name →
//! value, `Max-Age=0` / past `Expires` delete); the real policy (site lock,
//! `HttpOnly`, `Secure`, prefixes) lives in the network service and is
//! tested there.

use std::cell::RefCell;
use std::rc::Rc;

use rustomium_script::{CookieInfo, Page, PageOptions, ViewHost};

#[derive(Debug, Default)]
struct FakeJar {
    cookies: RefCell<Vec<CookieInfo>>,
    writes: RefCell<Vec<(String, String)>>,
}

impl ViewHost for FakeJar {
    fn cookies(&self, url: &str) -> Vec<CookieInfo> {
        assert!(url.starts_with("https://site.test/"), "{url}");
        self.cookies.borrow().clone()
    }

    fn set_cookie(&self, url: &str, cookie: &str) {
        self.writes
            .borrow_mut()
            .push((url.to_owned(), cookie.to_owned()));
        let mut parts = cookie.split(';');
        let pair = parts.next().unwrap_or("");
        let (name, value) = pair.split_once('=').unwrap_or(("", pair));
        let (name, value) = (name.trim().to_owned(), value.trim().to_owned());
        let delete = parts.any(|a| {
            let a = a.trim().to_ascii_lowercase();
            a == "max-age=0" || a.starts_with("expires=thu, 01 jan 1970")
        });
        let mut jar = self.cookies.borrow_mut();
        jar.retain(|c| c.name != name);
        if !delete {
            jar.push(CookieInfo {
                name,
                value,
                path: "/".into(),
                same_site: "strict".into(),
                ..CookieInfo::default()
            });
        }
    }
}

fn run(url: &str, script: &str) -> (Vec<String>, Rc<FakeJar>) {
    let jar = Rc::new(FakeJar::default());
    jar.cookies.borrow_mut().push(CookieInfo {
        name: "pre".into(),
        value: "1".into(),
        path: "/".into(),
        same_site: "lax".into(),
        ..CookieInfo::default()
    });
    let view: Rc<dyn ViewHost> = jar.clone();
    let mut page = Page::new(PageOptions {
        url: url.into(),
        view: Some(view),
        ..PageOptions::default()
    });
    page.feed(&format!(
        "<!doctype html><body><script>(async function () {{\n\
         const log = (...a) => console.log(a.join(' '));\n\
         try {{ {script} }} catch (e) {{ log('error', e.name, e.message); }}\n}})();</script>"
    ));
    page.finish();
    page.run_virtual(100.0);
    let out = page
        .take_console()
        .into_iter()
        .filter(|m| m.level == "log")
        .map(|m| m.text)
        .collect();
    (out, jar)
}

#[test]
fn document_cookie_reads_and_writes_through_the_host() {
    let (out, jar) = run(
        "https://site.test/page",
        r#"
        log(navigator.cookieEnabled);
        log(document.cookie);
        document.cookie = 'a=b; Path=/';
        document.cookie = 'nameless';
        log(document.cookie);
        document.cookie = 'a=; Max-Age=0';
        log(document.cookie);
        // Cookie-averse documents (no browsing context) have no cookies.
        const d = document.implementation.createHTMLDocument('x');
        d.cookie = 'z=1';
        log(JSON.stringify(d.cookie));
        "#,
    );
    assert_eq!(
        out,
        [
            "true",
            "pre=1",
            "pre=1; a=b; nameless",
            "pre=1; nameless",
            "\"\""
        ]
    );
    let writes = jar.writes.borrow();
    assert_eq!(writes.len(), 3, "{writes:?}");
    assert!(writes.iter().all(|(u, _)| u == "https://site.test/page"));
}

#[test]
fn non_http_documents_have_no_cookies() {
    let (out, jar) = run(
        "file:///C:/page.html",
        "document.cookie = 'a=1'; log(JSON.stringify(document.cookie));",
    );
    assert_eq!(out, ["\"\""]);
    assert!(jar.writes.borrow().is_empty());
}

#[test]
fn cookie_store_api() {
    let (out, jar) = run(
        "https://site.test/page",
        r#"
        log(typeof cookieStore, cookieStore instanceof EventTarget, String(cookieStore));
        const seen = [];
        cookieStore.addEventListener('change', (e) => seen.push(
            e.changed.map((c) => '+' + c.name + '=' + c.value).concat(e.deleted.map((c) => '-' + c.name)).join(',')));
        const pre = await cookieStore.get('pre');
        log(pre.name, pre.value, pre.path, pre.sameSite, String(pre.domain), String(pre.expires));
        log(String(await cookieStore.get('missing')));
        await cookieStore.set('k', 'v');
        await cookieStore.set({ name: 'o', value: 'w', path: '/x', sameSite: 'lax' });
        log((await cookieStore.getAll()).map((c) => c.name).join());
        await cookieStore.delete('k');
        log(document.cookie);
        for (const bad of [['a;b', 'v'], ['', ''], [' a', 'v']]) {
          try { await cookieStore.set(bad[0], bad[1]); log('accepted', bad[0]); }
          catch (e) { log(e.name); }
        }
        try { await cookieStore.set({ name: '__Host-x', value: '1', path: '/p' }); } catch (e) { log(e.name); }
        try { await cookieStore.get({ url: 'https://other.test/' }); } catch (e) { log(e.name); }
        await Promise.resolve();
        log(seen.join(' '));
        "#,
    );
    assert_eq!(
        out,
        [
            "object true [object CookieStore]",
            "pre 1 / lax null null",
            "null",
            "pre,k,o",
            "pre=1; o=w",
            "TypeError",
            "TypeError",
            "TypeError",
            "TypeError",
            "TypeError",
            "+k=v +o=w -k"
        ]
    );
    let writes = jar.writes.borrow();
    assert_eq!(writes[0].1, "k=v; Path=/; Secure; SameSite=Strict");
    assert_eq!(writes[1].1, "o=w; Path=/x/; Secure; SameSite=Lax");
    assert!(
        writes[2]
            .1
            .starts_with("k=; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 GMT"),
        "{}",
        writes[2].1
    );
}
