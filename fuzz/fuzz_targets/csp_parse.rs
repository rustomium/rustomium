//! Parses arbitrary text as a Content Security Policy and asks it about
//! arbitrary URLs and code. Must never panic; an empty policy blocks
//! nothing.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rustomium_csp::{Effective, GuardOwner, Inline, PolicyList, Request};
use rustomium_url::Url;

const PAGE: &str = "https://example.com/dir/page";

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    // The input is "policy\0url\0code".
    let mut parts = text.splitn(3, '\0');
    let policy = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or("http://cdn.example.com/a/b.js");
    let code = parts.next().unwrap_or_default();
    let mut list = PolicyList::from_headers(PAGE, &|name| {
        name.starts_with("content-security-policy").then(|| policy.to_owned())
    });
    list.add_meta(policy, PAGE);
    let Ok(url) = Url::parse(target) else { return };
    for effective in [Effective::ScriptSrcElem, Effective::StyleSrcElem, Effective::ImgSrc, Effective::WorkerSrc] {
        let request = Request { nonce: code, integrity: code, ..Request::plain(effective) };
        let verdict = list.request(&request, &url, false);
        assert!(!list.is_empty() || verdict.hits.is_empty());
        if let Some(guard) = list.guard(&request, GuardOwner::default()) {
            let _ = guard.redirect(&url);
        }
    }
    for kind in [Inline::Script, Inline::ScriptAttribute, Inline::Style, Inline::StyleAttribute] {
        let _ = list.inline(kind, Some(code), true, code);
    }
    let _ = (list.eval(), list.wasm(), list.sandbox(), list.frame_ancestors(&[target.to_owned()]));
    for p in &list.policies {
        let _ = (p.warnings(), list.report_urls(p, PAGE));
    }
});
