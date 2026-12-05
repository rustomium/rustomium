//! Small web-compat behaviours sites feature-test: inline style numbers
//! serialize with a leading zero (jQuery 1.x's `support.opacity` test
//! checks `/^0.55/` against `style="opacity:.55"` and otherwise installs IE
//! hooks that call `style.removeAttribute`), and `MediaError` exists.

use rustomium_script::{Page, PageOptions};

#[test]
fn inline_style_numbers_and_media_error() {
    let mut page = Page::new(PageOptions {
        url: "https://site.test/".into(),
        ..PageOptions::default()
    });
    page.feed(
        r#"<!doctype html><body><script>
    const d = document.createElement('div');
    d.innerHTML = '<a href="/a" style="top:1px;float:left;opacity:.55;">a</a>';
    const a = d.getElementsByTagName('a')[0];
    a.style.transform = 'translate(-.5px, .25em) scale(1.5)';
    a.style.background = 'url(a.5.png) .5px';
    a.style.setProperty('--x', '.5');
    console.log(JSON.stringify([a.style.opacity, a.style.cssFloat, a.style.transform,
      a.style.background, a.style.getPropertyValue('--x')]));
    console.log(typeof MediaError, MediaError.MEDIA_ERR_SRC_NOT_SUPPORTED);
    </script>"#,
    );
    page.finish();
    page.run_virtual(10.0);
    let out: Vec<String> = page.take_console().into_iter().map(|m| m.text).collect();
    assert_eq!(
        out,
        [
            r#"["0.55","left","translate(-0.5px, 0.25em) scale(1.5)","url(a.5.png) 0.5px",".5"]"#,
            "function 4"
        ]
    );
}

/// Standard interfaces scripts probe (`X.prototype`): an empty
/// `navigator.plugins` / `mimeTypes` (the HTML spec's fixed PDF viewer
/// lists, as the built-in viewer is on), `BarProp`,
/// `StyleSheet` and `screen.orientation`.
#[test]
fn probed_interfaces() {
    let mut page = Page::new(PageOptions {
        url: "https://site.test/".into(),
        ..PageOptions::default()
    });
    page.feed(
        r#"<!doctype html><body><script>
    console.log(String(navigator.plugins), navigator.plugins.length, navigator.mimeTypes.length,
      PluginArray.prototype === Object.getPrototypeOf(navigator.plugins), navigator.javaEnabled(),
      navigator.pdfViewerEnabled, locationbar.visible, String(toolbar),
      Object.getPrototypeOf(CSSStyleSheet.prototype) === StyleSheet.prototype,
      screen.orientation.type, screen.orientation.angle, [...navigator.plugins].length,
      typeof Plugin, typeof MimeType);
    try { new PluginArray(); } catch (e) { console.log(e.name); }
    const p = navigator.plugins, m = navigator.mimeTypes;
    console.log(p[0].name, p.item(4).name, p.namedItem('Chrome PDF Viewer') === p[1], p['WebKit built-in PDF'] === p[4],
      Object.keys(p).join(), p[0].length, p[0].filename, p[0].description, p[2][1].type, p[3].namedItem('application/pdf') === m[0],
      m[0].type, m[1].type, m['text/pdf'] === m[1], m[0].suffixes, m[0].enabledPlugin === p[0], m.item(5), navigator.plugins === p,
      p[0][0] === m[0], [...m].map((x) => x.type).join());
    </script>"#,
    );
    page.finish();
    page.run_virtual(10.0);
    let out: Vec<String> = page.take_console().into_iter().map(|m| m.text).collect();
    assert_eq!(
        out,
        [
            "[object PluginArray] 5 2 true false true true [object BarProp] true landscape-primary 0 5 function function",
            "TypeError",
            "PDF Viewer WebKit built-in PDF true true 0,1,2,3,4 2 internal-pdf-viewer Portable Document Format text/pdf true application/pdf text/pdf true pdf true null true true application/pdf,text/pdf"
        ]
    );
}

/// Ad scripts (ansa.it) read `arguments.callee.caller` and `f.caller` /
/// `f.arguments` of sloppy functions (the running activation's arguments
/// and caller, or null, as in Chrome), not the %ThrowTypeError% of
/// Function.prototype (strict functions keep it).
#[test]
fn sloppy_function_caller_and_arguments() {
    let mut page = Page::new(PageOptions {
        url: "https://site.test/".into(),
        ..PageOptions::default()
    });
    page.feed(
        r#"<!doctype html><body><script>
    function Agg() {
      this.length = Agg.arguments.length;
      for (var i = 0; i < this.length; i++) this[i + 1] = Agg.arguments[i];
      this.c = arguments.callee.caller;
    }
    var gg = new Agg();
    var mm = new Agg('a', 'b');
    function make() { return new Agg(); }
    console.log(gg.length, mm.length, mm[2], gg.c, make().c === make, Agg.caller, Agg.arguments,
      Object.getOwnPropertyNames(Agg).join());
    try { (function () { 'use strict'; }).caller; } catch (e) { console.log(e.name); }
    </script>"#,
    );
    page.finish();
    page.run_virtual(10.0);
    let out: Vec<String> = page.take_console().into_iter().map(|m| m.text).collect();
    assert_eq!(
        out,
        [
            "0 2 b null true null null length,name,arguments,caller,prototype",
            "TypeError"
        ]
    );
}

#[test]
fn console_text_applies_format_specifiers() {
    let mut page = Page::new(PageOptions {
        url: "https://site.test/".into(),
        ..PageOptions::default()
    });
    page.feed(
        "<!doctype html><script>\
         console.log('%c Loaded %s', 'color: red', 'ok');\
         console.log('%d items, %i%% done', 3.7, 50, 'extra');\
         console.log('%s and %s', 'one');\
         console.log('%o', {a: 1});\
         console.log('no format', 'b');\
         </script>",
    );
    page.finish();
    let out: Vec<String> = page.take_console().into_iter().map(|m| m.text).collect();
    assert_eq!(
        out,
        [
            " Loaded ok",
            "3 items, 50% done extra",
            "one and %s",
            "{a: 1}",
            "no format b",
        ]
    );
}

/// `Document`'s named properties (HTML "dom-document-nameditem"): named
/// `img`, `form`, `iframe`, `embed` and `object` elements are properties of
/// the document, without shadowing what the document and its prototypes
/// have (`<img name=createElement>` left `document.createElement` alone).
#[test]
fn document_named_properties() {
    let mut page = Page::new(PageOptions {
        url: "https://site.test/".into(),
        ..PageOptions::default()
    });
    page.feed(
        r#"<!doctype html><body><img name=createElement><img name=title><img name=pic id=picid>
    <form name=f1></form><img name=two><img name=two><div name=notme id=divid></div><script>
    const r = [typeof document.createElement, typeof document.title,
      document.pic instanceof HTMLImageElement, document.picid === document.pic,
      document.f1 instanceof HTMLFormElement, document.two.length, document.two instanceof HTMLCollection,
      document.notme, document.divid, 'pic' in document, Object.getOwnPropertyNames(document).includes('f1')];
    document.body.appendChild(Object.assign(document.createElement('img'), { name: 'two' }));
    r.push(document.two.length, document.createElement('p').localName);
    console.log(JSON.stringify(r));
    </script>"#,
    );
    page.finish();
    page.run_virtual(10.0);
    let out: Vec<String> = page.take_console().into_iter().map(|m| m.text).collect();
    assert_eq!(
        out,
        [r#"["function","string",true,true,true,2,true,null,null,true,true,3,"p"]"#]
    );
}
