//! The print preview, `rustomium://print` (docs/design-printing.md §5):
//! page previews on the left, the settings on the right. Every change of
//! a setting asks `rustomium://print/set?…` (the page stays; the browser
//! lays the document out again and replaces the previews), Print asks
//! `rustomium://print/print?…` and Cancel (or Esc) `rustomium://print/cancel`.

use crate::pages::{decode_component, escape};

/// Paper sizes offered when the destination does not list its own:
/// (id, label, width and height in millimetres).
pub const PAPERS: &[(&str, &str, f32, f32)] = &[
    ("a4", "A4", 210.0, 297.0),
    ("letter", "Letter", 215.9, 279.4),
    ("legal", "Legal", 215.9, 355.6),
    ("a3", "A3", 297.0, 420.0),
    ("a5", "A5", 148.0, 210.0),
    ("tabloid", "Tabloid", 279.4, 431.8),
];

/// The destination "Save as PDF".
pub const PDF: &str = "pdf";

/// Margins chosen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Margins {
    /// The document's (`@page`), else 1 cm.
    Default,
    /// None.
    None,
    /// The printer's minimum (6.35 mm, a quarter inch).
    Minimum,
    /// Top, right, bottom, left in millimetres.
    Custom([f32; 4]),
}

/// What the preview's settings say.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// [`PDF`] or a printer's name.
    pub destination: String,
    /// The pages to print (`None`: all), as typed (`1-3, 5`).
    pub pages: Option<String>,
    /// Copies (printers).
    pub copies: u32,
    /// Landscape.
    pub landscape: bool,
    /// The paper's id ([`PAPERS`] or the printer's).
    pub paper: String,
    /// Margins.
    pub margins: Margins,
    /// Scale in percent (`None`: 100 %).
    pub scale: Option<u32>,
    /// Headers and footers (date, title, URL, page numbers).
    pub headers: bool,
    /// Background colours and images.
    pub backgrounds: bool,
    /// Only the selection.
    pub selection: bool,
    /// Pages per sheet: 1, 2, 4, 6, 9 or 16.
    pub per_sheet: u32,
    /// Two-sided (printers).
    pub duplex: bool,
    /// Colour (printers; `false`: black and white).
    pub color: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            destination: PDF.into(),
            pages: None,
            copies: 1,
            landscape: false,
            paper: "a4".into(),
            margins: Margins::Default,
            scale: None,
            headers: false,
            backgrounds: false,
            selection: false,
            per_sheet: 1,
            duplex: false,
            color: true,
        }
    }
}

fn params(url: &str) -> Vec<(String, String)> {
    let Some(query) = url
        .split_once('?')
        .map(|q| q.1.split('#').next().unwrap_or(""))
    else {
        return Vec::new();
    };
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .take(64)
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (decode_component(k), decode_component(v))
        })
        .collect()
}

impl Settings {
    /// The settings of a `rustomium://print/…?…` URL (unknown or invalid
    /// values keep the defaults).
    pub fn from_url(url: &str) -> Settings {
        let mut s = Settings::default();
        let mut margins = [10.0f32; 4];
        let mut custom = false;
        let mut pages_all = false;
        let mut scale_default = false;
        for (k, v) in params(url) {
            let v = v.trim().to_owned();
            let on = v == "1" || v == "on" || v == "true";
            match k.as_str() {
                "dest" if !v.is_empty() && v.len() <= 512 => s.destination = v,
                "pages" => pages_all = v == "all",
                "scaling" => scale_default = v == "default",
                "range" if !v.is_empty() && v.len() <= 200 => s.pages = Some(v),
                "copies" => s.copies = v.parse::<u32>().unwrap_or(1).clamp(1, 999),
                "layout" => s.landscape = v == "landscape",
                "paper" if !v.is_empty() && v.len() <= 128 => s.paper = v,
                "margins" => {
                    s.margins = match v.as_str() {
                        "none" => Margins::None,
                        "minimum" => Margins::Minimum,
                        "custom" => {
                            custom = true;
                            Margins::Default
                        }
                        _ => Margins::Default,
                    }
                }
                "mt" | "mr" | "mb" | "ml" => {
                    let i = ["mt", "mr", "mb", "ml"]
                        .iter()
                        .position(|x| *x == k)
                        .unwrap_or(0);
                    if let Ok(mm) = v.parse::<f32>()
                        && mm.is_finite()
                    {
                        margins[i] = mm.clamp(0.0, 200.0);
                    }
                }
                "scale" => {
                    s.scale = v
                        .parse::<u32>()
                        .ok()
                        .map(|p| p.clamp(10, 400))
                        .filter(|p| *p != 100);
                }
                "headers" => s.headers = on,
                "bg" => s.backgrounds = on,
                "sel" => s.selection = on,
                "sheet" => {
                    let n = v.parse::<u32>().unwrap_or(1);
                    s.per_sheet = if [1, 2, 4, 6, 9, 16].contains(&n) {
                        n
                    } else {
                        1
                    };
                }
                "duplex" => s.duplex = on,
                "color" => s.color = v != "bw",
                _ => {}
            }
        }
        if custom {
            s.margins = Margins::Custom(margins);
        }
        if pages_all {
            s.pages = None;
        }
        if scale_default {
            s.scale = None;
        }
        s
    }
}

/// The pages of `range` (1-based as typed, e.g. `1-3, 5, 8-`) among
/// `count` pages, as indices in order; an error message if it is not a
/// valid range.
pub fn page_range(range: &str, count: usize) -> Result<Vec<usize>, String> {
    let mut out: Vec<usize> = Vec::new();
    for part in range.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let num = |s: &str| -> Result<usize, String> {
            s.trim()
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=count.max(1)).contains(n))
                .ok_or_else(|| format!("Pages must be between 1 and {count}"))
        };
        let (a, b) = match part.split_once('-') {
            Some((a, b)) => (
                if a.trim().is_empty() { 1 } else { num(a)? },
                if b.trim().is_empty() { count } else { num(b)? },
            ),
            None => {
                let n = num(part)?;
                (n, n)
            }
        };
        if a > b {
            return Err(format!("Invalid range {part}"));
        }
        for p in a..=b {
            if !out.contains(&(p - 1)) && out.len() < 10_000 {
                out.push(p - 1);
            }
        }
    }
    if out.is_empty() {
        return Err("Enter pages to print, e.g. 1-5, 8".into());
    }
    Ok(out)
}

/// A destination the preview offers.
#[derive(Debug, Clone, PartialEq)]
pub struct Destination {
    /// Its value ([`PDF`] or the printer's name).
    pub id: String,
    /// What the list shows.
    pub label: String,
}

/// What the destination can do (printers; "Save as PDF" has the
/// standard papers and none of the rest).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Capabilities {
    /// Papers: (id, label).
    pub papers: Vec<(String, String)>,
    /// Two-sided printing.
    pub duplex: bool,
    /// Colour.
    pub color: bool,
    /// Copies.
    pub copies: bool,
}

/// The preview page.
#[derive(Debug, Clone, PartialEq)]
pub struct View<'a> {
    /// The document's title.
    pub title: &'a str,
    /// Destinations: "Save as PDF" first, then the printers.
    pub destinations: &'a [Destination],
    /// What the chosen destination can do.
    pub capabilities: &'a Capabilities,
    /// The settings.
    pub settings: &'a Settings,
    /// Whether the document has a selection.
    pub has_selection: bool,
}

const STYLE: &str = "
html { color-scheme: light dark; }
body { font: 13px system-ui, sans-serif; margin: 0; background: #525659; color: #202124; overflow: hidden; }
#preview { position: fixed; left: 0; top: 0; bottom: 0; right: 340px; overflow-y: auto; padding: 20px 0; text-align: center; }
.page { display: block; margin: 0 auto 16px; max-width: calc(100% - 48px); box-shadow: 0 2px 8px rgba(0,0,0,.5); background: #fff; }
.num { color: #e8eaed; font-size: 12px; margin: -10px 0 16px; }
#side { position: fixed; top: 0; right: 0; bottom: 0; width: 340px; background: #fff; display: flex; flex-direction: column; }
#side h1 { font-size: 20px; font-weight: 400; margin: 20px 20px 4px; }
#count { color: #5f6368; margin: 0 20px 12px; min-height: 16px; }
#options { flex: 1; overflow-y: auto; padding: 0 20px; }
.row { display: flex; align-items: center; margin: 12px 0; min-height: 30px; }
.row > label.k { width: 110px; flex: none; color: #3c4043; }
.row select, .row input[type=text], .row input[type=number] { flex: 1; padding: 5px 6px; font-size: 13px; }
.sub { margin: -6px 0 8px 110px; }
.sub input { width: 52px; padding: 4px; font-size: 13px; }
.check { display: block; margin: 8px 0 8px 110px; }
.error { color: #d93025; margin-left: 110px; }
#buttons { padding: 16px 20px; border-top: 1px solid #dadce0; text-align: right; }
#buttons button { padding: 7px 18px; font-size: 13px; margin-left: 8px; border-radius: 4px; border: 1px solid #dadce0; background: #fff; color: #1a73e8; }
#buttons button.primary { background: #1a73e8; color: #fff; border-color: #1a73e8; }
.busy { color: #e8eaed; margin-top: 40px; }
@media (prefers-color-scheme: dark) {
  #side { background: #292a2d; color: #e8eaed; } .row > label.k { color: #bdc1c6; } #count { color: #9aa0a6; }
  #buttons { border-color: #5f6368; } #buttons button { background: #292a2d; color: #8ab4f8; border-color: #5f6368; }
  #buttons button.primary { background: #8ab4f8; color: #202124; border-color: #8ab4f8; }
}
";

/// The script: every change asks the browser to apply the settings.
const SCRIPT: &str = "
const form = document.getElementById('settings');
function query() {
  const q = [];
  for (const el of form.elements) {
    if (!el.name) continue;
    if (el.type === 'checkbox') { q.push(el.name + '=' + (el.checked ? '1' : '0')); continue; }
    if (el.type === 'radio' && !el.checked) continue;
    q.push(encodeURIComponent(el.name) + '=' + encodeURIComponent(el.value));
  }
  return q.join('&');
}
function send(action) { location.replace('rustomium://print/' + action + '?' + query()); }
function show() {
  const custom = form.elements.pages.value === 'custom';
  document.getElementById('range-row').style.display = custom ? '' : 'none';
  document.getElementById('margin-row').style.display = form.elements.margins.value === 'custom' ? '' : 'none';
  document.getElementById('scale-row').style.display = form.elements.scaling.value === 'custom' ? '' : 'none';
}
let timer = 0;
form.addEventListener('change', () => { show(); send('set'); });
form.addEventListener('input', (e) => {
  if (e.target.type !== 'text' && e.target.type !== 'number') return;
  clearTimeout(timer);
  timer = setTimeout(() => send('set'), 500);
});
form.addEventListener('submit', (e) => { e.preventDefault(); send('print'); });
document.getElementById('cancel').addEventListener('click', () => send('cancel'));
document.addEventListener('keydown', (e) => { if (e.key === 'Escape') send('cancel'); });
";

fn option(value: &str, label: &str, selected: bool) -> String {
    format!(
        "<option value=\"{}\"{}>{}</option>",
        escape(value),
        if selected { " selected" } else { "" },
        escape(label)
    )
}

fn hidden(hide: bool) -> &'static str {
    if hide { " style=\"display:none\"" } else { "" }
}

fn mm(v: f32) -> String {
    let r = (v * 10.0).round() / 10.0;
    if r == r.trunc() {
        format!("{}", r as i64)
    } else {
        format!("{r:.1}")
    }
}

/// The settings that depend on the destination (the element `options`).
pub fn options_html(view: &View<'_>) -> String {
    let s = view.settings;
    let caps = view.capabilities;
    let printer = s.destination != PDF;
    let mut out = String::new();
    // Destination.
    out.push_str(
        "<div class=row><label class=k for=dest>Destination</label><select id=dest name=dest>",
    );
    for d in view.destinations {
        out.push_str(&option(&d.id, &d.label, d.id == s.destination));
    }
    out.push_str("</select></div>");
    // Pages.
    let custom = s.pages.is_some();
    out.push_str(
        "<div class=row><label class=k for=pages>Pages</label><select id=pages name=pages>",
    );
    out.push_str(&option("all", "All", !custom));
    out.push_str(&option("custom", "Custom", custom));
    out.push_str("</select></div>");
    out.push_str(&format!(
        "<div class=sub id=range-row{}><input type=text name=range style=\"width:180px\" placeholder=\"e.g. 1-5, 8, 11-13\" value=\"{}\"></div>",
        hidden(!custom),
        escape(s.pages.as_deref().unwrap_or(""))
    ));
    if printer && caps.copies {
        out.push_str(&format!(
            "<div class=row><label class=k for=copies>Copies</label><input id=copies type=number min=1 max=999 name=copies value=\"{}\"></div>",
            s.copies
        ));
    }
    // Layout.
    out.push_str(
        "<div class=row><label class=k for=layout>Layout</label><select id=layout name=layout>",
    );
    out.push_str(&option("portrait", "Portrait", !s.landscape));
    out.push_str(&option("landscape", "Landscape", s.landscape));
    out.push_str("</select></div>");
    if printer && caps.color {
        out.push_str(
            "<div class=row><label class=k for=color>Colour</label><select id=color name=color>",
        );
        out.push_str(&option("color", "Colour", s.color));
        out.push_str(&option("bw", "Black and white", !s.color));
        out.push_str("</select></div>");
    }
    // Paper.
    out.push_str(
        "<div class=row><label class=k for=paper>Paper size</label><select id=paper name=paper>",
    );
    if caps.papers.is_empty() {
        for (id, label, _, _) in PAPERS {
            out.push_str(&option(id, label, *id == s.paper));
        }
    } else {
        for (id, label) in &caps.papers {
            out.push_str(&option(id, label, *id == s.paper));
        }
    }
    out.push_str("</select></div>");
    // Pages per sheet.
    out.push_str("<div class=row><label class=k for=sheet>Pages per sheet</label><select id=sheet name=sheet>");
    for n in [1, 2, 4, 6, 9, 16] {
        out.push_str(&option(&n.to_string(), &n.to_string(), s.per_sheet == n));
    }
    out.push_str("</select></div>");
    // Margins.
    let (kind, values) = match s.margins {
        Margins::Default => ("default", [10.0; 4]),
        Margins::None => ("none", [0.0; 4]),
        Margins::Minimum => ("minimum", [6.35; 4]),
        Margins::Custom(m) => ("custom", m),
    };
    out.push_str(
        "<div class=row><label class=k for=margins>Margins</label><select id=margins name=margins>",
    );
    for (v, l) in [
        ("default", "Default"),
        ("none", "None"),
        ("minimum", "Minimum"),
        ("custom", "Custom"),
    ] {
        out.push_str(&option(v, l, v == kind));
    }
    out.push_str(&format!(
        "</select></div><div class=sub id=margin-row{}>",
        hidden(kind != "custom")
    ));
    for (i, (name, label)) in [
        ("mt", "Top"),
        ("mr", "Right"),
        ("mb", "Bottom"),
        ("ml", "Left"),
    ]
    .iter()
    .enumerate()
    {
        out.push_str(&format!(
            "<label>{label} <input type=number min=0 max=200 step=0.5 name={name} value=\"{}\"></label> ",
            mm(values[i])
        ));
    }
    out.push_str("mm</div>");
    // Scale.
    out.push_str(
        "<div class=row><label class=k for=scaling>Scale</label><select id=scaling name=scaling>",
    );
    out.push_str(&option("default", "Default", s.scale.is_none()));
    out.push_str(&option("custom", "Custom", s.scale.is_some()));
    out.push_str(&format!(
        "</select></div><div class=sub id=scale-row{}><input type=number min=10 max=400 name=scale value=\"{}\"> %</div>",
        hidden(s.scale.is_none()),
        s.scale.unwrap_or(100)
    ));
    if printer && caps.duplex {
        out.push_str(&format!(
            "<label class=check><input type=checkbox name=duplex{}> Print on both sides</label>",
            if s.duplex { " checked" } else { "" }
        ));
    }
    // Options.
    let check = |name: &str, label: &str, on: bool| {
        format!(
            "<label class=check><input type=checkbox name={name}{}> {label}</label>",
            if on { " checked" } else { "" }
        )
    };
    out.push_str("<div class=row><label class=k>Options</label></div>");
    out.push_str(&check("headers", "Headers and footers", s.headers));
    out.push_str(&check("bg", "Background graphics", s.backgrounds));
    if view.has_selection {
        out.push_str(&check("sel", "Selection only", s.selection));
    }
    out
}

/// The whole preview page (previews come later, see [`previews_html`]).
pub fn page(view: &View<'_>) -> String {
    let print_label = if view.settings.destination == PDF {
        "Save"
    } else {
        "Print"
    };
    format!(
        "<!doctype html><html><head><meta charset=utf-8><title>Print: {}</title><style>{STYLE}</style></head><body>\
         <div id=preview><div class=busy>Preparing preview…</div></div>\
         <form id=settings><div id=side><h1>Print</h1><div id=count></div>\
         <div id=options>{}</div>\
         <div id=buttons><button type=button id=cancel>Cancel</button><button type=submit class=primary id=go>{print_label}</button></div>\
         </div></form><script>{SCRIPT}</script></body></html>",
        escape(view.title),
        options_html(view),
    )
}

/// A page preview: a PNG `data:` URL and its size in CSS px.
#[derive(Debug, Clone, PartialEq)]
pub struct Preview {
    /// The image.
    pub data_url: String,
    /// Width and height to show.
    pub size: (f32, f32),
}

/// The previews (the element `preview`); `count` sheets in all, `shown`
/// of them with a preview.
pub fn previews_html(previews: &[Preview], count: usize) -> String {
    let mut out = String::new();
    for (i, p) in previews.iter().enumerate() {
        out.push_str(&format!(
            "<img class=page alt=\"Page {}\" src=\"{}\" style=\"width:{}px;aspect-ratio:{} / {}\"><div class=num>{}</div>",
            i + 1,
            escape(&p.data_url),
            p.size.0.round(),
            p.size.0.round(),
            p.size.1.round(),
            i + 1
        ));
    }
    if count > previews.len() {
        out.push_str(&format!(
            "<div class=num>{} more page(s)</div>",
            count - previews.len()
        ));
    }
    if count == 0 {
        out.push_str("<div class=busy>Nothing to print</div>");
    }
    out
}

/// The summary line (the element `count`).
pub fn count_html(sheets: usize, error: Option<&str>) -> String {
    match error {
        Some(e) => format!("<span style=\"color:#d93025\">{}</span>", escape(e)),
        None => format!(
            "{sheets} {}",
            if sheets == 1 {
                "sheet of paper"
            } else {
                "sheets of paper"
            }
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_from_urls() {
        let s = Settings::from_url(
            "rustomium://print/set?dest=pdf&pages=custom&range=1-3%2C5&copies=3&layout=landscape\
             &paper=letter&margins=custom&mt=5&mr=6&mb=7&ml=8&scaling=custom&scale=80&headers=1\
             &bg=0&sheet=4&duplex=1&color=bw",
        );
        assert_eq!(s.pages.as_deref(), Some("1-3,5"));
        assert_eq!(s.copies, 3);
        assert!(s.landscape);
        assert_eq!(s.paper, "letter");
        assert_eq!(s.margins, Margins::Custom([5.0, 6.0, 7.0, 8.0]));
        assert_eq!(s.scale, Some(80));
        assert!(s.headers && !s.backgrounds && s.duplex && !s.color);
        assert_eq!(s.per_sheet, 4);
        let d = Settings::from_url(
            "rustomium://print/set?copies=-4&sheet=5&scale=100&pages=all&range=2&scaling=default",
        );
        assert_eq!(d.copies, 1);
        assert_eq!(d.per_sheet, 1);
        assert_eq!(d.scale, None);
        assert_eq!(d.pages, None);
    }

    #[test]
    fn page_ranges() {
        assert_eq!(page_range("1-3, 5", 10), Ok(vec![0, 1, 2, 4]));
        assert_eq!(page_range("8-", 10), Ok(vec![7, 8, 9]));
        assert_eq!(page_range("-2,2", 10), Ok(vec![0, 1]));
        assert!(page_range("0", 10).is_err());
        assert!(page_range("11", 10).is_err());
        assert!(page_range("5-3", 10).is_err());
        assert!(page_range("x", 10).is_err());
        assert!(page_range("", 10).is_err());
    }

    #[test]
    fn the_page_escapes_and_offers_printer_options() {
        let caps = Capabilities {
            papers: vec![("A4".into(), "A4 <210 x 297>".into())],
            duplex: true,
            color: true,
            copies: true,
        };
        let dests = vec![
            Destination {
                id: PDF.into(),
                label: "Save as PDF".into(),
            },
            Destination {
                id: "Office \"1\"".into(),
                label: "Office \"1\"".into(),
            },
        ];
        let settings = Settings {
            destination: "Office \"1\"".into(),
            ..Settings::default()
        };
        let html = page(&View {
            title: "<b>doc</b>",
            destinations: &dests,
            capabilities: &caps,
            settings: &settings,
            has_selection: false,
        });
        assert!(html.contains("Print: &lt;b&gt;doc&lt;/b&gt;"));
        assert!(html.contains("value=\"Office &quot;1&quot;\" selected"));
        assert!(html.contains("name=duplex"));
        assert!(html.contains("name=copies"));
        assert!(html.contains("A4 &lt;210 x 297&gt;"));
        assert!(!html.contains("name=sel"));
    }
}
