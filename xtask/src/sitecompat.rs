//! `cargo xtask sitecompat`: captures live websites in rustOmium (headless
//! `--screenshot`) and in headless Chrome, classifies each rustOmium
//! capture (loaded / blank / error page / timeout / crashed), compares it
//! with Chrome's (SSIM and differing pixels) and writes a side-by-side
//! gallery.
//!
//! - Sites: `tests/sitecompat/sites.txt` (`<name> <url>` per line).
//! - Output: `target/sitecompat/<date>/` (`index.html`, `summary.json`,
//!   `rustomium/`, `chrome/`, `diff/`) and `target/sitecompat/latest.json`,
//!   which `cargo xtask testbench` summarizes.
//! - Each capture has its own time limit and runs in a child process that
//!   is killed with its whole process tree when the limit passes, so a
//!   hanging site cannot block the run. Chrome uses a temporary profile
//!   that is deleted afterwards.
//!
//! Live sites change, geo-target and sometimes show bot challenges to
//! headless browsers, so read the results as a compatibility snapshot,
//! not as a reproducible benchmark.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

use rustomium_gfx::RgbaImage;
use serde_json::{Value, json};

use crate::bench::chrome::{self, ChromeInfo};
use crate::bench::{imgdiff, proc};
use crate::suites::workspace_root;

const HELP: &str = "\
usage: cargo xtask sitecompat [options]

Captures every site of tests/sitecompat/sites.txt in rustOmium and headless Chrome (1280x900)
and writes target/sitecompat/<date>/index.html, summary.json and target/sitecompat/latest.json.

options:
  --site <name>       only this site (repeatable); results are merged into the day's summary
  --no-chrome         rustOmium only
  --chrome <path>     Chrome/Chromium/Edge executable (default: $CHROME, then auto-detect)
  --timeout <s>       time limit per capture and browser (default 90)
  --no-build          use the existing target/release/rustomium
";

/// Viewport of the captures.
const WIDTH: u32 = 1280;
const HEIGHT: u32 = 900;

/// A site of `sites.txt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Site {
    pub(crate) name: String,
    pub(crate) url: String,
}

/// Parses `sites.txt`: `<name> <url>` per line; blank lines and lines
/// starting with `#` are ignored. Names must be unique and file-name safe,
/// URLs must be http(s).
pub(crate) fn parse_sites(text: &str) -> Result<Vec<Site>, String> {
    let mut sites: Vec<Site> = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let (Some(name), Some(url), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(format!("line {}: expected `<name> <url>`", i + 1));
        };
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(format!("line {}: invalid site name {name:?}", i + 1));
        }
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err(format!("line {}: not an http(s) URL: {url}", i + 1));
        }
        if sites.iter().any(|s| s.name == name) {
            return Err(format!("line {}: duplicate site name {name}", i + 1));
        }
        sites.push(Site {
            name: name.to_owned(),
            url: url.to_owned(),
        });
    }
    Ok(sites)
}

/// The site list file.
pub(crate) fn sites_file() -> PathBuf {
    workspace_root()
        .join("tests")
        .join("sitecompat")
        .join("sites.txt")
}

#[derive(Debug, Default)]
struct Opts {
    sites: Vec<String>,
    no_chrome: bool,
    chrome: Option<String>,
    timeout: u64,
    no_build: bool,
}

fn parse_opts(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts {
        timeout: 90,
        ..Opts::default()
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || {
            it.next()
                .cloned()
                .ok_or_else(|| format!("missing value for {a}"))
        };
        match a.as_str() {
            "--site" => o.sites.push(value()?),
            "--no-chrome" => o.no_chrome = true,
            "--chrome" => o.chrome = Some(value()?),
            "--timeout" => {
                let v = value()?;
                o.timeout = v
                    .parse::<u64>()
                    .map_err(|_| format!("invalid number {v:?}"))?
                    .clamp(10, 900);
            }
            "--no-build" => o.no_build = true,
            other => return Err(format!("unknown option {other}")),
        }
    }
    Ok(o)
}

/// Outcome of one capture.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Capture {
    /// `loaded`, `blank`, `error-page`, `timeout` or `crashed`.
    pub(crate) status: &'static str,
    pub(crate) seconds: f64,
    pub(crate) message: String,
    /// rustOmium only: the load event fired before the screenshot.
    pub(crate) complete: Option<bool>,
}

/// Whether a screenshot is (nearly) a single colour: the luma range over
/// all pixels is below 8 levels.
pub(crate) fn is_blank(img: &RgbaImage) -> bool {
    let (mut lo, mut hi) = (u8::MAX, u8::MIN);
    for px in img.data.as_chunks::<4>().0 {
        // Composite on white, then Rec. 601 luma.
        let a = u32::from(px[3]);
        let c = |v: u8| (u32::from(v) * a + 255 * (255 - a)) / 255;
        let y = ((299 * c(px[0]) + 587 * c(px[1]) + 114 * c(px[2])) / 1000) as u8;
        lo = lo.min(y);
        hi = hi.max(y);
    }
    img.data.is_empty() || hi.saturating_sub(lo) < 8
}

/// Classifies a capture from the process outcome and the screenshot.
pub(crate) fn classify(
    timed_out: bool,
    image: Option<&RgbaImage>,
    error_page: bool,
) -> &'static str {
    match (timed_out, image) {
        (true, None) => "timeout",
        (_, None) => "crashed",
        (_, Some(_)) if error_page => "error-page",
        (_, Some(img)) if is_blank(img) => "blank",
        (_, Some(_)) => "loaded",
    }
}

/// Chrome's user agent without the `HeadlessChrome` token (some sites
/// block it outright).
fn chrome_user_agent(version: &str) -> String {
    let major = version.split('.').next().unwrap_or("140");
    let platform = if cfg!(windows) {
        "Windows NT 10.0; Win64; x64"
    } else if cfg!(target_os = "macos") {
        "Macintosh; Intel Mac OS X 10_15_7"
    } else {
        "X11; Linux x86_64"
    };
    format!(
        "Mozilla/5.0 ({platform}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
    )
}

fn capture_rustomium(exe: &Path, url: &str, out: &Path, timeout: Duration) -> Capture {
    let _ = std::fs::remove_file(out);
    let mut cmd = crate::bench::browser_command(exe);
    cmd.arg("--screenshot").arg(out).args([
        "--content-only",
        "--width",
        &WIDTH.to_string(),
        "--height",
        &HEIGHT.to_string(),
        "--timeout",
        "20000",
        "--bench-json",
        url,
    ]);
    let r = match proc::run(&mut cmd, timeout) {
        Ok(r) => r,
        Err(e) => {
            return Capture {
                status: "crashed",
                seconds: 0.0,
                message: e,
                complete: None,
            };
        }
    };
    // The renderer's diagnostics (`RUSTOMIUM_VERIFY_*`, traces) next to
    // the capture.
    let _ = std::fs::write(out.with_extension("log"), &r.stderr);
    let bench = r
        .stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .find(|v| v.get("bench").is_some());
    let image = if r.timed_out {
        None
    } else {
        RgbaImage::load_png(out).ok()
    };
    let error_page = bench
        .as_ref()
        .is_some_and(|b| b["error_page"].as_bool() == Some(true));
    let status = classify(r.timed_out, image.as_ref(), error_page);
    let message = match status {
        "timeout" => format!("killed after {} s", timeout.as_secs()),
        "crashed" => format!(
            "exit {:?}: {}",
            r.code,
            last_lines(&r.stderr, 2).replace('\n', " | ")
        ),
        _ => String::new(),
    };
    Capture {
        status,
        seconds: r.wall.as_secs_f64(),
        message,
        complete: bench.and_then(|b| b["complete"].as_bool()),
    }
}

fn capture_chrome(
    info: &ChromeInfo,
    profile: &Path,
    url: &str,
    out: &Path,
    timeout: Duration,
) -> Capture {
    let _ = std::fs::remove_file(out);
    let _ = std::fs::remove_dir_all(profile);
    let mut cmd = Command::new(&info.path);
    cmd.args([
        "--headless=new",
        "--disable-gpu",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-extensions",
        "--disable-breakpad",
        "--disable-crash-reporter",
        "--disable-component-update",
        "--disable-sync",
        "--hide-scrollbars",
        "--force-device-scale-factor=1",
        "--virtual-time-budget=8000",
    ])
    .arg(format!("--window-size={WIDTH},{HEIGHT}"))
    .arg(format!("--user-agent={}", chrome_user_agent(&info.version)))
    .arg(format!("--user-data-dir={}", profile.display()))
    .arg(format!("--screenshot={}", out.display()))
    .arg(url);
    let r = proc::run(&mut cmd, timeout);
    let _ = std::fs::remove_dir_all(profile);
    let r = match r {
        Ok(r) => r,
        Err(e) => {
            return Capture {
                status: "crashed",
                seconds: 0.0,
                message: e,
                complete: None,
            };
        }
    };
    let image = if r.timed_out {
        None
    } else {
        RgbaImage::load_png(out).ok()
    };
    let status = classify(r.timed_out, image.as_ref(), false);
    Capture {
        status,
        seconds: r.wall.as_secs_f64(),
        message: if status == "timeout" {
            format!("killed after {} s", timeout.as_secs())
        } else {
            String::new()
        },
        complete: None,
    }
}

fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

fn capture_json(c: &Capture) -> Value {
    json!({
        "status": c.status,
        "seconds": (c.seconds * 10.0).round() / 10.0,
        "message": c.message,
        "complete": c.complete,
    })
}

/// Counts per status and the mean SSIM over the sites captured by both.
pub(crate) fn summarize(sites: &[Value]) -> Value {
    let statuses = ["loaded", "blank", "error-page", "timeout", "crashed"];
    let count = |who: &str| {
        let mut m = serde_json::Map::new();
        for s in statuses {
            let n = sites.iter().filter(|r| r[who]["status"] == s).count();
            m.insert(s.into(), json!(n));
        }
        Value::Object(m)
    };
    let ssim: Vec<f64> = sites.iter().filter_map(|r| r["ssim"].as_f64()).collect();
    let mut sorted = ssim.clone();
    sorted.sort_by(f64::total_cmp);
    json!({
        "sites": sites.len(),
        "rustomium": count("rustomium"),
        "chrome": count("chrome"),
        "compared": ssim.len(),
        "mean_ssim": (!ssim.is_empty()).then(|| (ssim.iter().sum::<f64>() / ssim.len() as f64 * 1e3).round() / 1e3),
        "median_ssim": (!sorted.is_empty()).then(|| sorted[sorted.len() / 2]),
    })
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    let opts = match parse_opts(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("xtask sitecompat: {e}\n\n{HELP}");
            return ExitCode::FAILURE;
        }
    };
    let sites = match std::fs::read_to_string(sites_file())
        .map_err(|e| format!("cannot read {}: {e}", sites_file().display()))
        .and_then(|t| parse_sites(&t))
    {
        Ok(s) => s,
        Err(e) => {
            eprintln!("xtask sitecompat: {e}");
            return ExitCode::FAILURE;
        }
    };
    let selected: Vec<&Site> = sites
        .iter()
        .filter(|s| opts.sites.is_empty() || opts.sites.contains(&s.name))
        .collect();
    if selected.is_empty() {
        eprintln!("xtask sitecompat: no site matches {:?}", opts.sites);
        return ExitCode::FAILURE;
    }
    if !opts.no_build
        && let Some(code) = crate::bench::build_release("sitecompat", args)
    {
        return code;
    }
    match capture_all(&opts, &selected) {
        Ok(dir) => {
            eprintln!(
                "xtask sitecompat: wrote {}",
                dir.join("index.html").display()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("xtask sitecompat: {e}");
            ExitCode::FAILURE
        }
    }
}

fn capture_all(opts: &Opts, selected: &[&Site]) -> Result<PathBuf, String> {
    let root = workspace_root().join("target").join("sitecompat");
    let date = crate::bench::date_today();
    let dir = root.join(&date);
    for sub in ["rustomium", "chrome", "diff"] {
        std::fs::create_dir_all(dir.join(sub)).map_err(|e| e.to_string())?;
    }
    let _ = std::fs::create_dir_all(root.join("bin"));
    // A frozen copy: a concurrent build must not swap the binary mid-run.
    let built = crate::bench::release_exe("rustomium");
    if !built.is_file() {
        return Err(format!("{} is missing", built.display()));
    }
    let exe = root.join("bin").join(built.file_name().expect("file name"));
    let exe = match std::fs::copy(&built, &exe)
        .and_then(|_| crate::bench::copy_shipped_dlls(&built, &root.join("bin")))
    {
        Ok(()) => exe,
        Err(_) => built,
    };
    let version = crate::bench::browser_command(&exe)
        .arg("--version")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    let chrome = if opts.no_chrome {
        Err("skipped (--no-chrome)".to_owned())
    } else {
        chrome::find(opts.chrome.as_deref())
    };
    if let Err(e) = &chrome {
        eprintln!("xtask sitecompat: Chrome: {e}");
    }
    // Earlier results of the day (a `--site` run merges into them).
    let mut rows: Vec<Value> = std::fs::read_to_string(dir.join("summary.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["sites"].as_array().cloned())
        .unwrap_or_default();
    let timeout = Duration::from_secs(opts.timeout);
    let profile = dir.join("chrome-profile");
    for site in selected {
        eprintln!("xtask sitecompat: {} {}", site.name, site.url);
        let rpath = dir.join("rustomium").join(format!("{}.png", site.name));
        let cpath = dir.join("chrome").join(format!("{}.png", site.name));
        // Both browsers at once: the captures are network-bound.
        let (ours, theirs) = std::thread::scope(|s| {
            let ours = s.spawn(|| capture_rustomium(&exe, &site.url, &rpath, timeout));
            let theirs = chrome
                .as_ref()
                .ok()
                .map(|c| s.spawn(|| capture_chrome(c, &profile, &site.url, &cpath, timeout)));
            (
                ours.join().expect("capture thread"),
                theirs.map(|t| t.join().expect("capture thread")),
            )
        });
        let mut row = json!({
            "name": site.name,
            "url": site.url,
            "rustomium": capture_json(&ours),
            "chrome": match &theirs {
                Some(c) => capture_json(c),
                None => json!({ "status": "skipped", "message": chrome.as_ref().err() }),
            },
        });
        if ours.status != "timeout"
            && ours.status != "crashed"
            && let Some(t) = &theirs
            && t.status != "timeout"
            && t.status != "crashed"
            && let (Ok(a), Ok(b)) = (RgbaImage::load_png(&rpath), RgbaImage::load_png(&cpath))
        {
            let f = imgdiff::compare(&a, &b, imgdiff::TOLERANCE);
            let _ = imgdiff::diff_image(&a, &b, imgdiff::TOLERANCE)
                .save_png(dir.join("diff").join(format!("{}.png", site.name)));
            row["ssim"] = json!((f.ssim * 1000.0).round() / 1000.0);
            row["differing_pct"] = json!((f.differing_pct * 10.0).round() / 10.0);
        }
        eprintln!(
            "xtask sitecompat:   rustOmium {} ({:.1} s), Chrome {}, SSIM {}",
            ours.status,
            ours.seconds,
            theirs.as_ref().map_or("skipped", |c| c.status),
            row["ssim"]
                .as_f64()
                .map_or("—".into(), |s| format!("{s:.3}"))
        );
        rows.retain(|r| r["name"] != site.name.as_str());
        rows.push(row);
    }
    let _ = std::fs::remove_dir_all(&profile);
    // Keep the order of sites.txt (sites no longer listed go last).
    let order: Vec<String> =
        parse_sites(&std::fs::read_to_string(sites_file()).unwrap_or_default())
            .unwrap_or_default()
            .into_iter()
            .map(|s| s.name)
            .collect();
    rows.sort_by_key(|r| {
        order
            .iter()
            .position(|n| r["name"] == n.as_str())
            .unwrap_or(usize::MAX)
    });
    let summary = json!({
        "date": date,
        "dir": format!("target/sitecompat/{date}"),
        "viewport": format!("{WIDTH}x{HEIGHT}"),
        "rustomium": version,
        "chrome": match &chrome {
            Ok(c) => json!(format!("{} {}", c.name, c.version)),
            Err(e) => json!({ "missing": e }),
        },
        "timeout_s": opts.timeout,
        "method": "rustomium --screenshot --content-only --timeout 20000 (headless, 1280x900) and Chrome --headless=new --screenshot --virtual-time-budget=8000 with a desktop user agent, both at the same time per site, each killed with its process tree after the time limit. Status: loaded (a screenshot with content), blank (luma range < 8), error-page (rustOmium's network error page), timeout, crashed (no screenshot). SSIM and differing pixels (channel difference > 16) over the common area.",
        "summary": summarize(&rows),
        "sites": rows,
    });
    let text = serde_json::to_string_pretty(&summary).expect("serializes");
    std::fs::write(dir.join("summary.json"), &text).map_err(|e| e.to_string())?;
    std::fs::write(root.join("latest.json"), &text).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("index.html"), gallery_html(&summary)).map_err(|e| e.to_string())?;
    Ok(dir)
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The side-by-side gallery.
pub(crate) fn gallery_html(summary: &Value) -> String {
    let mut s = String::from(
        "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width\">\
         <title>Site compatibility</title><style>\
         :root{color-scheme:light dark;--bg:#fff;--fg:#1a1a1a;--line:#ccc;--ok:#1a7f37;--bad:#c62828;--warn:#9a6700}\
         @media (prefers-color-scheme:dark){:root{--bg:#161616;--fg:#e8e8e8;--line:#444;--ok:#4ac26b;--bad:#ff7b72;--warn:#d29922}}\
         body{font:14px system-ui,sans-serif;margin:16px;background:var(--bg);color:var(--fg)}\
         table{border-collapse:collapse}td,th{border:1px solid var(--line);padding:4px;vertical-align:top;text-align:left}\
         img{width:300px;display:block}.loaded{color:var(--ok)}.blank,.error-page{color:var(--warn)}\
         .timeout,.crashed{color:var(--bad)}.wrap{overflow-x:auto}</style>\n",
    );
    let _ = writeln!(
        s,
        "<h1>Site compatibility, {}</h1><p>rustOmium {} vs {} (headless, {}). {}</p>",
        esc(summary["date"].as_str().unwrap_or("")),
        esc(summary["rustomium"].as_str().unwrap_or("")),
        esc(summary["chrome"].as_str().unwrap_or("Chrome (not run)")),
        esc(summary["viewport"].as_str().unwrap_or("")),
        esc(summary["method"].as_str().unwrap_or("")),
    );
    s.push_str("<div class=wrap><table><tr><th>Site</th><th>rustOmium</th><th>Chrome</th><th>Diff</th></tr>\n");
    for r in summary["sites"].as_array().into_iter().flatten() {
        let name = esc(r["name"].as_str().unwrap_or(""));
        let cell = |who: &str| {
            let st = r[who]["status"].as_str().unwrap_or("?");
            let img = if st == "timeout" || st == "crashed" || st == "skipped" {
                String::new()
            } else {
                format!(
                    "<a href=\"{who}/{name}.png\"><img loading=lazy src=\"{who}/{name}.png\" alt=\"{who} {name}\"></a>"
                )
            };
            format!(
                "<td><b class=\"{}\">{}</b> {:.1} s<br><small>{}</small>{img}</td>",
                esc(st),
                esc(st),
                r[who]["seconds"].as_f64().unwrap_or(0.0),
                esc(r[who]["message"].as_str().unwrap_or(""))
            )
        };
        let diff = match r["ssim"].as_f64() {
            Some(v) => format!(
                "<td>SSIM {v:.3}<br>{}% px differ<a href=\"diff/{name}.png\"><img loading=lazy src=\"diff/{name}.png\" alt=\"diff {name}\"></a></td>",
                r["differing_pct"].as_f64().unwrap_or(0.0)
            ),
            None => "<td>—</td>".into(),
        };
        let _ = writeln!(
            s,
            "<tr><th><a href=\"{}\">{name}</a></th>{}{}{diff}</tr>",
            esc(r["url"].as_str().unwrap_or("")),
            cell("rustomium"),
            cell("chrome")
        );
    }
    s.push_str("</table></div>\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_site_list() {
        let sites = parse_sites("# comment\n\nddg https://duckduckgo.com/\n  wiki   https://en.wikipedia.org/wiki/Main_Page  \n").unwrap();
        assert_eq!(sites.len(), 2);
        assert_eq!(sites[1].name, "wiki");
        assert_eq!(sites[1].url, "https://en.wikipedia.org/wiki/Main_Page");
        assert!(parse_sites("a https://x/\na https://y/").is_err());
        assert!(parse_sites("a ftp://x/").is_err());
        assert!(parse_sites("a").is_err());
        assert!(parse_sites("a b c").is_err());
        assert!(parse_sites("a/b https://x/").is_err());
    }

    #[test]
    fn tracked_site_list_is_valid() {
        let text = std::fs::read_to_string(sites_file()).unwrap();
        let sites = parse_sites(&text).unwrap();
        assert!(sites.len() >= 20, "{}", sites.len());
        for name in ["ti", "ansa", "html5test", "wiki-art"] {
            assert!(sites.iter().any(|s| s.name == name), "{name} missing");
        }
    }

    #[test]
    fn classifies_captures() {
        let mut white = RgbaImage::new(4, 4);
        white.data.fill(255);
        let mut page = white.clone();
        page.data[0..3].fill(0);
        assert_eq!(classify(true, None, false), "timeout");
        assert_eq!(classify(false, None, false), "crashed");
        assert_eq!(classify(false, Some(&white), false), "blank");
        assert_eq!(classify(false, Some(&page), false), "loaded");
        assert_eq!(classify(false, Some(&page), true), "error-page");
        // Transparent pixels count as white.
        assert!(is_blank(&RgbaImage::new(2, 2)));
    }

    #[test]
    fn summary_and_gallery() {
        let rows = vec![
            json!({ "name": "a", "url": "https://a/", "rustomium": { "status": "loaded", "seconds": 3.0 }, "chrome": { "status": "loaded", "seconds": 2.0 }, "ssim": 0.8, "differing_pct": 10.0 }),
            json!({ "name": "b<", "url": "https://b/", "rustomium": { "status": "timeout", "seconds": 90.0, "message": "killed" }, "chrome": { "status": "loaded", "seconds": 2.0 } }),
        ];
        let s = summarize(&rows);
        assert_eq!(s["rustomium"]["loaded"], 1);
        assert_eq!(s["rustomium"]["timeout"], 1);
        assert_eq!(s["chrome"]["loaded"], 2);
        assert_eq!(s["mean_ssim"], 0.8);
        let html = gallery_html(&json!({ "date": "2026-01-01", "sites": rows }));
        assert!(html.contains("b&lt;") && html.contains("SSIM 0.800"));
        assert!(!html.contains("rustomium/b&lt;.png"));
        assert!(chrome_user_agent("157.0.1.2").contains("Chrome/157.0.0.0"));
        assert!(
            parse_opts(&["--timeout".into(), "5".into()])
                .unwrap()
                .timeout
                == 10
        );
        assert!(parse_opts(&["--bogus".into()]).is_err());
    }
}
