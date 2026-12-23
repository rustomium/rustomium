use super::*;

const PAGE: &str = "https://example.com/dir/page.html";

fn list(header: &str) -> PolicyList {
    PolicyList::from_headers(PAGE, &|n| {
        (n == "content-security-policy").then(|| header.to_owned())
    })
}

fn url(u: &str) -> Url {
    Url::parse(u).unwrap()
}

fn allows(header: &str, effective: Effective, u: &str) -> bool {
    !list(header)
        .request(&Request::plain(effective), &url(u), false)
        .blocked
}

fn image(sources: &str, u: &str) -> bool {
    allows(&format!("img-src {sources}"), Effective::ImgSrc, u)
}

#[test]
fn parsing() {
    let l =
        list(" Default-Src 'self' ;; img-src *; IMG-SRC 'none';\timg-src x , script-src a.com,");
    assert_eq!(l.policies.len(), 2);
    assert_eq!(l.policies[0].directives.len(), 2);
    assert_eq!(l.policies[0].directives[0].name, "default-src");
    assert_eq!(l.policies[0].directives[1].sources, [Source::Star]);
    assert_eq!(l.policies[1].text, "script-src a.com");
    assert!(list("").is_empty() && list(" ; , ;").is_empty());
    // A directive that is not ASCII is dropped, not the policy.
    assert_eq!(
        list("img-src é; font-src a").policies[0].directives.len(),
        1
    );
}

#[test]
fn both_dispositions() {
    let l = PolicyList::from_headers(PAGE, &|n| match n {
        "content-security-policy" => Some("img-src 'self'".into()),
        "content-security-policy-report-only" => Some("img-src 'none'".into()),
        _ => None,
    });
    let r = Request::plain(Effective::ImgSrc);
    let own = l.request(&r, &url("https://example.com/a"), false);
    assert!(!own.blocked);
    assert_eq!(own.hits.len(), 1);
    let other = l.request(&r, &url("https://other.com/a"), false);
    assert!(other.blocked);
    assert_eq!(other.hits.len(), 2);
}

#[test]
fn hosts() {
    assert!(image("example.com", "https://example.com/x"));
    assert!(image("EXAMPLE.com", "https://example.com/x"));
    assert!(!image("example.com", "https://www.example.com/x"));
    assert!(image("*.example.com", "https://a.b.example.com/x"));
    assert!(!image("*.example.com", "https://example.com/x"));
    assert!(!image("*.example.com", "https://notexample.com/x"));
    assert!(image("https://*", "https://any.org/x"));
    assert!(!image("https://*", "http://any.org/x"));
    // Without a scheme: the page's (or better).
    assert!(!image("other.com", "http://other.com/x"));
    assert!(image("http://other.com", "https://other.com/x"));
    assert!(image("127.0.0.1", "https://127.0.0.1/x"));
    assert!(image("my_cdn.example.com", "https://my_cdn.example.com/x"));
}

#[test]
fn ports() {
    assert!(!image("example.com", "https://example.com:8443/"));
    assert!(image("example.com:443", "https://example.com/"));
    assert!(image("example.com:*", "https://example.com:8443/"));
    assert!(image("*:*", "https://example.com:8443/"));
    assert!(image("example.com:8443", "https://example.com:8443/"));
    assert!(!image("example.com:8443", "https://example.com/"));
    assert!(image("http://example.com:80", "https://example.com/"));
    // `localhost:3000` is a host and a port, not a scheme.
    assert!(image("http://localhost:3000", "http://localhost:3000/a"));
    assert!(matches!(
        Source::parse("localhost:3000"),
        Some(Source::Host(_))
    ));
}

#[test]
fn paths() {
    assert!(image("example.com/a", "https://example.com/a"));
    assert!(!image("example.com/a", "https://example.com/a/b"));
    assert!(image("example.com/a/", "https://example.com/a/b/c"));
    assert!(!image("example.com/a/", "https://example.com/a"));
    assert!(!image("example.com/A", "https://example.com/a"));
    assert!(image("example.com/%61", "https://example.com/a?q"));
    assert!(image("example.com/a?x=1", "https://example.com/a?x=2"));
    assert!(image("example.com/", "https://example.com/a"));
    // After a redirect the path does not count, the host does.
    let l = list("img-src example.com/a other.com/b");
    let r = Request::plain(Effective::ImgSrc);
    assert!(!l.request(&r, &url("https://other.com/c"), true).blocked);
    assert!(l.request(&r, &url("https://third.com/b"), true).blocked);
}

#[test]
fn schemes_and_keywords() {
    assert!(image("*", "http://any.org/x"));
    assert!(!image("*", "data:image/png,"));
    assert!(!image("*", "blob:https://example.com/1"));
    assert!(image("data:", "data:image/png,"));
    assert!(image("blob:", "blob:https://example.com/1"));
    assert!(!image("'self'", "blob:https://example.com/1"));
    assert!(image("http:", "https://any.org/x"));
    assert!(!image("https:", "http://any.org/x"));
    assert!(image("'SELF'", "https://example.com/x"));
    assert!(!image("'self'", "http://example.com/x"));
    assert!(!image("'none'", "https://example.com/x"));
    assert!(image("'none' 'self'", "https://example.com/x"));
    assert!(!image("", "https://example.com/x"));
    // Without quotes `self` is a host.
    assert!(!image("self", "https://example.com/x"));
}

#[test]
fn self_of_an_insecure_page() {
    let l = PolicyList::from_headers("http://example.com/", &|n| {
        (n == "content-security-policy").then(|| "default-src 'self'; connect-src 'self'".into())
    });
    let ok = |u: &str| {
        !l.request(&Request::plain(Effective::ConnectSrc), &url(u), false)
            .blocked
    };
    assert!(ok("http://example.com/a"));
    assert!(ok("https://example.com/a"));
    assert!(ok("ws://example.com/a"));
    assert!(ok("wss://example.com/a"));
    assert!(!ok("http://example.com:81/a"));
}

#[test]
fn websockets() {
    let connect = |s: &str, u: &str| allows(&format!("connect-src {s}"), Effective::ConnectSrc, u);
    assert!(connect("'self'", "wss://example.com/s"));
    assert!(!connect("'self'", "ws://example.com/s"));
    assert!(connect("wss://chat.com", "wss://chat.com/s"));
    assert!(connect("wss:", "wss://chat.com/s"));
    assert!(connect("*", "wss://chat.com/s"));
    assert!(!connect("chat.org", "wss://chat.com/s"));
}

#[test]
fn fallbacks() {
    let own = "https://example.com/x";
    let other = "https://other.com/x";
    for e in [
        Effective::ScriptSrcElem,
        Effective::StyleSrcElem,
        Effective::ImgSrc,
        Effective::FontSrc,
        Effective::ConnectSrc,
        Effective::MediaSrc,
        Effective::ObjectSrc,
        Effective::FrameSrc,
        Effective::WorkerSrc,
        Effective::ManifestSrc,
    ] {
        assert!(allows("default-src 'self'", e, own));
        assert!(!allows("default-src 'self'", e, other), "{e:?}");
        // The more specific one replaces it.
        let p = format!("default-src 'none'; {} other.com", e.name());
        assert!(allows(&p, e, other), "{e:?}");
        assert!(allows("base-uri 'none'; form-action 'none'", e, other));
    }
    assert!(!allows(
        "default-src *; child-src 'none'",
        Effective::FrameSrc,
        own
    ));
    assert!(allows(
        "child-src 'none'; frame-src *",
        Effective::FrameSrc,
        own
    ));
    assert!(!allows(
        "default-src *; script-src 'none'",
        Effective::WorkerSrc,
        own
    ));
    assert!(allows(
        "script-src 'none'; child-src *",
        Effective::WorkerSrc,
        own
    ));
    // Not fetch directives: nothing stands in for them.
    assert!(!list("default-src 'none'").base(&url(own)).blocked);
    assert!(allows("default-src 'none'", Effective::FormAction, own));
}

#[test]
fn scripts() {
    let run = |header: &str, r: Request<'_>| {
        !list(header)
            .request(&r, &url("https://cdn.com/x.js"), false)
            .blocked
    };
    let script = Request {
        effective: Effective::ScriptSrcElem,
        nonce: "abc",
        integrity: "",
        parser_inserted: true,
    };
    assert!(run("script-src 'nonce-abc'", script));
    assert!(!run("script-src 'nonce-ABC'", script));
    assert!(!run("script-src 'self'", script));
    assert!(run("default-src 'nonce-abc'", script));
    let plain = Request {
        nonce: "",
        ..script
    };
    assert!(!run(
        "script-src 'nonce-abc' 'strict-dynamic' https:",
        plain
    ));
    let dynamic = Request {
        parser_inserted: false,
        ..plain
    };
    assert!(run(
        "script-src 'nonce-abc' 'strict-dynamic' https:",
        dynamic
    ));
    assert!(run("script-src 'nonce-abc' https:", plain));
    // Digests of the integrity metadata: all of them must be listed.
    let sri = Request {
        integrity: "sha256-YWJj sha256-ZGVm",
        ..plain
    };
    assert!(run("script-src 'sha256-YWJj' 'sha256-ZGVm'", sri));
    assert!(!run("script-src 'sha256-YWJj'", sri));
    assert!(!run("script-src 'sha256-YWJj'", plain));
}

#[test]
fn workers_under_script_src() {
    let worker = |header: &str| allows(header, Effective::WorkerSrc, "https://example.com/w.js");
    assert!(worker("script-src 'nonce-a' 'strict-dynamic'"));
    assert!(!worker("script-src 'nonce-a'"));
    assert!(!worker("worker-src 'strict-dynamic'"));
}

#[test]
fn signature_keys() {
    let (a, b) = (
        "JrQLj5P/89iXES9+vFgrIy29clF9CC/oPPsw3c5D0bs=",
        "xDnP380zcL4rJ76rXYjeHlfMyPZEOqpJYjsjEppbuXE=",
    );
    let l = list(&format!("script-src 'ed25519-{a}'"));
    let ok = |integrity: &str| {
        let r = Request {
            integrity,
            ..Request::plain(Effective::ScriptSrcElem)
        };
        !l.request(&r, &url("https://example.com/x.js"), false)
            .blocked
    };
    assert!(ok(&format!("ed25519-{a}")));
    assert!(!ok(&format!("ed25519-{a} ed25519-{b}")));
    assert!(!ok(&format!("ed25519-{b}")));
    assert!(!ok("ed25519-???"));
    assert!(!ok(""));
}

#[test]
fn inline_code() {
    let ok = |header: &str, kind, nonce: Option<&str>, parser, text: &str| {
        !list(header).inline(kind, nonce, parser, text).blocked
    };
    let script = |h: &str| ok(h, Inline::Script, Some("abc"), true, "alert(1)");
    // The digest of `alert(1)`.
    let hash = "'sha256-bhHHL3z2vDgxUt0W3dWQOrprscmda2Y5pLsLg4GF+pI='";
    assert!(script("script-src 'unsafe-inline'"));
    assert!(!script("script-src 'self'"));
    assert!(script("script-src 'nonce-abc'"));
    assert!(!script("script-src 'nonce-x' 'unsafe-inline'"));
    assert!(!script("script-src 'strict-dynamic' 'unsafe-inline'"));
    assert!(script(&format!("script-src {hash}")));
    assert!(script(&format!("script-src {}", hash.replace('+', "-"))));
    assert!(ok(
        "script-src 'strict-dynamic'",
        Inline::Script,
        None,
        false,
        "x"
    ));

    let handler = |h: &str| ok(h, Inline::ScriptAttribute, None, false, "alert(1)");
    assert!(handler("script-src 'unsafe-inline'"));
    assert!(!handler(&format!("script-src {hash}")));
    assert!(handler(&format!("script-src {hash} 'unsafe-hashes'")));
    assert!(!handler("script-src 'strict-dynamic'"));
    assert!(handler(
        "script-src 'none'; script-src-attr 'unsafe-inline'"
    ));
    assert!(!script(
        "script-src-elem 'none'; script-src 'unsafe-inline'"
    ));

    let style = |h: &str| ok(h, Inline::Style, Some("abc"), true, "alert(1)");
    assert!(style("script-src 'none'"));
    assert!(!style("default-src 'self'"));
    // `'strict-dynamic'` is about scripts.
    assert!(style("style-src 'strict-dynamic' 'unsafe-inline'"));
    let attribute = |h: &str| ok(h, Inline::StyleAttribute, None, true, "alert(1)");
    assert!(!attribute(&format!("style-src {hash}")));
    assert!(attribute(&format!("style-src {hash} 'unsafe-hashes'")));
    assert!(attribute(
        "style-src 'none'; style-src-attr 'unsafe-inline'"
    ));
}

#[test]
fn string_compilation() {
    assert!(list("script-src 'self'").eval().blocked);
    assert!(list("default-src 'self'").eval().blocked);
    assert!(!list("script-src 'unsafe-eval'").eval().blocked);
    assert!(
        !list("script-src-elem 'none'; img-src 'none'")
            .eval()
            .blocked
    );
    assert!(list("script-src 'wasm-unsafe-eval'").eval().blocked);
    assert!(!list("script-src 'wasm-unsafe-eval'").wasm().blocked);
    assert!(list("script-src 'self' 'report-sample'").eval().hits[0].sample);
}

#[test]
fn ancestors() {
    let l = list("frame-ancestors 'self' https://*.parent.com");
    assert!(l.overrides_frame_options());
    let ok = |o: &[&str]| {
        let o: Vec<String> = o.iter().map(|s| (*s).to_owned()).collect();
        !l.frame_ancestors(&o).blocked
    };
    assert!(ok(&[]));
    assert!(ok(&["https://example.com"]));
    assert!(ok(&["https://a.parent.com", "https://example.com"]));
    assert!(!ok(&["https://a.parent.com", "https://evil.com"]));
    assert!(!ok(&["null"]));
    assert!(!list("default-src 'none'").overrides_frame_options());
}

#[test]
fn meta() {
    let mut l = PolicyList::default();
    l.add_meta(
        "script-src 'self'; frame-ancestors 'none'; sandbox; report-uri /r",
        PAGE,
    );
    assert_eq!(l.policies[0].directives.len(), 1);
    assert!(l.sandbox().is_empty() && !l.overrides_frame_options());
    l.add_meta("sandbox", PAGE);
    assert_eq!(l.policies.len(), 1);
    let r = Request::plain(Effective::ScriptSrcElem);
    assert!(!l.request(&r, &url("https://example.com/a"), false).blocked);
}

#[test]
fn guards() {
    let l = list("img-src 'self', img-src https:, upgrade-insecure-requests");
    let owner = GuardOwner::default();
    let g = l.guard(&Request::plain(Effective::ImgSrc), owner).unwrap();
    assert_eq!(g.redirect(&url("https://example.com/x")), (false, vec![]));
    assert_eq!(g.redirect(&url("https://b.com/x")), (true, vec![0]));
    assert_eq!(g.redirect(&url("http://b.com/x")), (true, vec![0, 1]));
    let mut u = url("http://b.com/x");
    g.upgrade(&mut u);
    assert_eq!(u.href(), "https://b.com/x");
    // Trusted without TLS: left alone.
    let mut u = url("http://localhost:8000/x");
    g.upgrade(&mut u);
    assert_eq!(u.href(), "http://localhost:8000/x");
    // Nothing to check for what a nonce already allowed.
    let l = list("script-src 'nonce-a'");
    let r = Request {
        nonce: "a",
        ..Request::plain(Effective::ScriptSrcElem)
    };
    assert!(l.guard(&r, owner).is_none());
}

#[test]
fn trusted_type_names() {
    let blocked = |h: &str, exists| list(h).trusted_type_policy("one", exists).blocked;
    assert!(!blocked("trusted-types one two", false));
    assert!(blocked("trusted-types one two", true));
    assert!(!blocked("trusted-types * 'allow-duplicates'", true));
    assert!(blocked("trusted-types two", false));
    assert!(blocked("trusted-types", false));
    assert!(blocked("trusted-types 'none'", false));
    assert!(!blocked("trusted-types 'none' one", false));
}

#[test]
fn report_targets() {
    let l = PolicyList::from_headers(PAGE, &|n| match n {
        "content-security-policy" => Some(
            "img-src a; report-uri /r https://log.com/x, img-src a; report-uri /r; report-to main"
                .into(),
        ),
        "reporting-endpoints" => Some("main=\"/reports\"".into()),
        _ => None,
    });
    assert_eq!(
        l.report_urls(&l.policies[0], PAGE),
        (
            false,
            vec!["https://example.com/r".into(), "https://log.com/x".into()]
        )
    );
    assert_eq!(
        l.report_urls(&l.policies[1], PAGE),
        (true, vec!["https://example.com/reports".into()])
    );
}

#[test]
fn warnings_name_what_is_ignored() {
    let w = list("script-src 'self' unsafe-inline! 'unsafe'; img-scr *").policies[0].warnings();
    assert_eq!(w.len(), 3, "{w:?}");
}

#[test]
fn urls_of_reports() {
    assert_eq!(reported_url("inline"), "inline");
    assert_eq!(reported_url("data:text/plain,secret"), "data");
    assert_eq!(reported_url("https://u:p@a.com/x?y#z"), "https://a.com/x?y");
}

#[test]
fn trusted_types_requirement() {
    let required = |h: &str| list(h).requires_trusted_types(false);
    assert!(required("require-trusted-types-for 'script'"));
    assert!(required("require-trusted-types-for 'SCRIPT'"));
    assert!(!required("require-trusted-types-for script"));
    assert!(!required("require-trusted-types-for"));
}

#[test]
fn objects_without_a_url() {
    let blocked = |h: &str| list(h).object_without_url().blocked;
    assert!(blocked("object-src 'none'"));
    assert!(blocked("object-src"));
    assert!(blocked("default-src 'none'"));
    assert!(!blocked("object-src 'self'"));
    assert!(!blocked("object-src 'none' https://a.test"));
    assert!(!blocked("img-src 'none'"));
}

#[test]
fn older_reporting_groups() {
    let l = PolicyList::from_headers("https://a.test/dir/", &|name| {
        match name {
            "content-security-policy" => Some("img-src 'none'; report-to g h"),
            "report-to" => Some(
                r#"{"group":"g","max_age":10,"endpoints":[{"url":"/r"}]}, {"group":"h","max_age":10,"endpoints":[{"url":"/s"}]}"#,
            ),
            _ => None,
        }
        .map(str::to_owned)
    });
    assert_eq!(
        l.report_urls(&l.policies[0], "https://a.test/dir/"),
        (true, vec!["https://a.test/r".to_owned()])
    );
}
