//! `cargo xtask bench loadtime`: rustOmium page-load time and where the
//! renderer's main thread spends it, over the recorded corpus (the default
//! real pages plus [`corpus::HEAVY_PAGES`]).
//!
//! Each run is a fresh `rustomium --screenshot --bench-json` process with
//! `RUSTOMIUM_LOAD_STATS=1`, so the renderer reports its time breakdown
//! (style, layout, paint, parse + script, busy, layout counts) on stderr.
//! `--compare <exe>` adds other rustOmium binaries (for example a copy of
//! the baseline build); runs are interleaved (run 1 of every binary on
//! every page, then run 2, ...) so all binaries see the same background
//! load. `--latency <ms>` delays every response of the local server (a
//! simulated network round trip). Results: `target/bench/loadtime.json`
//! and `target/bench/loadtime.md`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};

use super::stats::{median, round};
use super::{Bench, corpus, parse_bench_line, proc, server, tail};

/// Breakdown fields reported by the renderer (`rustomium-load-stats`).
const STAT_FIELDS: &[&str] = &[
    "busy_ms",
    "script_ms",
    "style_ms",
    "layout_ms",
    "paint_ms",
    "restyles",
    "layouts",
    "forced_layouts",
    "kept_layouts",
    "incremental_restyles",
    "preloads",
    "preloads_used",
    "parse_done_ms",
];

/// The last `rustomium-load-stats` line with `when == complete`, else the
/// last one (shutdown).
pub(crate) fn parse_load_stats(stderr: &str) -> Option<Value> {
    let all: Vec<Value> = stderr
        .lines()
        .filter_map(|l| l.split_once("rustomium-load-stats ").map(|(_, j)| j))
        .filter_map(|j| serde_json::from_str::<Value>(j.trim()).ok())
        .collect();
    all.iter()
        .rev()
        .find(|v| v["when"] == "complete")
        .or_else(|| all.last())
        .cloned()
}

struct Sample {
    first_frame: f64,
    load: f64,
    stats: Option<Value>,
}

/// A measured binary: name, path and environment variables.
type Binary = (String, PathBuf, Vec<(String, String)>);

/// A `--compare` value: `<exe>` or `<exe>@NAME=VALUE[@NAME=VALUE...]`
/// (environment variables for that run; an empty `<exe>` is the current
/// binary, so `@RUSTOMIUM_NO_PRELOAD=1` measures a switch).
fn compare_spec(spec: &str, i: usize, current: &Path) -> Binary {
    let mut parts = spec.split('@');
    let exe = parts.next().unwrap_or_default();
    let env: Vec<(String, String)> = parts
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    let path = if exe.is_empty() {
        current.to_path_buf()
    } else {
        PathBuf::from(exe)
    };
    let mut name = if exe.is_empty() {
        "current".to_owned()
    } else {
        Path::new(exe).file_stem().map_or_else(
            || format!("compare{i}"),
            |s| s.to_string_lossy().into_owned(),
        )
    };
    for (k, v) in &env {
        name.push_str(&format!(" {k}={v}"));
    }
    (name, path, env)
}

fn run_one(
    exe: &Path,
    env: &[(String, String)],
    url: &str,
    out: &Path,
    log: Option<&Path>,
) -> Result<Sample, String> {
    let mut cmd = Command::new(exe);
    cmd.envs(env.iter().map(|(k, v)| (k, v)));
    cmd.env("RUSTOMIUM_LOAD_STATS", "1")
        .arg("--screenshot")
        .arg(out)
        .args([
            "--content-only",
            "--width",
            "1280",
            "--height",
            "800",
            "--timeout",
            "30000",
            "--bench-json",
        ])
        .arg(url);
    let r = proc::run(&mut cmd, Duration::from_secs(90))?;
    if let Some(log) = log {
        let _ = std::fs::write(log, &r.stderr);
    }
    if r.timed_out {
        return Err("timed out (90 s)".into());
    }
    let v = parse_bench_line(&r.stdout, "bench").ok_or_else(|| {
        format!(
            "no timings (exit {:?}): {}",
            r.code,
            tail(&r.stderr, 3).replace('\n', " | ")
        )
    })?;
    let load = if v["complete"].as_bool() == Some(true) {
        v["load_ms"].as_f64().unwrap_or(f64::NAN)
    } else {
        f64::NAN
    };
    Ok(Sample {
        first_frame: v["first_frame_ms"].as_f64().unwrap_or(f64::NAN),
        load,
        stats: parse_load_stats(&r.stderr),
    })
}

fn med(v: &[f64]) -> Value {
    median(v).map_or(Value::Null, |m| json!(round(m)))
}

impl Bench {
    pub(super) fn loadtime(&mut self) -> Value {
        eprintln!("xtask bench: loadtime");
        let dir = self.dir.join("corpus");
        let all: Vec<corpus::RealPage> = corpus::REAL_PAGES
            .iter()
            .chain(corpus::HEAVY_PAGES)
            .filter(|p| self.opts.pages.is_empty() || self.opts.pages.iter().any(|f| f == p.id))
            .copied()
            .collect();
        let recorded = corpus::record_all(&dir, &all, self.opts.rerecord);
        let pages: Vec<corpus::RealPage> = all
            .iter()
            .zip(&recorded)
            .filter(|(_, r)| r.ok)
            .map(|(p, _)| *p)
            .collect();
        let latency = Duration::from_millis(self.opts.latency_ms);
        let latency_server = (!latency.is_zero())
            .then(|| {
                server::Server::start_with_latency(
                    self.dir.clone(),
                    server::Caching::NoStore,
                    latency,
                )
            })
            .transpose();
        let latency_server = match latency_server {
            Ok(s) => s,
            Err(e) => return json!({ "error": e }),
        };
        let origin = latency_server
            .as_ref()
            .map_or_else(|| self.server.origin(), server::Server::origin);
        let mut bins: Vec<Binary> = vec![("current".into(), self.rustomium.clone(), Vec::new())];
        for (i, c) in self.opts.compare.iter().enumerate() {
            bins.push(compare_spec(c, i, &self.rustomium));
        }
        let shot = self.dir.join("shots").join("loadtime.png");
        let _ = std::fs::create_dir_all(self.dir.join("shots"));
        // samples[page][bin]
        let mut samples: Vec<Vec<Vec<Sample>>> = pages
            .iter()
            .map(|_| bins.iter().map(|_| Vec::new()).collect())
            .collect();
        let mut errors: Vec<Value> = Vec::new();
        for run in 0..self.opts.runs {
            for (pi, page) in pages.iter().enumerate() {
                let url = format!("{origin}/corpus/{}/index.html", page.id);
                for (bi, (name, exe, env)) in bins.iter().enumerate() {
                    let log = self.opts.log_dir.as_ref().map(|d| {
                        let _ = std::fs::create_dir_all(d);
                        let safe: String = name
                            .chars()
                            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                            .collect();
                        Path::new(d).join(format!("{}-{safe}-{}.log", page.id, run + 1))
                    });
                    match run_one(exe, env, &url, &shot, log.as_deref()) {
                        Ok(s) => {
                            eprintln!(
                                "xtask bench:   run {} {} {name}: first frame {:.0} ms, load {:.0} ms",
                                run + 1,
                                page.id,
                                s.first_frame,
                                s.load
                            );
                            samples[pi][bi].push(s);
                        }
                        Err(e) => {
                            eprintln!("xtask bench:   run {} {} {name}: {e}", run + 1, page.id);
                            errors.push(json!({ "page": page.id, "binary": name, "error": e }));
                        }
                    }
                }
            }
        }
        let mut rows = Vec::new();
        for (pi, page) in pages.iter().enumerate() {
            let mut per_bin = serde_json::Map::new();
            for (bi, (name, _, _)) in bins.iter().enumerate() {
                let s = &samples[pi][bi];
                let ff: Vec<f64> = s.iter().map(|x| x.first_frame).collect();
                let load: Vec<f64> = s.iter().map(|x| x.load).collect();
                let mut row = json!({
                    "runs": s.len(),
                    "first_frame_ms": med(&ff),
                    "load_ms": med(&load),
                    "first_frame_samples": ff,
                    "load_samples": load,
                });
                for f in STAT_FIELDS {
                    let v: Vec<f64> = s
                        .iter()
                        .filter_map(|x| x.stats.as_ref()?[*f].as_f64())
                        .collect();
                    row[*f] = med(&v);
                }
                per_bin.insert(name.clone(), row);
            }
            rows.push(
                json!({ "id": page.id, "name": page.name, "url": page.url, "binaries": per_bin }),
            );
        }
        let result = json!({
            "method": "Fresh rustomium process per run (--screenshot --content-only --bench-json, 1280x800) with RUSTOMIUM_LOAD_STATS=1; offline corpus on a loopback server; medians; runs interleaved across binaries. first frame / load are measured by the browser from the navigation request; the breakdown is the renderer main thread up to the load event: script = parsing + script execution excluding style/layout/paint done inside it, busy = all main-thread work.",
            "runs": self.opts.runs,
            "latency_ms": self.opts.latency_ms,
            "binaries": bins.iter().map(|(n, p, e)| json!({ "name": n, "path": p.display().to_string(), "env": e })).collect::<Vec<_>>(),
            "pages": rows,
            "errors": errors,
        });
        let _ = std::fs::write(
            self.dir.join("loadtime.json"),
            serde_json::to_string_pretty(&result).expect("serializes"),
        );
        let md = loadtime_markdown(&result);
        let _ = std::fs::write(self.dir.join("loadtime.md"), &md);
        eprintln!("{md}");
        result
    }
}

/// The result as a Markdown table (one row per page and binary).
pub(crate) fn loadtime_markdown(r: &Value) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "# rustOmium page-load breakdown\n\n{} runs per page and binary, simulated latency {} ms; medians in ms.\n",
        r["runs"], r["latency_ms"]
    );
    s.push_str("| Page | Binary | First frame | Load | Busy | Script | Style | Layout | Paint | Restyles | Layouts (forced) | Kept |\n|---|---|---|---|---|---|---|---|---|---|---|---|\n");
    let f = |v: &Value| match v.as_f64() {
        Some(x) => format!("{x:.0}"),
        None => "–".into(),
    };
    for p in r["pages"].as_array().into_iter().flatten() {
        for (name, b) in p["binaries"].as_object().into_iter().flatten() {
            let _ = writeln!(
                s,
                "| {} | {name} | {} | {} | {} | {} | {} | {} | {} | {} | {} ({}) | {} |",
                p["id"].as_str().unwrap_or_default(),
                f(&b["first_frame_ms"]),
                f(&b["load_ms"]),
                f(&b["busy_ms"]),
                f(&b["script_ms"]),
                f(&b["style_ms"]),
                f(&b["layout_ms"]),
                f(&b["paint_ms"]),
                f(&b["restyles"]),
                f(&b["layouts"]),
                f(&b["forced_layouts"]),
                f(&b["kept_layouts"]),
            );
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_load_stats_lines() {
        let err = "noise\nrustomium-load-stats {\"when\":\"complete\",\"style_ms\":1.5}\nrustomium-load-stats {\"when\":\"shutdown\",\"style_ms\":3}\n";
        let v = parse_load_stats(err).expect("parsed");
        assert_eq!(v["style_ms"], 1.5);
        let v = parse_load_stats("rustomium-load-stats {\"when\":\"shutdown\",\"style_ms\":3}")
            .expect("parsed");
        assert_eq!(v["style_ms"], 3);
        assert!(parse_load_stats("nothing").is_none());
    }

    #[test]
    fn compare_specs() {
        let cur = Path::new("cur.exe");
        let (n, p, e) = compare_spec("@RUSTOMIUM_NO_PRELOAD=1", 0, cur);
        assert_eq!(
            (n.as_str(), p.as_path()),
            ("current RUSTOMIUM_NO_PRELOAD=1", cur)
        );
        assert_eq!(e, [("RUSTOMIUM_NO_PRELOAD".to_owned(), "1".to_owned())]);
        let (n, p, e) = compare_spec("old/base.exe", 1, cur);
        assert_eq!(
            (n.as_str(), p.as_path(), e.len()),
            ("base", Path::new("old/base.exe"), 0)
        );
    }

    #[test]
    fn markdown_table() {
        let r = json!({
            "runs": 3, "latency_ms": 0,
            "pages": [{ "id": "ansa", "binaries": { "current": { "first_frame_ms": 12.0, "load_ms": null, "layouts": 3, "forced_layouts": 1 } } }]
        });
        let md = loadtime_markdown(&r);
        assert!(md.contains("| ansa | current | 12 | – |"), "{md}");
        assert!(md.contains("3 (1)"), "{md}");
    }
}
