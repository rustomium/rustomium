//! The realms of a page share one media registry: an element's media
//! tasks, text track hook and fullscreen toggle must be those of its own
//! document's realm, not those of whichever realm registered last (an
//! `iframe` loaded after the main document's media).

use rustomium_bindings::media::MediaControl;
use rustomium_script::{FetchId, FetchResponse, Host, Page, PageOptions};

#[derive(Debug, Default)]
struct NoNet;

impl Host for NoNet {
    fn fetch(&mut self, _url: &str, _id: FetchId) -> FetchResponse {
        FetchResponse::Failed
    }

    fn fetch_sync(&mut self, _url: &str) -> Option<String> {
        None
    }
}

fn log(page: &mut Page) -> Vec<String> {
    page.take_console()
        .into_iter()
        .filter(|m| m.level == "log" || m.level == "error")
        .map(|m| m.text)
        .collect()
}

#[test]
fn media_hooks_follow_the_element_realm_not_the_last_iframe() {
    let mut p = Page::new(PageOptions {
        url: "https://a.test/".into(),
        host: Box::new(NoNet),
        ..PageOptions::default()
    });
    p.set_step_limit(Some(50_000_000));
    // The frame's media runs first: its realm makes the task runner and
    // registers its hooks after the main document's.
    p.load(
        r#"<!doctype html>
        <video id=v controls></video>
        <iframe id=f srcdoc="<script>
            const a = document.createElement('video');
            a.src = 'https://a.test/none.webm';
            a.textTracks.length;
            document.body.append(a);
            Element.prototype.requestFullscreen = function () {
              parent.console.log('frame realm requestFullscreen');
              return Promise.resolve();
            };
          </script>"></iframe>
        <script>
          Element.prototype.requestFullscreen = function () {
            console.log('main realm requestFullscreen', this === v);
            return Promise.resolve();
          };
          v.textTracks.addEventListener('addtrack', (e) =>
            console.log('addtrack', e instanceof TrackEvent, v.textTracks.length));
          f.addEventListener('load', () => {
            v.addEventListener('loadstart', (e) =>
              console.log('loadstart', e instanceof Event, Object.getPrototypeOf(e) === Event.prototype));
            v.src = 'https://a.test/main.webm';
            const t = document.createElement('track');
            t.kind = 'subtitles';
            v.append(t);
          });
        </script>"#,
        2000.0,
    );
    let out = log(&mut p);
    assert!(
        out.iter().any(|l| l == "loadstart true true"),
        "the main video's events are made in the main realm: {out:?}"
    );
    assert!(
        out.iter().any(|l| l == "addtrack true 1"),
        "the main video's track list hears about its <track>: {out:?}"
    );
    // The controls' fullscreen button uses the main realm's Fullscreen API
    // (page overrides of `requestFullscreen` show which realm's runs).
    let node = p.with_dom(|dom, doc| {
        dom.descendants(doc)
            .find(|&n| dom.get_attribute(n, "id") == Some("v"))
            .expect("video")
    });
    p.media_control(node, MediaControl::Fullscreen);
    p.run_virtual(500.0);
    let out = log(&mut p);
    assert_eq!(
        out,
        ["main realm requestFullscreen true"],
        "the fullscreen toggle uses the main realm's Fullscreen API"
    );
}
