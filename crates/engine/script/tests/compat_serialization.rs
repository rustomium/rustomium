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
/// `navigator.plugins` / `mimeTypes` (no PDF viewer, per HTML), `BarProp`,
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
    </script>"#,
    );
    page.finish();
    page.run_virtual(10.0);
    let out: Vec<String> = page.take_console().into_iter().map(|m| m.text).collect();
    assert_eq!(
        out,
        [
            "[object PluginArray] 0 0 true false false true [object BarProp] true landscape-primary 0 0 function function",
            "TypeError"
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
