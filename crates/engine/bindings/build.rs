//! Generates the binding glue from the vendored WebIDL (`resources/webidl`)
//! with `rustomium-webidl-codegen` into `$OUT_DIR/bindings.rs`.
//!
//! Generating at build time (rather than checking the output in) keeps the
//! glue in sync with the IDL and the generator by construction. Interfaces
//! without a hand-written `impl <Name>Methods for Imp` in `src/` get an empty
//! impl, so every member falls back to its generated default (reflection
//! for `[Reflect]` attributes, `NotSupportedError` otherwise).
//!
//! It also compiles the JavaScript preludes into code images
//! (`$OUT_DIR/*.oximg`, listed in `$OUT_DIR/images.rs`; see `src/images.rs`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Interfaces exposed to scripts (their ancestors are added automatically).
const EXPOSE: &[&str] = &[
    // DOM
    "Event",
    "CustomEvent",
    "EventTarget",
    "AbortController",
    "AbortSignal",
    "NodeList",
    "HTMLCollection",
    "MutationObserver",
    "MutationRecord",
    "Node",
    "Document",
    "XMLDocument",
    "DOMImplementation",
    "DocumentType",
    "DocumentFragment",
    "Element",
    "NamedNodeMap",
    "Attr",
    "CharacterData",
    "Text",
    "CDATASection",
    "ProcessingInstruction",
    "Comment",
    "DOMTokenList",
    "ShadowRoot",
    "AbstractRange",
    "StaticRange",
    "Range",
    "Selection",
    // Web IDL
    "DOMException",
    // HTML
    "Window",
    "Location",
    "Navigator",
    "DOMStringMap",
    "DOMParser",
    "HTMLElement",
    "HTMLUnknownElement",
    "HTMLHtmlElement",
    "HTMLHeadElement",
    "HTMLTitleElement",
    "HTMLBaseElement",
    "HTMLLinkElement",
    "HTMLMetaElement",
    "HTMLStyleElement",
    "HTMLBodyElement",
    "HTMLHeadingElement",
    "HTMLParagraphElement",
    "HTMLHRElement",
    "HTMLPreElement",
    "HTMLQuoteElement",
    "HTMLOListElement",
    "HTMLUListElement",
    "HTMLMenuElement",
    "HTMLLIElement",
    "HTMLDListElement",
    "HTMLDivElement",
    "HTMLAnchorElement",
    "HTMLDataElement",
    "HTMLTimeElement",
    "HTMLSpanElement",
    "HTMLBRElement",
    "HTMLModElement",
    "HTMLPictureElement",
    "HTMLSourceElement",
    "HTMLImageElement",
    "HTMLIFrameElement",
    "HTMLEmbedElement",
    "HTMLObjectElement",
    "HTMLVideoElement",
    "HTMLAudioElement",
    "HTMLTrackElement",
    "HTMLMapElement",
    "HTMLAreaElement",
    "HTMLTableElement",
    "HTMLTableCaptionElement",
    "HTMLTableColElement",
    "HTMLTableSectionElement",
    "HTMLTableRowElement",
    "HTMLTableCellElement",
    "HTMLFormElement",
    "HTMLLabelElement",
    "HTMLInputElement",
    "HTMLButtonElement",
    "HTMLSelectElement",
    "HTMLDataListElement",
    "HTMLOptGroupElement",
    "HTMLOptionElement",
    "HTMLTextAreaElement",
    "HTMLOutputElement",
    "HTMLProgressElement",
    "HTMLMeterElement",
    "HTMLFieldSetElement",
    "HTMLLegendElement",
    "HTMLDetailsElement",
    "HTMLDialogElement",
    "HTMLScriptElement",
    "HTMLTemplateElement",
    "HTMLSlotElement",
    "CustomElementRegistry",
    "ElementInternals",
    "CustomStateSet",
    "HTMLCanvasElement",
    "HTMLFrameSetElement",
    "HTMLFrameElement",
    "HTMLDirectoryElement",
    "HTMLFontElement",
    "HTMLParamElement",
    "HTMLMarqueeElement",
    "HTMLFormControlsCollection",
    "HTMLOptionsCollection",
    "RadioNodeList",
    "ErrorEvent",
    "PromiseRejectionEvent",
    "HashChangeEvent",
    "PopStateEvent",
    "PageTransitionEvent",
    "BeforeUnloadEvent",
    // UI Events
    "UIEvent",
    "FocusEvent",
    "MouseEvent",
    "WheelEvent",
    "InputEvent",
    "KeyboardEvent",
    "CompositionEvent",
    // Console, High Resolution Time
    "console",
    "Performance",
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Every `impl XMethods for Imp` in the crate sources: `X` → the methods
/// it defines (the `fn`s one level inside a block that starts at column 0
/// and ends with a `}` line at column 0, as rustfmt lays them out).
fn implemented_traits(src: &Path) -> BTreeMap<String, BTreeSet<String>> {
    let mut files = Vec::new();
    rust_files(src, &mut files);
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for f in files {
        let text = std::fs::read_to_string(&f).unwrap_or_default();
        let mut current: Option<String> = None;
        for line in text.lines() {
            if let Some(name) = &current {
                if line == "}" {
                    current = None;
                } else if let Some(rest) = line.strip_prefix("    fn ") {
                    let end = rest.find(['(', '<']).unwrap_or(rest.len());
                    let m = rest[..end].trim().to_owned();
                    out.get_mut(name).expect("inserted").insert(m);
                } else if let Some(rest) = line.strip_prefix("        ")
                    && let Some((m, _)) = rest.split_once(" => ")
                    && m.chars().all(|c| c.is_ascii_lowercase() || c == '_')
                {
                    // A macro arm that defines a method (`console_level!`:
                    // `name => "level", "kind";`).
                    out.get_mut(name).expect("inserted").insert(m.to_owned());
                }
                continue;
            }
            let l = line.trim();
            if let Some(rest) = l.strip_prefix("impl ")
                && let Some((name, tail)) = rest.split_once("Methods for Imp")
                && (tail.trim_start().starts_with('{') || tail.trim().is_empty())
            {
                let name = name.rsplit("::").next().unwrap_or(name);
                if name.chars().all(|c| c.is_ascii_alphanumeric()) {
                    out.entry(name.to_owned()).or_default();
                    if line.starts_with("impl ") && !l.ends_with("{}") {
                        current = Some(name.to_owned());
                    }
                }
            }
        }
    }
    out
}

/// The preludes run in window or worker realms, compiled into code images
/// (paths relative to `src`).
const PRELUDES: &[&str] = &[
    "prelude.js",
    "forms.js",
    "crypto.js",
    "fonts.js",
    "frames.js",
    "editing.js",
    "compat.js",
    "media.js",
    "browser.js",
    "cookies.js",
    "streams.js",
    "storage.js",
    "workers/workers.js",
    "canvas.js",
    "websocket.js",
    "webaudio.js",
    "webrtc.js",
    "webgl.js",
    "scheduler.js",
    "performance.js",
    "locks.js",
    "mediasession.js",
    "wakelock.js",
    "gamepad.js",
    "geolocation.js",
    "capture.js",
    "webcodecs.js",
    "share.js",
    "animations.js",
    "typedom.js",
    "speech.js",
    "desktop.js",
    "observable.js",
    "geometry.js",
    "svg.js",
    "xpath.js",
    "aria.js",
];

/// Writes the code image of every prelude and the table `images.rs`
/// (source length, image). A prelude that does not compile gets no image
/// (it is compiled at run time, which reports the error).
fn code_images(src: &Path, out_dir: &Path) {
    let mut table = String::from(
        "pub(crate) static IMAGES: &[(usize, &[u8])] = &[
",
    );
    for name in PRELUDES {
        let path = src.join(name);
        println!("cargo:rerun-if-changed={}", path.display());
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        match oxide_js_bytecode::image::encode_script(&text) {
            Ok(bytes) => {
                let file = format!("{}.oximg", name.replace('/', "_"));
                let out = out_dir.join(&file);
                std::fs::write(&out, bytes)
                    .unwrap_or_else(|e| panic!("cannot write {}: {e}", out.display()));
                table.push_str(&format!(
                    "    ({}, include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{file}\"))),
",
                    text.len()
                ));
            }
            Err(e) => println!("cargo:warning=no code image for {name}: {e}"),
        }
    }
    table.push_str(
        "];
",
    );
    let out = out_dir.join("images.rs");
    std::fs::write(&out, table).unwrap_or_else(|e| panic!("cannot write {}: {e}", out.display()));
}

/// Makes every generated binding function count its calls
/// (`rt::stats`, `RUSTOMIUM_DOM_STATS`): a `hit` after each opening line
/// `fn name(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {`.
fn count_calls(code: &str) -> String {
    const SIG: &str = "(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {";
    let mut out = String::with_capacity(code.len() + code.len() / 8);
    for line in code.lines() {
        out.push_str(line);
        out.push('\n');
        if let Some(rest) = line.strip_prefix("fn ")
            && let Some(name) = rest.strip_suffix(SIG)
            && !name.ends_with("__ce")
        {
            out.push_str(&format!("    crate::rt::stats::hit(\"{name}\");\n"));
        }
    }
    out
}

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets it"));
    let idl_dir = manifest.join("../../../resources/webidl");
    println!("cargo:rerun-if-changed={}", idl_dir.display());
    println!("cargo:rerun-if-changed=src");
    let files = [
        "dom",
        "html",
        "uievents",
        "pointerevents",
        "pointerlock",
        "webidl",
        "console",
        "hr-time",
        "selection-api",
        "aria",
    ];
    let mut texts = Vec::new();
    for f in files {
        let path = idl_dir.join(format!("{f}.webidl"));
        println!("cargo:rerun-if-changed={}", path.display());
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        texts.push((f, text));
    }
    let implemented = implemented_traits(&manifest.join("src"));
    let sources: Vec<(&str, &str)> = texts.iter().map(|(n, t)| (*n, t.as_str())).collect();
    let config = rustomium_webidl_codegen::Config {
        global: "Window".into(),
        node_root: "Node".into(),
        expose: EXPOSE.iter().map(|s| (*s).to_owned()).collect(),
        imp: "crate::Imp".into(),
        rt: "crate::rt".into(),
        event_root: Some("Event".into()),
        // Operations and attributes without an implementation are left off
        // the prototypes (`// omitted:` lines at the end of the output).
        implemented: Some(implemented.clone()),
    };
    let code = rustomium_webidl_codegen::generate(&sources, &config)
        .unwrap_or_else(|e| panic!("WebIDL code generation failed: {e}"));
    let mut code = count_calls(&code);
    let generated: Vec<String> = code
        .lines()
        .filter_map(|l| l.strip_prefix("pub trait "))
        .filter_map(|l| l.split_once("Methods {").map(|(n, _)| n.to_owned()))
        .collect();
    for t in generated {
        if !implemented.contains_key(&t) {
            code.push_str(&format!("impl {t}Methods for crate::Imp {{}}\n"));
        }
    }
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("cargo sets it"));
    let out = out_dir.join("bindings.rs");
    std::fs::write(&out, code).unwrap_or_else(|e| panic!("cannot write {}: {e}", out.display()));
    code_images(&manifest.join("src"), &out_dir);
}
