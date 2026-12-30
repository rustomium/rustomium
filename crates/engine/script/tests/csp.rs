//! Content Security Policy in a page: scripts, styles, handlers, `eval()`,
//! frames, forms, inheritance, and the violations the page sees.

use std::cell::RefCell;
use std::rc::Rc;

use rustomium_bindings::policies::{Policies, set_policies};
use rustomium_script::{
    FetchId, FetchResponse, FrameDocument, FrameOptions, Host, Page, PageOptions,
};

const URL: &str = "https://a.test/dir/page.html";

/// Serves a script that logs its own URL, and the frame documents given
/// (URL, policy, HTML); notes what was asked for.
#[derive(Debug, Default)]
struct Server {
    frames: Vec<(&'static str, &'static str, &'static str)>,
    requested: Rc<RefCell<Vec<String>>>,
}

impl Host for Server {
    fn fetch(&mut self, url: &str, _id: FetchId) -> FetchResponse {
        self.requested.borrow_mut().push(url.to_owned());
        FetchResponse::Ready(format!("console.log('ran {url}');"))
    }

    fn fetch_sync(&mut self, url: &str) -> Option<String> {
        self.requested.borrow_mut().push(url.to_owned());
        Some(format!("console.log('ran {url}');"))
    }

    fn fetch_frame_with(&mut self, url: &str, _: FetchId, _: FrameOptions) -> FetchResponse {
        self.requested.borrow_mut().push(url.to_owned());
        let Some((_, policy, html)) = self.frames.iter().find(|(u, _, _)| *u == url) else {
            return FetchResponse::Failed;
        };
        FetchResponse::Document(Box::new(FrameDocument {
            policies: policies(url, policy, ""),
            ..FrameDocument::new(url, *html)
        }))
    }
}

fn policies(url: &str, enforce: &str, report_only: &str) -> Policies {
    Policies::from_headers(url, &|name| {
        let value = match name {
            "content-security-policy" => enforce,
            "content-security-policy-report-only" => report_only,
            _ => "",
        };
        (!value.is_empty()).then(|| value.to_owned())
    })
}

/// Logs the violations of a document.
const WATCH: &str = r#"<script nonce=n>
  document.addEventListener('securitypolicyviolation', (e) => {
    const target = e.target === document ? 'document' : e.target.localName;
    console.log(['violation', e.effectiveDirective, e.blockedURI, target, e.disposition].join(' '));
  });
</script>"#;

struct Run {
    log: Vec<String>,
    requested: Vec<String>,
    page: Page,
}

fn run_with(
    enforce: &str,
    report_only: &str,
    frames: &[(&'static str, &'static str, &'static str)],
    html: &str,
) -> Run {
    let requested = Rc::new(RefCell::new(Vec::new()));
    let mut page = Page::new(PageOptions {
        url: URL.into(),
        host: Box::new(Server {
            frames: frames.to_vec(),
            requested: requested.clone(),
        }),
        ..PageOptions::default()
    });
    page.set_step_limit(Some(50_000_000));
    let document = page.with_dom(|_, d| d);
    set_policies(
        page.env(),
        Some(document),
        policies(URL, enforce, report_only),
    );
    page.with_vm(rustomium_bindings::csp::sandbox_page);
    page.load(html, 2000.0);
    let mut log: Vec<String> = page
        .take_console()
        .into_iter()
        .filter(|m| m.level == "log")
        .map(|m| m.text)
        .collect();
    log.sort();
    let requested = requested.borrow().clone();
    Run {
        log,
        requested,
        page,
    }
}

fn run(enforce: &str, html: &str) -> Vec<String> {
    run_with(enforce, "", &[], html).log
}

#[test]
fn nonces_hashes_and_hosts_decide_about_scripts() {
    // (The digest is that of `console.log('hashed')`.)
    let log = run(
        "script-src 'nonce-n' 'sha256-HASH' https://cdn.test/lib/"
            .replace("HASH", &digest("console.log('hashed')"))
            .as_str(),
        &format!(
            r#"{WATCH}
        <script>console.log('plain')</script>
        <script nonce=other>console.log('wrong nonce')</script>
        <script nonce=n>console.log('nonce')</script>
        <script>console.log('hashed')</script>
        <script src=https://cdn.test/lib/a.js></script>
        <script src=https://cdn.test/other/a.js onerror="console.log('handler')"></script>
        <script src=https://evil.test/b.js?secret#x></script>
        <script src=https://evil.test/c.js nonce=n></script>"#
        ),
    );
    assert_eq!(
        log,
        [
            "hashed",
            "nonce",
            "ran https://cdn.test/lib/a.js",
            "ran https://evil.test/c.js",
            "violation script-src-attr inline script enforce",
            "violation script-src-elem https://cdn.test/other/a.js document enforce",
            "violation script-src-elem https://evil.test/b.js?secret document enforce",
            "violation script-src-elem inline script enforce",
            "violation script-src-elem inline script enforce",
        ]
    );
}

fn digest(text: &str) -> String {
    let d = rustomium_integrity::Algorithm::Sha256.digest(text.as_bytes());
    rustomium_integrity::base64::encode(&d)
}

/// Google's style of policy: what a script with the nonce inserts may run,
/// what the parser inserts may not.
#[test]
fn strict_dynamic_trusts_what_trusted_scripts_insert() {
    let r = run_with(
        "object-src 'none'; base-uri 'self'; script-src 'nonce-n' 'strict-dynamic' \
         'report-sample' 'unsafe-eval' 'unsafe-inline' https: http:",
        "",
        &[],
        &format!(
            r#"{WATCH}
        <script src=https://cdn.test/listed.js></script>
        <script nonce=n>
          const s = document.createElement('script');
          s.src = 'https://cdn.test/inserted.js';
          document.head.append(s);
          const i = document.createElement('script');
          i.text = "console.log('inline inserted')";
          document.head.append(i);
          document.write('<script src=https://cdn.test/written.js><\/script>');
          console.log(eval('1 + 1'));
        </script>
        <script type=module nonce=n>import 'https://cdn.test/module.js';</script>"#
        ),
    );
    assert_eq!(
        r.log,
        [
            "2",
            "inline inserted",
            "ran https://cdn.test/inserted.js",
            "ran https://cdn.test/module.js",
            "violation script-src-elem https://cdn.test/listed.js document enforce",
            "violation script-src-elem https://cdn.test/written.js document enforce",
        ]
    );
}

#[test]
fn eval_and_its_relatives_need_unsafe_eval() {
    let html = format!(
        r#"{WATCH}<script nonce=n>
        const t = (name, f) => {{ try {{ console.log(name, f()); }} catch (e) {{ console.log(name, e.name); }} }};
        t('eval', () => eval('1'));
        t('indirect', () => (0, eval)('2'));
        t('eval of a number', () => eval(3));
        t('Function', () => new Function('return 4')());
        t('generator', () => (function* () {{}}).constructor('yield 5')().next().value);
        t('timeout', () => setTimeout("console.log('string timer')", 0) > 0);
        setTimeout(() => console.log('function timer'), 0);
        const bytes = new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]);
        t('wasm', () => new WebAssembly.Module(bytes) + '');
        WebAssembly.compile(bytes).then(() => console.log('compiled'), (e) => console.log('compile', e.name));
        t('validate', () => WebAssembly.validate(bytes));
    </script>"#
    );
    let refused = run("script-src 'nonce-n'", &html);
    assert_eq!(
        refused,
        [
            "Function EvalError",
            "compile CompileError",
            "eval EvalError",
            "eval of a number 3",
            "function timer",
            "generator EvalError",
            "indirect EvalError",
            "timeout false",
            "validate true",
            "violation script-src eval document enforce",
            "violation script-src eval document enforce",
            "violation script-src eval document enforce",
            "violation script-src eval document enforce",
            "violation script-src eval document enforce",
            "violation script-src wasm-eval document enforce",
            "violation script-src wasm-eval document enforce",
            "wasm CompileError",
        ]
    );
    let wasm = run("script-src 'nonce-n' 'wasm-unsafe-eval'", &html);
    assert!(wasm.contains(&"compiled".to_owned()), "{wasm:?}");
    assert!(wasm.contains(&"eval EvalError".to_owned()), "{wasm:?}");
    let allowed = run("script-src 'nonce-n' 'unsafe-eval'", &html);
    assert!(
        allowed
            .iter()
            .all(|l| !l.contains("Error") && !l.contains("violation")),
        "{allowed:?}"
    );
    assert!(allowed.contains(&"string timer".to_owned()));
}

#[test]
fn handlers_and_style_attributes() {
    let html = format!(
        r#"{WATCH}<p id=p onclick="console.log('clicked')" style="color: rgb(1, 2, 3)">x</p>
        <style>p {{ width: 7px }}</style><style nonce=n>p {{ height: 8px }}</style>
        <script nonce=n>
          p.click();
          console.log('attribute', p.style.color);
          p.style.color = 'red';
          p.style.cssText += '; margin: 1px';
          console.log('cssom', p.style.color, p.style.marginTop);
          p.setAttribute('style', 'color: blue');
          console.log('set', p.style.color, p.getAttribute('style'));
          console.log('sheets', [...document.styleSheets].map((s) => s.cssRules[0].cssText).join());
        </script>"#
    );
    assert_eq!(
        run("default-src 'nonce-n'", &html),
        [
            "attribute ",
            "cssom red 1px",
            "set  color: blue",
            "sheets p { height: 8px; }",
            "violation script-src-attr inline p enforce",
            "violation style-src-attr inline p enforce",
            "violation style-src-attr inline p enforce",
            "violation style-src-elem inline style enforce",
        ]
    );
    let hashes = format!(
        "script-src 'nonce-n' 'unsafe-hashes' 'sha256-{}'; style-src-attr 'unsafe-inline'; \
         style-src-elem 'nonce-n'",
        digest("console.log('clicked')")
    );
    assert_eq!(
        run(&hashes, &html),
        [
            "attribute rgb(1, 2, 3)",
            "clicked",
            "cssom red 1px",
            "set blue color: blue",
            "sheets p { height: 8px; }",
            "violation style-src-elem inline style enforce",
        ]
    );
}

/// An attribute that is no event handler content attribute is not looked at
/// and never runs; one that a policy refuses leaves the handler there is.
#[test]
fn only_known_handlers_count() {
    let html = r#"<p id=p onfoo="console.log('foo ran')" onfullscreenchange="console.log('no')"
           onclick="console.log('clicked')"></p>
        <script nonce=n>
          const fire = (e, ...types) => types.forEach((t) => e.dispatchEvent(new Event(t)));
          p.setAttribute('onbar', "console.log('bar ran')");
          fire(p, 'foo', 'bar', 'fullscreenchange', 'click');
          const m = document.createElementNS('http://www.w3.org/1998/Math/MathML', 'math');
          m.setAttribute('onclick', "console.log('math')");
          fire(m, 'click');
          const other = document.createElementNS('urn:x', 'y');
          other.setAttribute('onclick', "console.log('other')");
          fire(other, 'click');
          const d = document.createElement('div');
          d.onclick = () => console.log('property');
          d.setAttribute('onclick', "console.log('attribute')");
          fire(d, 'click');
          d.removeAttribute('onclick');
          fire(d, 'click');
          console.log('after', d.onclick);
        </script>"#;
    assert_eq!(
        run("", html),
        ["after null", "attribute", "clicked", "math"]
    );
    let watched = format!("{WATCH}{html}");
    assert_eq!(
        run("script-src 'unsafe-inline' 'nonce-n'", &watched),
        [
            "after null",
            "property",
            "violation script-src-attr inline document enforce",
            "violation script-src-attr inline document enforce",
            "violation script-src-attr inline p enforce",
        ]
    );
}

/// DevTools that are attached hear of what a policy blocks when it happens.
#[test]
fn devtools_hear_of_violations() {
    let mut r = run_with("script-src 'nonce-n'", "", &[], "<p id=p></p>");
    r.page.devtools_enable(Some(1));
    r.page
        .eval("p.setAttribute('onclick', 'console.log(1)')")
        .expect("eval");
    let (events, _) = r.page.devtools_take_out();
    let entries: Vec<_> = events
        .iter()
        .filter(|(method, _)| method == "Log.entryAdded")
        .collect();
    assert_eq!(entries.len(), 1, "{events:?}");
    assert!(entries[0].1.contains("Executing an inline event handler"));
}

#[test]
fn report_only_policies_block_nothing() {
    let r = run_with(
        "",
        "default-src 'none'; script-src 'report-sample'; report-uri /r",
        &[],
        &format!(
            r#"{}<script>
            document.addEventListener('securitypolicyviolation', (e) => {{
              console.log(e.violatedDirective, e.blockedURI, e.disposition, e.sample, e.documentURI,
                e.originalPolicy, e.statusCode, e.lineNumber > 0, e.bubbles, e.composed);
            }});
          </script><script src=https://cdn.test/a.js></script>
          <script>eval("console.log('evaluated')")</script>"#,
            ""
        ),
    );
    let policy = "default-src 'none'; script-src 'report-sample'; report-uri /r";
    let tail = |sample: &str| format!("report {sample} {URL} {policy} 200");
    assert_eq!(
        r.log
            .iter()
            .filter(|l| !l.starts_with("script-src"))
            .collect::<Vec<_>>(),
        ["evaluated", "ran https://cdn.test/a.js"]
    );
    for (directive, blocked, sample) in [
        (
            "script-src-elem",
            "inline",
            "eval(\"console.log('evaluated')\")",
        ),
        ("script-src", "eval", "console.log('evaluated')"),
        ("script-src-elem", "https://cdn.test/a.js", ""),
    ] {
        let start = format!("{directive} {blocked} {}", tail(sample));
        assert!(
            r.log.iter().any(|l| l.starts_with(&start)),
            "{start} in {:#?}",
            r.log
        );
    }
}

/// A `<meta>` policy counts from where it is, only in the head, and cannot
/// report or sandbox.
#[test]
fn meta_policies_apply_to_what_follows() {
    let log = run(
        "",
        r#"<head><script>console.log('before')</script>
        <meta http-equiv=content-security-policy content="script-src 'nonce-n'; sandbox; frame-ancestors 'none'; report-uri /x">
        <script>console.log('after')</script>
        <script nonce=n>
          console.log('nonce', origin);
          document.querySelector('meta').remove();
          const s = document.createElement('script');
          s.text = "console.log('still blocked')";
          document.head.append(s);
        </script></head>
        <body><meta http-equiv=content-security-policy content="script-src 'none'">
        <script nonce=n>console.log('body meta ignored')</script>"#,
    );
    assert_eq!(log, ["before", "body meta ignored", "nonce https://a.test"]);
}

#[test]
fn nonces_are_hidden_from_attributes() {
    let log = run(
        "script-src 'nonce-n'",
        r#"<div nonce=n id=d></div><script nonce=n id=s>
          console.log(s.getAttribute('nonce') === '', s.nonce, document.querySelectorAll('[nonce=n]').length);
          console.log('clone', s.cloneNode().nonce);
          s.setAttribute('nonce', 'm');
          console.log('set', s.nonce);
          const c = document.createElement('script');
          c.nonce = 'n';
          c.text = "console.log('by property')";
          document.head.append(c);
        </script>"#,
    );
    assert_eq!(log, ["by property", "clone n", "set m", "true n 0"]);
}

#[test]
fn documents_without_a_url_of_their_own_inherit() {
    let r = run_with(
        "script-src 'nonce-n'; frame-src 'self' blob: data:",
        "",
        &[(
            "https://a.test/other.html",
            "",
            "<script>console.log('own policy')</script>",
        )],
        r#"<iframe srcdoc="<script>parent.console.log('srcdoc')</script><script nonce=n>parent.console.log('srcdoc nonce')</script>"></iframe>
        <iframe id=blank></iframe>
        <iframe src=/other.html></iframe>
        <iframe src=https://b.test/x.html></iframe>
        <script nonce=n>
          document.addEventListener('securitypolicyviolation', (e) => console.log(e.effectiveDirective, e.blockedURI));
          const d = blank.contentDocument;
          const s = d.createElement('script');
          s.text = "parent.console.log('about:blank')";
          d.body.append(s);
        </script>"#,
    );
    assert_eq!(
        r.log,
        ["frame-src https://b.test", "own policy", "srcdoc nonce"]
    );
    assert!(!r.requested.iter().any(|u| u.contains("b.test")));
}

#[test]
fn frame_ancestors_and_refused_frames() {
    let r = run_with(
        "",
        "",
        &[
            (
                "https://b.test/no.html",
                "frame-ancestors 'self'",
                "<script>console.log('shown')</script>",
            ),
            (
                "https://b.test/yes.html",
                "frame-ancestors https://a.test",
                "<script>console.log('allowed')</script>",
            ),
        ],
        r#"<iframe src=https://b.test/no.html id=n onload="console.log('load')"></iframe>
        <iframe src=https://b.test/yes.html></iframe>
        <script>onload = () => {
          try { console.log(n.contentWindow.document.body.textContent); } catch (e) { console.log(e.name); }
        };</script>"#,
    );
    assert_eq!(r.log, ["SecurityError", "allowed", "load"]);
}

#[test]
fn sandboxed_documents() {
    let r = run_with(
        "sandbox allow-scripts",
        "",
        &[(
            "https://a.test/box.html",
            "sandbox allow-scripts",
            "<script>console.log('frame', origin)</script>",
        )],
        r#"<script>
          console.log('page', origin);
        </script><iframe src=/box.html></iframe>"#,
    );
    assert_eq!(r.log, ["frame null", "page null"]);
}

#[test]
fn base_urls_forms_and_upgrades() {
    let r = run_with(
        "base-uri 'self'; form-action https://a.test/ok; upgrade-insecure-requests",
        "",
        &[],
        r#"<script>
          document.addEventListener('securitypolicyviolation', (e) => console.log(e.effectiveDirective, e.blockedURI));
        </script>
        <base href=https://evil.test/><script src=x.js id=x></script>
        <script src=http://c.test/up.js></script>
        <script>
          const a = document.createElement('a'); a.href = 'y.html'; document.head.append(a);
          console.log(a.href);
          console.log(x.src);
        </script>
        <form id=f action=https://evil.test/post></form><script>f.submit()</script>"#,
    );
    assert_eq!(
        r.log,
        [
            "base-uri https://evil.test/",
            "form-action https://evil.test/post?",
            "https://a.test/dir/x.js",
            "https://a.test/dir/y.html",
            "ran https://a.test/dir/x.js",
            "ran https://c.test/up.js",
        ]
    );
}

#[test]
fn trusted_type_policy_names() {
    let html = r#"<script>
        document.addEventListener('securitypolicyviolation', (e) => console.log(e.effectiveDirective, e.blockedURI, e.sample));
        for (const n of ['one', 'one', 'two']) {
          try { trustedTypes.createPolicy(n, {}); console.log('made', n); } catch (e) { console.log(n, e.name); }
        }
      </script>"#;
    assert_eq!(
        run("trusted-types one", html),
        [
            "made one",
            "one TypeError",
            "trusted-types trusted-types-policy one",
            "trusted-types trusted-types-policy two",
            "two TypeError",
        ]
    );
    assert_eq!(
        run("trusted-types * 'allow-duplicates'", html),
        ["made one", "made one", "made two"]
    );
}

/// A page without a policy keeps none of the bookkeeping.
#[test]
fn pages_without_a_policy_are_left_alone() {
    let r = run_with(
        "",
        "",
        &[],
        "<style>p{}</style><p style='color:red' onclick='1' nonce=n>x</p><script nonce=n>console.log(document.querySelector('p').getAttribute('nonce'), eval('5'))</script>",
    );
    assert_eq!(r.log, ["n 5"]);
    assert!(!rustomium_bindings::csp::settle(r.page.env()));
    let document = r.page.with_dom(|_, d| d);
    assert!(rustomium_bindings::csp::policies_of(r.page.env(), Some(document)).is_none());
}

/// `require-trusted-types-for 'script'`: strings are refused at the sinks,
/// trusted values and what a default policy makes of strings are not.
#[test]
fn trusted_types_at_the_sinks() {
    let html = |script: &str| {
        format!(
            r#"{WATCH}<div id=d></div><script nonce=n>
        const attempt = (name, f) => {{
          try {{ f(); console.log(name + ' done'); }} catch (e) {{ console.log(name + ' ' + e.name); }}
        }};
        {script}</script>"#
        )
    };
    let policy = "script-src 'nonce-n' 'unsafe-eval'; require-trusted-types-for 'script'";
    let log = run(
        policy,
        &html(
            "const p = trustedTypes.createPolicy('p', { createHTML: (s) => s, createScript: (s) => s });
             attempt('html', () => { d.innerHTML = '<b>x</b>'; });
             attempt('trusted html', () => { d.innerHTML = p.createHTML('<b>x</b>'); });
             attempt('attribute', () => { d.setAttribute('onclick', 'f()'); });
             attempt('eval', () => eval('1'));
             attempt('trusted eval', () => eval(p.createScript('1')));
             attempt('text', () => { d.textContent = 'x'; });",
        ),
    );
    assert_eq!(
        log,
        [
            "attribute TypeError",
            "eval EvalError",
            "html TypeError",
            "text done",
            "trusted eval done",
            "trusted html done",
            "violation require-trusted-types-for trusted-types-sink document enforce",
            "violation require-trusted-types-for trusted-types-sink document enforce",
            "violation require-trusted-types-for trusted-types-sink document enforce",
        ]
    );
    let log = run(
        policy,
        &html(
            "trustedTypes.createPolicy('default', { createHTML: (s) => s.replace('x', 'y') });
             attempt('html', () => { d.innerHTML = 'x'; });
             console.log(d.innerHTML);",
        ),
    );
    assert_eq!(log, ["html done", "y"]);
    // Report-only blocks nothing.
    let r = run_with(
        "",
        policy,
        &[],
        &html("attempt('html', () => { d.innerHTML = 'x'; });"),
    );
    assert_eq!(
        r.log,
        [
            "html done",
            "violation require-trusted-types-for trusted-types-sink document report",
        ]
    );
}

/// `javascript:` URLs run in the document that is there, unless a policy or
/// another origin forbids it.
#[test]
fn javascript_urls() {
    let html = format!(
        r#"{WATCH}<iframe src="javascript:parent.console.log('frame')"></iframe>
        <form id=f action="javascript:console.log('form')"></form>
        <script nonce=n>
          location.href = "javascript:console.log('location')";
          onload = () => f.submit();
        </script>"#
    );
    assert_eq!(run("", &html), ["form", "frame", "location"]);
    assert_eq!(
        run("script-src 'nonce-n'", &html),
        [
            "violation script-src-elem inline document enforce",
            "violation script-src-elem inline document enforce",
            "violation script-src-elem inline iframe enforce",
        ]
    );
    // (The form's own directive.)
    assert_eq!(
        run("form-action 'none'", &html),
        [
            "frame",
            "location",
            "violation form-action javascript document enforce",
        ]
    );
    // The document of another origin is not run into.
    let r = run_with(
        "",
        "",
        &[("https://b.test/", "", "<p>other")],
        r#"<iframe id=i src="https://b.test/"></iframe>
        <script>
          onload = () => { i.src = "javascript:parent.console.log('in')"; };
        </script>"#,
    );
    assert_eq!(r.log, [""; 0]);
}

/// Reports give the lines of the document, and of the script that set the
/// source of an element.
#[test]
fn violations_say_where() {
    let log = run(
        "script-src 'nonce-n'; connect-src 'none'",
        "<script nonce=n>\naddEventListener('securitypolicyviolation', (e) =>\n \
         console.log(e.blockedURI + ' ' + e.lineNumber + ':' + e.columnNumber));</script>\n\
         <p><script nonce=n>\n\n try { eval('1'); } catch {}</script>\n<script>x</script>",
    );
    assert_eq!(log, ["eval 6:8", "inline 7:9"]);
}

/// A style that a script gave to an element goes with its clone; one that
/// was refused does not come back.
#[test]
fn clones_keep_what_scripts_set() {
    let log = run(
        "script-src 'nonce-n'; style-src 'none'",
        r#"<div id=a></div><div id=b style="color: red"></div>
        <script nonce=n>
          a.style.color = 'green';
          console.log('a ' + a.cloneNode(true).style.color);
          console.log('b ' + b.cloneNode(true).style.color);
        </script>"#,
    );
    assert_eq!(log, ["a green", "b "]);
}

/// Dangling markup must not lend a script the nonce of the next.
#[test]
fn nonces_of_mangled_tags_do_not_count() {
    let log = run(
        "script-src 'nonce-n'",
        &format!(
            "{WATCH}<script x x nonce=n>console.log('twice')</script>\
             <script x='<script' nonce=n>console.log('swallowed')</script>"
        ),
    );
    assert_eq!(
        log,
        [
            "violation script-src-elem inline script enforce",
            "violation script-src-elem inline script enforce",
        ]
    );
}

#[test]
fn objects_and_modules_of_other_types() {
    let log = run(
        "script-src 'nonce-n' https:; object-src 'none'; connect-src 'none'",
        &format!(
            r#"{WATCH}<object type=application/x-any></object>
        <script nonce=n>
          for (const type of ['text', 'json']) {{
            import('https://cdn.test/' + type, {{ with: {{ type }} }})
              .catch((e) => console.log(type + ' ' + e.name));
          }}
        </script>"#
        ),
    );
    assert_eq!(
        log,
        [
            "json TypeError",
            "text TypeError",
            "violation connect-src https://cdn.test/json document enforce",
            "violation connect-src https://cdn.test/text document enforce",
            "violation object-src  document enforce",
        ]
    );
}

/// The handlers of a frame's elements see the frame's window, and a script
/// that writes from a promise job writes where the parser is.
#[test]
fn scripts_run_in_the_right_window_and_place() {
    let r = run_with(
        "",
        "",
        &[(
            "https://a.test/frame.html",
            "",
            "<script>window.name2 = 'inner'</script>\
             <img onerror=\"parent.console.log('handler ' + window.name2)\">\
             <script>document.querySelector('img').dispatchEvent(new Event('error'))</script>",
        )],
        r#"<script>window.name2 = 'outer';
          Promise.resolve().then(() => document.write('<p id=w>'));</script>
        <iframe src=/frame.html></iframe>
        <p id=after>
        <script>console.log(!!document.getElementById('w') && !!document.getElementById('after'));</script>"#,
    );
    assert_eq!(r.log, ["handler inner", "true"]);
}
