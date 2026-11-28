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
const TAGS: &[&str] = &["div", "span", "p", "section"];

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
    match r.below(12) {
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
        let tag = r.pick(TAGS);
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
    match r.below(13) {
        // Custom properties on the root, the body or any element.
        10 => {
            let at = match r.below(3) {
                0 => dom.document_element(d).unwrap_or(e),
                1 => dom.parent(els[0]).unwrap_or(e),
                _ => e,
            };
            let v = r.pick(&["--v: 3", "--w: 7px", "--v: 4; --w: 1px", "", "color: red"]);
            dom.set_attribute(at, "style", v);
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
            let full = Stylist::new().resolve(&dom, d, &DEVICE);
            stats.2 += full.styled_elements as u64;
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
