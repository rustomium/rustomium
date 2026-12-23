//! Randomized differential tests of incremental restyles: random
//! documents, random selectors and random class, ID, attribute and tree
//! changes; every incremental restyle must give exactly the styles of a
//! full one.

use rustomium_dom::{Dom, NodeId, ParseOptions, parse_document};

use crate::computed::{ColorScheme, Device, StyleLookup};
use crate::{ResolveOptions, Stylist};

const DEVICE: Device = Device {
    viewport_width: 800.0,
    viewport_height: 600.0,
    device_pixel_ratio: 1.0,
    color_scheme: ColorScheme::Light,
};

/// xorshift64*.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

const CLASSES: &[&str] = &["a", "b", "c", "d", "e"];
const TAGS: &[&str] = &["div", "span", "p", "section", "li"];

fn compound(r: &mut Rng, depth: u32) -> String {
    let mut s = String::new();
    if r.chance(40) {
        s.push_str(r.pick(TAGS));
    }
    for _ in 0..r.below(3) {
        s.push('.');
        s.push_str(r.pick(CLASSES));
    }
    if r.chance(10) {
        s.push_str(r.pick(&["#x", "#y"]));
    }
    if r.chance(15) {
        s.push_str(r.pick(&[
            "[data-k]",
            "[data-k=\"1\"]",
            "[data-k^=\"2\"]",
            "[hidden]",
            "[class^=a]",
            "[class*=\"b \"]",
            "[id$=y]",
            "[style*=red]",
        ]));
    }
    if r.chance(30) {
        let p = match r.below(if depth == 0 { 13 } else { 8 }) {
            0 => ":first-child".to_owned(),
            1 => ":nth-child(2n)".to_owned(),
            2 => ":last-child".to_owned(),
            3 => ":empty".to_owned(),
            4 => format!(":not(.{})", r.pick(CLASSES)),
            5 => r
                .pick(&[
                    ":nth-child(odd of .a)",
                    ":nth-child(2 of [data-k^=\"2\"], .b)",
                    ":nth-last-child(1 of .c)",
                    ":nth-child(1 of .d span)",
                    ":nth-of-type(2)",
                ])
                .to_owned(),
            6 => format!(":is(.{}, {})", r.pick(CLASSES), r.pick(TAGS)),
            7 => ":lang(en)".to_owned(),
            8 => format!(":is({})", selector(r, depth + 1, 2)),
            9 => format!(":not({})", selector(r, depth + 1, 2)),
            10 => format!(":where({})", selector(r, depth + 1, 2)),
            11 => format!(
                ":has({}{})",
                r.pick(&["", "> ", "+ ", "~ "]),
                compound(r, depth + 1)
            ),
            _ => format!(":has({})", selector(r, depth + 1, 2)),
        };
        s.push_str(&p);
    }
    // Form state (not in attributes).
    if r.chance(8) {
        s.push_str(r.pick(&[":checked", ":disabled", ":enabled"]));
    }
    if s.is_empty() {
        s.push('*');
    }
    s
}

fn selector(r: &mut Rng, depth: u32, max: usize) -> String {
    let n = 1 + r.below(max);
    let mut s = compound(r, depth);
    for _ in 1..n {
        s.push_str(r.pick(&[" ", " > ", " + ", " ~ "]));
        s.push_str(&compound(r, depth));
    }
    s
}

fn declarations(r: &mut Rng, i: usize) -> String {
    match r.below(21) {
        // `var()` chains, tokens declared again with the same values
        // (theme containers), shorthands and flow-relative longhands
        // with `var()`, `direction` changes.
        14 => "--v: 3; --w: 3px".to_owned(),
        15 => "--t: var(--w, 1px); --u: var(--t)".to_owned(),
        16 => "margin: var(--t, 2px) var(--w, 5px)".to_owned(),
        17 => format!("color: rgb(var(--v, {i}), 0, 0); --w: calc(var(--v, 1) * 2px)"),
        18 => "direction: rtl; padding-inline-start: var(--w, 7px)".to_owned(),
        19 => "direction: var(--d, ltr); --d: rtl".to_owned(),
        20 => "--v: initial; border-inline-end: var(--w) solid".to_owned(),
        12 => "opacity: 0.75 !important".to_owned(),
        13 => format!("margin-inline-start: {i}px; left: {i}em; x: {i}px"),
        9 => format!("--w: {i}px"),
        10 => "margin-top: var(--w, 3px)".to_owned(),
        11 => "--u: var(--v, 2)".to_owned(),
        0 | 1 => format!("color: rgb({i}, 0, 0)"),
        2 => format!("margin-left: {i}px"),
        3 => format!("font-size: {}px", 10 + i),
        4 => format!("--v: {i}"),
        5 => "padding-top: calc(var(--v, 1) * 1px)".to_owned(),
        6 => format!("width: {i}em"),
        7 => "display: none".to_owned(),
        _ => format!("border-top: {i}px solid"),
    }
}

fn stylesheet(r: &mut Rng) -> String {
    let mut css = String::new();
    for i in 0..(4 + r.below(12)) {
        let sel = selector(r, 0, 4);
        if r.chance(10) {
            css.push_str(&format!(
                "{sel}::before {{ content: \"{i}\"; color: rgb(0, {i}, 0) }}\n"
            ));
        } else {
            css.push_str(&format!("{sel} {{ {} }}\n", declarations(r, i + 1)));
        }
    }
    css
}

fn attrs(r: &mut Rng) -> String {
    let mut s = String::new();
    let n = r.below(3);
    if n > 0 {
        let list: Vec<&str> = (0..n).map(|_| r.pick(CLASSES)).collect();
        s.push_str(&format!(" class=\"{}\"", list.join(" ")));
    }
    if r.chance(10) {
        s.push_str(r.pick(&[" id=x", " id=y"]));
    }
    if r.chance(15) {
        s.push_str(r.pick(&[" data-k=1", " data-k=2", " data-k=22"]));
    }
    if r.chance(5) {
        s.push_str(" lang=en");
    }
    s
}

fn tree(r: &mut Rng, depth: u32, budget: &mut usize, out: &mut String) {
    let kids = if depth >= 5 { 0 } else { r.below(5) };
    for _ in 0..kids {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        // Sometimes SVG (styled even under `display: none`).
        if r.chance(4) {
            // (Geometry attributes, applied to the styles shapes share.)
            let geometry = if r.chance(60) {
                format!(" x='{}' width='{}'", r.below(4), 1 + r.below(2))
            } else {
                String::new()
            };
            out.push_str(&format!(
                "<svg{}><g{}><rect{geometry}{}></rect><rect{geometry}{}></rect></g></svg>",
                attrs(r),
                attrs(r),
                attrs(r),
                attrs(r)
            ));
            continue;
        }
        // Sometimes form controls (state outside attributes).
        if r.chance(6) {
            out.push_str(&format!(
                "<input type=checkbox{}{}>",
                attrs(r),
                if r.chance(30) { " checked" } else { "" }
            ));
            continue;
        }
        let tag = if r.chance(3) {
            "fieldset"
        } else {
            r.pick(TAGS)
        };
        out.push_str(&format!("<{tag}{}>", attrs(r)));
        if r.chance(20) {
            out.push('t');
        }
        tree(r, depth + 1, budget, out);
        out.push_str(&format!("</{tag}>"));
    }
}

fn elements(dom: &Dom, d: NodeId) -> Vec<NodeId> {
    let body = dom
        .descendants(d)
        .find(|&n| dom.element(n).is_some_and(|e| &*e.local_name == "body"))
        .expect("body");
    dom.descendants(body)
        .skip(1)
        .filter(|&n| dom.element(n).is_some())
        .collect()
}

/// One random change; a description.
fn mutate(r: &mut Rng, dom: &mut Dom, d: NodeId) -> String {
    let els = elements(dom, d);
    if els.is_empty() {
        return "nothing".into();
    }
    let e = els[r.below(els.len())];
    let label = format!("{e:?}");
    match r.below(14) {
        // Form state: a checkbox checked or not, a fieldset disabled.
        13 => {
            let inputs: Vec<NodeId> = els
                .iter()
                .copied()
                .filter(|&n| dom.element(n).is_some_and(|x| &*x.local_name == "input"))
                .collect();
            if !inputs.is_empty() && r.chance(70) {
                let i = inputs[r.below(inputs.len())];
                let on = r.chance(50);
                dom.control_state_mut(i).checked = Some(on);
                format!("{i:?} checked={on}")
            } else if let Some(&f) = els
                .iter()
                .find(|&&n| dom.element(n).is_some_and(|x| &*x.local_name == "fieldset"))
            {
                if r.chance(50) {
                    dom.set_attribute(f, "disabled", "");
                } else {
                    dom.remove_attribute(f, "disabled");
                }
                format!("disabled toggled on {f:?}")
            } else {
                "nothing".into()
            }
        }
        // Custom properties on the root, the body or any element.
        10 => {
            let at = match r.below(3) {
                0 => dom.document_element(d).unwrap_or(e),
                1 => dom.parent(els[0]).unwrap_or(e),
                _ => e,
            };
            let v = r.pick(&[
                "--v: 3",
                "--w: 7px",
                "--v: 4; --w: 1px",
                "",
                "color: red",
                // (Values patched after a change of the attribute alone.)
                "opacity: 0.5; left: 1px",
                "opacity: 0.25; left: 2em; transform: rotate(3deg)",
                "margin-left: 3px; width: 50%; background-color: currentcolor",
                "margin-left: var(--w); top: inherit",
                "--w: 7px; margin-left: var(--w); padding-top: 2px !important",
            ]);
            if r.chance(50) {
                dom.set_attribute(at, "style", v);
            } else {
                // As the CSSOM writes it: a change of the attribute alone.
                let e = dom.style_attribute_mut(at).expect("element");
                match e.attributes.iter_mut().find(|a| &*a.local_name == "style") {
                    Some(a) => a.value = v.to_owned(),
                    None => e.attributes.push(rustomium_dom::Attribute::new("style", v)),
                }
            }
            format!("style={v:?} on {at:?}")
        }
        // An element among the body's children.
        11 => {
            let body = dom.parent(els[0]).expect("body");
            let tag = r.pick(TAGS);
            let n = dom.create_element(
                d,
                Some(rustomium_dom::Namespace::Html),
                None,
                tag,
                Vec::new(),
            );
            if r.chance(50) {
                dom.set_attribute(n, "class", r.pick(CLASSES));
            }
            let kids: Vec<NodeId> = dom.element_children(body).collect();
            let at = if kids.is_empty() || r.chance(30) {
                None
            } else {
                Some(kids[r.below(kids.len())])
            };
            let _ = dom.insert_before(body, n, at);
            format!("<{tag}> inserted in body before {at:?}")
        }
        // Something appended after the body.
        12 => {
            let html = dom.document_element(d).expect("html");
            let n = dom.create_element(
                d,
                Some(rustomium_dom::Namespace::Html),
                None,
                r.pick(&["script", "div"]),
                Vec::new(),
            );
            let _ = dom.append_child(html, n);
            format!("{n:?} appended to html")
        }
        0..=2 => {
            let c = r.pick(&["a", "b", "c", "d", "e", "f"]);
            let old = dom
                .element(e)
                .and_then(|x| x.attribute("class"))
                .unwrap_or("")
                .to_owned();
            let mut list: Vec<&str> = old.split_ascii_whitespace().collect();
            if let Some(i) = list.iter().position(|x| *x == c) {
                list.remove(i);
            } else {
                list.push(c);
            }
            dom.set_attribute(e, "class", &list.join(" "));
            format!("toggle .{c} on {label}")
        }
        3 => {
            let v = r.pick(&["", "a b", "c", "d e", "B"]);
            dom.set_attribute(e, "class", v);
            format!("class={v:?} on {label}")
        }
        4 => {
            if r.chance(50) {
                let v = r.pick(&["x", "y", "z"]);
                dom.set_attribute(e, "id", v);
                format!("id={v} on {label}")
            } else {
                dom.remove_attribute(e, "id");
                format!("no id on {label}")
            }
        }
        5 => {
            if r.chance(20) {
                dom.set_attribute(e, "data-n", "");
                format!("data-n on {label}")
            } else if r.chance(60) {
                let v = r.pick(&["1", "2", "22"]);
                dom.set_attribute(e, "data-k", v);
                format!("data-k={v} on {label}")
            } else {
                dom.remove_attribute(e, "data-k");
                format!("no data-k on {label}")
            }
        }
        6 => {
            // (Or a geometry attribute of a shape.)
            let rects: Vec<NodeId> = dom
                .descendants(d)
                .filter(|&n| dom.element(n).is_some_and(|x| &*x.local_name == "rect"))
                .collect();
            if !rects.is_empty() && r.chance(50) {
                let rect = rects[r.below(rects.len())];
                let (name, v) = (r.pick(&["x", "width", "fill"]), r.below(4));
                if v == 0 {
                    dom.remove_attribute(rect, name);
                } else if name == "fill" {
                    dom.set_attribute(rect, name, r.pick(&["red", "blue"]));
                } else {
                    dom.set_attribute(rect, name, &v.to_string());
                }
                return format!("{name} of {rect:?}");
            }
            if r.chance(50) {
                dom.set_attribute(e, "hidden", "");
            } else {
                dom.remove_attribute(e, "hidden");
            }
            format!("hidden toggled on {label}")
        }
        7 => {
            if r.chance(50) {
                dom.set_attribute(e, "lang", "en");
            } else {
                dom.set_attribute(e, "lang", "fr");
            }
            format!("lang on {label}")
        }
        8 => {
            let tag = r.pick(TAGS);
            let n = dom.create_element(
                d,
                Some(rustomium_dom::Namespace::Html),
                None,
                tag,
                Vec::new(),
            );
            if r.chance(50) {
                dom.set_attribute(n, "class", r.pick(CLASSES));
            }
            let at = if r.chance(50) {
                dom.first_child(e)
            } else {
                None
            };
            let _ = dom.insert_before(e, n, at);
            format!("<{tag}> inserted in {label}")
        }
        _ => {
            if let Some(p) = dom.parent(e)
                && dom.element(p).is_some_and(|x| &*x.local_name != "html")
            {
                let _ = dom.remove_child(p, e);
                format!("{label} removed")
            } else {
                "nothing".into()
            }
        }
    }
}

/// Runs `cases` random documents with `rounds` restyles of a few changes
/// each; returns (incremental restyles, elements they styled, elements a
/// full restyle would have styled).
fn run(seed: u64, cases: usize, rounds: usize) -> (usize, u64, u64) {
    let mut r = Rng(seed);
    let mut stats = (0usize, 0u64, 0u64);
    for case in 0..cases {
        let css = stylesheet(&mut r);
        let mut body = String::new();
        let mut budget = 20 + r.below(50);
        tree(&mut r, 0, &mut budget, &mut body);
        let html = format!("<!doctype html><style>{css}</style><body>{body}</body>");
        let mut dom = Dom::new();
        let d = parse_document(&mut dom, &html, ParseOptions::default());
        let mut stylist = Stylist::new();
        let mut styles = stylist.resolve(&dom, d, &DEVICE);
        let mut log = Vec::new();
        let style = dom
            .descendants(d)
            .find(|&n| dom.element(n).is_some_and(|e| &*e.local_name == "style"))
            .expect("style");
        // Rules added with `insertRule()`.
        let mut inserted: Vec<String> = Vec::new();
        // A subtree built in one round, inserted in a later one.
        let mut detached: Option<NodeId> = None;
        for round in 0..rounds {
            let since = dom.version();
            if let Some(t) = detached.take() {
                let els = elements(&dom, d);
                if !els.is_empty() {
                    let at = els[r.below(els.len())];
                    let _ = dom.append_child(at, t);
                    log.push(format!(
                        "round {round}: built subtree {t:?} inserted in {at:?}"
                    ));
                }
            } else if r.chance(10) {
                let ns = rustomium_dom::Namespace::Html;
                let t = dom.create_element(d, Some(ns.clone()), None, r.pick(TAGS), Vec::new());
                dom.set_attribute(t, "class", r.pick(CLASSES));
                // Sometimes a large one.
                let (kids, grandkids) = if r.chance(30) { (8, 4) } else { (3, 0) };
                for _ in 0..r.below(kids) {
                    let c = dom.create_element(d, Some(ns.clone()), None, r.pick(TAGS), Vec::new());
                    dom.set_attribute(c, "class", r.pick(CLASSES));
                    for _ in 0..r.below(grandkids + 1) {
                        let g =
                            dom.create_element(d, Some(ns.clone()), None, r.pick(TAGS), Vec::new());
                        if r.chance(50) {
                            dom.set_attribute(g, "class", r.pick(CLASSES));
                        }
                        let _ = dom.append_child(c, g);
                    }
                    let _ = dom.append_child(t, c);
                }
                detached = Some(t);
            }
            for _ in 0..(1 + r.below(3)) {
                log.push(format!("round {round}: {}", mutate(&mut r, &mut dom, d)));
            }
            if std::env::var_os("NO_RULES").is_none() && r.chance(15) {
                if !inserted.is_empty() && r.chance(30) {
                    let i = r.below(inserted.len());
                    log.push(format!(
                        "round {round}: rule removed: {}",
                        inserted.remove(i)
                    ));
                } else {
                    // Sometimes with a feature no rule had (`.f`, `#z`,
                    // `[data-n]`): other invalidation maps.
                    let extra = if r.chance(40) {
                        r.pick(&[".f ", "#z ", "[data-n] ", ".a.f ", ".f + ", ".f ~ "])
                    } else {
                        ""
                    };
                    let rule = format!(
                        "{extra}{} {{ {} }}",
                        selector(&mut r, 0, 3),
                        declarations(&mut r, 50)
                    );
                    log.push(format!("round {round}: rule inserted: {rule}"));
                    inserted.push(rule);
                }
                dom.set_style_cssom_text(
                    style,
                    Some((
                        css.clone(),
                        format!(
                            "{css}
{}",
                            inserted.join(
                                "
"
                            )
                        ),
                    )),
                );
            }
            // A `<style>` appended (its rules indexed after the others').
            if std::env::var_os("NO_RULES").is_none() && r.chance(5) {
                let html = dom.document_element(d).expect("html");
                let el = dom.create_element(
                    d,
                    Some(rustomium_dom::Namespace::Html),
                    None,
                    "style",
                    Vec::new(),
                );
                let rule = format!(
                    "{} {{ {} }}",
                    selector(&mut r, 0, 3),
                    declarations(&mut r, 70)
                );
                let t = dom.create_text(d, &rule);
                let _ = dom.append_child(el, t);
                let _ = dom.append_child(html, el);
                log.push(format!("round {round}: <style> appended: {rule}"));
            }
            let before = crate::stylist::styled_elements();
            let Some(incremental) = stylist.resolve_incremental(
                &dom,
                d,
                &DEVICE,
                ResolveOptions::default(),
                &styles,
                since,
            ) else {
                styles = stylist.resolve(&dom, d, &DEVICE);
                continue;
            };
            stats.0 += 1;
            stats.1 += crate::stylist::styled_elements() - before;
            let full = Stylist::new().resolve_unshared(&dom, d, &DEVICE);
            stats.2 += full.styled_elements as u64;
            // A full resolve with the style sharing cache is exact too.
            let shared = Stylist::new().resolve(&dom, d, &DEVICE);
            for n in dom.shadow_including_descendants(d) {
                if dom.element(n).is_some() && shared.element_styles(n) != full.element_styles(n) {
                    panic!(
                        "seed {seed} case {case}: shared full resolve differs at {}
after:
{}",
                        crate::verify::element_label(&dom, n),
                        log.join(
                            "
"
                        )
                    );
                }
            }
            for n in dom.descendants(d) {
                if let Some(e) = dom.element(n) {
                    let (a, b) = (incremental.element_styles(n), full.element_styles(n));
                    let tree = || {
                        let mut t = String::new();
                        for x in dom.descendants(d) {
                            if let Some(e) = dom.element(x) {
                                let depth = dom.ancestors(x).count();
                                t.push_str(&format!(
                                    "{}{x:?} <{} {:?}>
",
                                    "  ".repeat(depth),
                                    e.local_name,
                                    e.attributes
                                        .iter()
                                        .map(|a| format!("{}={}", a.local_name, a.value))
                                        .collect::<Vec<_>>()
                                ));
                            }
                        }
                        t
                    };
                    let diff = match (a, b) {
                        (Some(a), Some(b)) => format!(
                            "{:?}",
                            crate::verify::value_differences(&a.primary, &b.primary)
                        ),
                        _ => format!("styled: {} / {}", a.is_some(), b.is_some()),
                    };
                    let diff = if a == b {
                        diff
                    } else {
                        format!(
                            "{diff}
{}",
                            tree()
                        )
                    };
                    assert!(
                        a == b,
                        "{diff}\nseed {seed} case {case}: <{} id={:?} class={:?}> ({n:?}) differs\n\
                         after:\n{}\ncss:\n{css}\nhtml: {html}",
                        e.local_name,
                        e.attribute("id"),
                        e.attribute("class"),
                        log.join("\n"),
                    );
                }
            }
            styles = incremental;
            // The elements of `display: none` subtrees styled on top of
            // these (of one subtree, then of all) are as when everything
            // is styled.
            if round % 3 == 0 {
                let hidden = || ResolveOptions {
                    style_hidden: true,
                    ..ResolveOptions::default()
                };
                let all = Stylist::new().resolve_with(&dom, d, &DEVICE, hidden());
                let unstyled: Vec<NodeId> = elements(&dom, d)
                    .into_iter()
                    .filter(|&n| styles.element_styles(n).is_none())
                    .collect();
                // (Everything is resolved when the root element is hidden.)
                let root = dom.document_element(d).expect("root");
                let root_hidden = styles
                    .element_styles(root)
                    .is_none_or(|s| s.primary.display == crate::computed::Display::None);
                if !unstyled.is_empty() && !root_hidden {
                    let n = unstyled[case % unstyled.len()];
                    let one = stylist
                        .style_hidden_subtrees(&dom, d, &DEVICE, hidden(), &styles, Some(n))
                        .expect("a hidden subtree");
                    assert!(one.element_styles(n).is_some());
                    assert!(one.element_styles(n) == all.element_styles(n), "{n:?}");
                    let every = stylist
                        .style_hidden_subtrees(&dom, d, &DEVICE, hidden(), &one, None)
                        .expect("hidden subtrees");
                    for n in elements(&dom, d) {
                        assert!(
                            every.element_styles(n) == all.element_styles(n),
                            "seed {seed} case {case}: {n:?} differs when hidden\n{}\n{css}\n{html}",
                            log.join("\n")
                        );
                    }
                }
            }
        }
    }
    stats
}

#[test]
fn random_changes_restyle_like_full_restyles() {
    let (restyles, styled, full) = run(0x5eed_1234_abcd_0001, 300, 6);
    eprintln!("{restyles} incremental restyles styled {styled} of {full} elements");
    assert!(restyles > 1000, "{restyles} incremental restyles");
    // Far fewer elements than full restyles.
    assert!(styled * 3 < full, "{styled} of {full} elements styled");
}

/// A longer run (`cargo test -p rustomium-style -- --ignored random`).
#[test]
#[ignore]
fn random_changes_restyle_like_full_restyles_long() {
    for seed in 1..40u64 {
        run(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15), 500, 8);
    }
}

/// Replays one seed of the long run (`SEED=<seed> [CASES=<n>] [NO_RULES=1]
/// cargo test -p rustomium-style -- --ignored random_changes_of_one_seed`;
/// `NO_RULES` replays runs from before stylesheet changes were drawn).
#[test]
#[ignore]
fn random_changes_of_one_seed() {
    let seed: u64 = std::env::var("SEED").unwrap().parse().unwrap();
    let cases: usize = std::env::var("CASES").map_or(500, |c| c.parse().unwrap());
    run(seed, cases, 8);
}

// ---------------------------------------------------------------------
// Shadow trees: hosts with their own stylesheets (`:host`, `:host()`,
// `:host-context()`, `::slotted()`), slots and slot assignment, adopted
// sheets, shadow roots attached between restyles.
// ---------------------------------------------------------------------

/// A selector of a shadow tree's stylesheet.
fn shadow_selector(r: &mut Rng) -> String {
    let c = r.pick(CLASSES);
    match r.below(13) {
        0 => ":host".to_owned(),
        1 => format!(":host(.{c})"),
        2 => format!(":host([data-k{}])", r.pick(&["", "=\"1\"", "^=\"2\""])),
        3 => format!(":host-context(.{c})"),
        4 => format!(":host(.{c}) {}", compound(r, 1)),
        5 => format!(":host-context(.{c}) {}", compound(r, 1)),
        6 => format!("::slotted(.{c})"),
        7 => format!(
            "::slotted({})",
            r.pick(&["*", "span", "[data-k]", "#x", ".a.b"])
        ),
        8 => format!(
            "slot{} {}",
            r.pick(&["", "[name=s1]", ":not([name])"]),
            r.pick(&["", "> b"])
        ),
        9 => format!(":host(:not(.{c})) > {}", compound(r, 1)),
        10 => format!(
            "{}:has(:host-context(.{c}) {})",
            compound(r, 1),
            compound(r, 1)
        ),
        _ => selector(r, 1, 3),
    }
}

fn shadow_stylesheet(r: &mut Rng) -> String {
    let mut css = String::new();
    for i in 0..(2 + r.below(8)) {
        css.push_str(&format!(
            "{} {{ {} }}\n",
            shadow_selector(r),
            declarations(r, 60 + i)
        ));
    }
    css
}

/// Markup of a shadow tree: elements and slots.
fn shadow_markup(r: &mut Rng) -> String {
    let mut out = String::new();
    let mut budget = 3 + r.below(8);
    tree(r, 2, &mut budget, &mut out);
    for _ in 0..r.below(3) {
        let slot = r.pick(&[
            "<slot></slot>",
            "<slot name=s1></slot>",
            "<slot name=s2><b>f</b></slot>",
        ]);
        if r.chance(50) {
            out.insert_str(0, slot);
        } else {
            out.push_str(slot);
        }
    }
    if r.chance(30) {
        out = format!("<div class={}>{out}</div>", r.pick(CLASSES));
    }
    out
}

/// Attaches a shadow root with random content and stylesheet to `host`.
fn attach(r: &mut Rng, dom: &mut Dom, host: NodeId) {
    use rustomium_dom::{ShadowRootData, ShadowRootMode, SlotAssignmentMode};
    let mut data = ShadowRootData::new(host, ShadowRootMode::Open);
    if r.chance(10) {
        data.slot_assignment = SlotAssignmentMode::Manual;
    }
    let root = dom.attach_shadow_root(host, data);
    // Often one of a few components: trees with the same adopted sheet
    // and markup (their elements share styles across trees).
    if r.chance(40) {
        let mut c = Rng(0x5eed_0000 + r.below(3) as u64);
        let (sheet, markup) = (shadow_stylesheet(&mut c), shadow_markup(&mut c));
        let frag = rustomium_dom::parse_fragment(dom, host, &markup);
        let kids: Vec<NodeId> = dom.children(frag).collect();
        for k in kids {
            let _ = dom.append_child(root, k);
        }
        dom.set_adopted_style_sheets(root, vec![sheet]);
        return;
    }
    let markup = format!(
        "<style>{}</style>{}",
        shadow_stylesheet(r),
        shadow_markup(r)
    );
    let frag = rustomium_dom::parse_fragment(dom, host, &markup);
    let kids: Vec<NodeId> = dom.children(frag).collect();
    for k in kids {
        let _ = dom.append_child(root, k);
    }
    if r.chance(20) {
        let sheet = shadow_stylesheet(r);
        dom.set_adopted_style_sheets(root, vec![sheet]);
    }
}

/// The elements of the document's shadow trees.
fn shadow_elements(dom: &Dom, d: NodeId) -> Vec<NodeId> {
    dom.shadow_including_descendants(d)
        .into_iter()
        .filter(|&n| dom.element(n).is_some() && dom.in_shadow_tree(n))
        .collect()
}

fn new_element(r: &mut Rng, dom: &mut Dom, d: NodeId) -> NodeId {
    let tag = r.pick(TAGS);
    let n = dom.create_element(
        d,
        Some(rustomium_dom::Namespace::Html),
        None,
        tag,
        Vec::new(),
    );
    if r.chance(60) {
        dom.set_attribute(n, "class", r.pick(CLASSES));
    }
    n
}

/// A change of an element inside a shadow tree; a description.
fn mutate_in_shadow(r: &mut Rng, dom: &mut Dom, d: NodeId, e: NodeId) -> String {
    match r.below(6) {
        0 | 1 => {
            let c = r.pick(CLASSES);
            let old = dom
                .element(e)
                .and_then(|x| x.attribute("class"))
                .unwrap_or("")
                .to_owned();
            let mut list: Vec<&str> = old.split_ascii_whitespace().collect();
            if let Some(i) = list.iter().position(|x| *x == c) {
                list.remove(i);
            } else {
                list.push(c);
            }
            dom.set_attribute(e, "class", &list.join(" "));
            format!("toggle .{c} on shadow {e:?}")
        }
        2 => {
            let v = r.pick(&["1", "2", "22"]);
            dom.set_attribute(e, "data-k", v);
            format!("data-k={v} on shadow {e:?}")
        }
        3 => {
            let n = new_element(r, dom, d);
            let at = dom.first_child(e);
            let _ = dom.insert_before(e, n, at);
            format!("{n:?} inserted in shadow {e:?}")
        }
        4 => {
            let p = dom.parent(e).expect("parent");
            let _ = dom.remove_child(p, e);
            format!("shadow {e:?} removed")
        }
        _ => {
            // A slot inserted before it.
            let s = dom.create_element(
                d,
                Some(rustomium_dom::Namespace::Html),
                None,
                "slot",
                Vec::new(),
            );
            if r.chance(50) {
                dom.set_attribute(s, "name", r.pick(&["s1", "s2"]));
            }
            let p = dom.parent(e).expect("parent");
            let _ = dom.insert_before(p, s, Some(e));
            format!("slot {s:?} inserted before shadow {e:?}")
        }
    }
}

/// One random change involving shadow trees; a description.
fn mutate_shadow(r: &mut Rng, dom: &mut Dom, d: NodeId) -> String {
    let light = elements(dom, d);
    let shadow = shadow_elements(dom, d);
    let hosts: Vec<NodeId> = light
        .iter()
        .chain(&shadow)
        .copied()
        .filter(|&n| dom.shadow_root(n).is_some())
        .collect();
    match r.below(12) {
        // A class, attribute or tree change inside a shadow tree.
        0..=3 if !shadow.is_empty() => {
            let e = shadow[r.below(shadow.len())];
            mutate_in_shadow(r, dom, d, e)
        }
        // The `slot` attribute of a host's child.
        4 | 5 if !hosts.is_empty() => {
            let h = hosts[r.below(hosts.len())];
            let kids: Vec<NodeId> = dom.element_children(h).collect();
            if kids.is_empty() {
                let n = new_element(r, dom, d);
                dom.set_attribute(n, "slot", r.pick(&["s1", "s2"]));
                let _ = dom.append_child(h, n);
                return format!("{n:?} with a slot appended to host {h:?}");
            }
            let k = kids[r.below(kids.len())];
            if r.chance(30) {
                dom.remove_attribute(k, "slot");
                format!("no slot on {k:?}")
            } else {
                let v = r.pick(&["s1", "s2", "s3"]);
                dom.set_attribute(k, "slot", v);
                format!("slot={v} on {k:?}")
            }
        }
        // A slot renamed or removed.
        6 => {
            let slots: Vec<NodeId> = shadow.iter().copied().filter(|&n| dom.is_slot(n)).collect();
            if slots.is_empty() {
                return "nothing".into();
            }
            let s = slots[r.below(slots.len())];
            if r.chance(30) {
                let p = dom.parent(s).expect("parent");
                let _ = dom.remove_child(p, s);
                format!("slot {s:?} removed")
            } else if r.chance(50) {
                dom.remove_attribute(s, "name");
                format!("slot {s:?} unnamed")
            } else {
                let v = r.pick(&["s1", "s2"]);
                dom.set_attribute(s, "name", v);
                format!("slot {s:?} named {v}")
            }
        }
        // A shadow root attached to an element.
        7 => {
            let free: Vec<NodeId> = light
                .iter()
                .chain(&shadow)
                .copied()
                .filter(|&n| dom.shadow_root(n).is_none() && dom.valid_shadow_host(n))
                .collect();
            if free.is_empty() {
                return "nothing".into();
            }
            let h = free[r.below(free.len())];
            attach(r, dom, h);
            format!("shadow root attached to {h:?}")
        }
        // Adopted sheets of a shadow root replaced.
        8 if !hosts.is_empty() => {
            let h = hosts[r.below(hosts.len())];
            let root = dom.shadow_root(h).expect("root");
            let sheets = if r.chance(30) {
                Vec::new()
            } else {
                vec![shadow_stylesheet(r)]
            };
            dom.set_adopted_style_sheets(root, sheets);
            format!("adopted sheets of {h:?} replaced")
        }
        // Manual slot assignment.
        9 if !hosts.is_empty() => {
            let h = hosts[r.below(hosts.len())];
            let root = dom.shadow_root(h).expect("root");
            let slots: Vec<NodeId> = dom.descendants(root).filter(|&n| dom.is_slot(n)).collect();
            let kids: Vec<NodeId> = dom.element_children(h).collect();
            if slots.is_empty() {
                return "nothing".into();
            }
            let s = slots[r.below(slots.len())];
            let nodes: Vec<NodeId> = kids.into_iter().filter(|_| r.chance(50)).collect();
            dom.set_manually_assigned_nodes(s, nodes);
            format!("nodes assigned to slot {s:?}")
        }
        // Light-DOM changes (hosts' children included).
        _ => mutate(r, dom, d),
    }
}

/// The document with its shadow trees, for failure messages.
fn shadow_tree_dump(dom: &Dom, d: NodeId) -> String {
    let mut t = String::new();
    for x in dom.shadow_including_descendants(d) {
        let mut depth = 0;
        let mut at = x;
        while let Some(p) = dom.parent(at).or_else(|| dom.shadow_host(at)) {
            depth += 1;
            at = p;
        }
        let label = match dom.element(x) {
            Some(e) => format!(
                "<{} {:?}>",
                e.local_name,
                e.attributes
                    .iter()
                    .map(|a| format!("{}={}", a.local_name, a.value))
                    .collect::<Vec<_>>()
            ),
            None if dom.is_shadow_root(x) => {
                format!("#shadow-root {:?}", dom.adopted_style_sheets(x))
            }
            None => dom
                .character_data(x)
                .map(|c| format!("{c:?}"))
                .unwrap_or_default(),
        };
        t.push_str(&format!("{}{x:?} {label}\n", "  ".repeat(depth)));
    }
    t
}

/// Like [`run`], with shadow trees.
fn run_shadow(seed: u64, cases: usize, rounds: usize) -> (usize, u64, u64) {
    let mut r = Rng(seed);
    let mut stats = (0usize, 0u64, 0u64);
    for case in 0..cases {
        let css = stylesheet(&mut r);
        let mut body = String::new();
        let mut budget = 15 + r.below(40);
        tree(&mut r, 0, &mut budget, &mut body);
        let html = format!("<!doctype html><style>{css}</style><body>{body}</body>");
        let mut dom = Dom::new();
        let d = parse_document(&mut dom, &html, ParseOptions::default());
        let light = elements(&dom, d);
        if light.is_empty() {
            continue;
        }
        for _ in 0..(1 + r.below(3)) {
            let h = light[r.below(light.len())];
            if dom.shadow_root(h).is_none() && dom.valid_shadow_host(h) {
                attach(&mut r, &mut dom, h);
                // Some of its children assigned to named slots.
                let kids: Vec<NodeId> = dom.element_children(h).collect();
                for k in kids {
                    if r.chance(40) {
                        dom.set_attribute(k, "slot", r.pick(&["s1", "s2"]));
                    }
                }
            }
        }
        let mut stylist = Stylist::new();
        let mut styles = stylist.resolve(&dom, d, &DEVICE);
        let mut log = Vec::new();
        for round in 0..rounds {
            let since = dom.version();
            for _ in 0..(1 + r.below(3)) {
                log.push(format!(
                    "round {round}: {}",
                    mutate_shadow(&mut r, &mut dom, d)
                ));
            }
            let before = crate::stylist::styled_elements();
            let Some(incremental) = stylist.resolve_incremental(
                &dom,
                d,
                &DEVICE,
                ResolveOptions::default(),
                &styles,
                since,
            ) else {
                styles = stylist.resolve(&dom, d, &DEVICE);
                continue;
            };
            stats.0 += 1;
            stats.1 += crate::stylist::styled_elements() - before;
            let full = Stylist::new().resolve_unshared(&dom, d, &DEVICE);
            stats.2 += full.styled_elements as u64;
            // A full resolve with the style sharing cache is exact too.
            let shared = Stylist::new().resolve(&dom, d, &DEVICE);
            for n in dom.shadow_including_descendants(d) {
                if dom.element(n).is_some() && shared.element_styles(n) != full.element_styles(n) {
                    panic!(
                        "seed {seed} case {case}: shared full resolve differs at {}
after:
{}",
                        crate::verify::element_label(&dom, n),
                        log.join(
                            "
"
                        )
                    );
                }
            }
            for n in dom.shadow_including_descendants(d) {
                let Some(e) = dom.element(n) else { continue };
                let (a, b) = (incremental.element_styles(n), full.element_styles(n));
                if a == b {
                    continue;
                }
                let diff = match (a, b) {
                    (Some(a), Some(b)) => format!(
                        "{:?}",
                        crate::verify::value_differences(&a.primary, &b.primary)
                    ),
                    _ => format!("styled: {} / {}", a.is_some(), b.is_some()),
                };
                panic!(
                    "{diff}\n{}\nseed {seed} case {case}: <{} class={:?}> ({n:?}) differs\n\
                     after:\n{}\ncss:\n{css}\nhtml: {html}",
                    shadow_tree_dump(&dom, d),
                    e.local_name,
                    e.attribute("class"),
                    log.join("\n"),
                );
            }
            styles = incremental;
        }
    }
    stats
}

#[test]
fn random_shadow_changes_restyle_like_full_restyles() {
    let (restyles, styled, full) = run_shadow(0x5eed_5ad0_0000_0001, 300, 6);
    eprintln!("{restyles} incremental restyles styled {styled} of {full} elements");
    assert!(restyles > 1000, "{restyles} incremental restyles");
    assert!(styled * 2 < full, "{styled} of {full} elements styled");
}

/// A longer run (`cargo test -p rustomium-style -- --ignored random`).
#[test]
#[ignore]
fn random_shadow_changes_restyle_like_full_restyles_long() {
    for seed in 1..40u64 {
        run_shadow(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x5ad0, 500, 8);
    }
}

/// Replays one seed of the long shadow run (`SEED=<seed> [CASES=<n>]`).
#[test]
#[ignore]
fn random_shadow_changes_of_one_seed() {
    let seed: u64 = std::env::var("SEED").unwrap().parse().unwrap();
    let cases: usize = std::env::var("CASES").map_or(500, |c| c.parse().unwrap());
    run_shadow(seed, cases, 8);
}

/// A position read in a compound related to a sibling reference
/// (`section:not(:last-child > …) ~ x`: the section's parent's position)
/// is not filtered by the reference's own key.
#[test]
fn positions_of_a_references_parent() {
    let html = "<!doctype html><style>section:not(:last-child > :not(.a)) ~ :not(.a) { width: 4em }</style><body><section></section><span class=b></span></body>";
    let mut dom = Dom::new();
    let d = parse_document(&mut dom, html, ParseOptions::default());
    let mut stylist = Stylist::new();
    let styles = stylist.resolve(&dom, d, &DEVICE);
    let since = dom.version();
    let h = dom.document_element(d).unwrap();
    let n = dom.create_element(
        d,
        Some(rustomium_dom::Namespace::Html),
        None,
        "div",
        Vec::new(),
    );
    let _ = dom.append_child(h, n);
    let inc = stylist
        .resolve_incremental(&dom, d, &DEVICE, ResolveOptions::default(), &styles, since)
        .expect("inc");
    let full = Stylist::new().resolve_unshared(&dom, d, &DEVICE);
    let span = dom
        .descendants(d)
        .find(|&x| dom.element(x).is_some_and(|e| &*e.local_name == "span"))
        .unwrap();
    assert_eq!(
        inc.element_styles(span).map(|s| s.primary.width),
        full.element_styles(span).map(|s| s.primary.width)
    );
}

/// A list rebuilt with `innerHTML` many times between two restyles (a
/// to-do list that renders every item again on each change): tens of
/// thousands of logged changes in a document of a few thousand elements,
/// restyled incrementally, as a full restyle would.
#[test]
fn lists_rebuilt_many_times_restyle_incrementally() {
    let css = "li { color: red } li:first-child { color: blue }
        li + li { margin-top: 1px } li.done ~ li { padding-top: 2px }
        li:nth-child(3n) span { color: green } ul:empty { display: none }
        .item:last-child label { font-weight: bold }";
    let filler = "<div><span>x</span><span>y</span></div>".repeat(1200);
    let html = format!("<!doctype html><style>{css}</style><body>{filler}<ul id=list></ul></body>");
    let mut dom = Dom::new();
    let d = parse_document(&mut dom, &html, ParseOptions::default());
    let list = dom
        .descendants(d)
        .find(|&n| {
            dom.element(n)
                .is_some_and(|e| e.attribute("id") == Some("list"))
        })
        .expect("list");
    let mut stylist = Stylist::new();
    let styles = stylist.resolve(&dom, d, &DEVICE);
    let since = dom.version();
    // What `innerHTML` does: a fragment parsed, the list's children
    // replaced by its children.
    for round in 0..110 {
        let mut markup = String::new();
        for i in 0..=round {
            let done = if i % 4 == 0 { " done" } else { "" };
            markup.push_str(&format!(
                "<li class='item{done}'><div><span>{i}</span><label>l</label></div></li>"
            ));
        }
        let frag = rustomium_dom::parse_fragment(&mut dom, list, &markup);
        dom.stop_logging(frag);
        dom.replace_all(Some(frag), list);
        dom.resume_logging(frag);
    }
    let changes = dom.changes_since(since).expect("logged").len();
    assert!(changes > 20_000, "{changes} changes");
    let incremental = stylist
        .resolve_incremental(&dom, d, &DEVICE, ResolveOptions::default(), &styles, since)
        .expect("restyled incrementally");
    let full = Stylist::new().resolve_unshared(&dom, d, &DEVICE);
    for n in dom.descendants(d) {
        if dom.element(n).is_some() {
            assert!(
                incremental.element_styles(n) == full.element_styles(n),
                "{} differs",
                crate::verify::element_label(&dom, n)
            );
        }
    }
}
