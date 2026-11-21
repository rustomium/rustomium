//! Release automation for the publishable library crates (D-17, roadmap E1–E4).
//!
//! ```text
//! cargo xtask release plan                       # crates, versions, what is already on crates.io
//! cargo xtask release bump <level>               # bump all crates of the group consistently
//! cargo xtask release check [--allow-dirty]      # preflight: git, changelog, deps rule, tests, docs, dry run
//! cargo xtask release publish [--execute] [--allow-dirty] [--tag] [--skip-checks]
//! ```
//!
//! `<level>`: `major`, `minor`, `patch`, `pre` (next pre-release number, e.g.
//! `alpha.1` → `alpha.2`), `alpha`/`beta`/`rc` (switch pre-release stage),
//! `release` (drop the pre-release tag), or an exact version (`=0.2.0`).
//!
//! `publish` is a **dry run unless `--execute` is given**. With `--execute` it
//! uploads, in dependency order (Cargo's multi-package publish), every crate of
//! the group whose current version is not on crates.io yet, so the same command
//! does the first publish and every later update. `--tag` creates the local git
//! tag `<group>-v<version>` afterwards (pushing it is left to you).
//!
//! The group is currently `oxide-js` (`crates/js/`, changelog
//! `crates/js/CHANGELOG.md`). Crates with `publish = false` are skipped.
//!
//! Authentication: locally, run `cargo login` once. In CI the release workflow
//! (`.github/workflows/release.yml`) gets a short-lived token through crates.io
//! Trusted Publishing and passes it as `CARGO_REGISTRY_TOKEN`.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use serde_json::Value;

/// A set of crates released together with one version number.
struct Group {
    name: &'static str,
    /// Directory (relative to the workspace root) containing the crates.
    dir: &'static str,
    changelog: &'static str,
}

const GROUPS: &[Group] = &[Group {
    name: "oxide-js",
    dir: "crates/js",
    changelog: "crates/js/CHANGELOG.md",
}];

#[derive(Debug, Clone)]
struct Crate {
    name: String,
    version: String,
    manifest: PathBuf,
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives one level below the workspace root")
        .to_path_buf()
}

fn cargo() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".into())
}

fn group() -> &'static Group {
    &GROUPS[0]
}

/// Publishable crates of `g`, in dependency order (dependencies first).
fn crates(g: &Group) -> Result<Vec<Crate>, String> {
    let out = Command::new(cargo())
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(workspace_root())
        .output()
        .map_err(|e| format!("cannot run cargo metadata: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    let meta: Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("bad cargo metadata: {e}"))?;
    let dir = workspace_root().join(g.dir);
    let mut found: Vec<(Crate, Vec<String>)> = Vec::new();
    for p in meta["packages"].as_array().into_iter().flatten() {
        let manifest = PathBuf::from(p["manifest_path"].as_str().unwrap_or_default());
        if !manifest.starts_with(&dir) {
            continue;
        }
        // `publish = false` appears as an empty registry list.
        if p["publish"].as_array().is_some_and(|r| r.is_empty()) {
            continue;
        }
        let deps = p["dependencies"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| d["kind"].is_null() || d["kind"] == "build")
            .filter_map(|d| d["name"].as_str().map(str::to_owned))
            .collect();
        found.push((
            Crate {
                name: p["name"].as_str().unwrap_or_default().to_owned(),
                version: p["version"].as_str().unwrap_or_default().to_owned(),
                manifest,
            },
            deps,
        ));
    }
    // Topological order over the group's internal dependencies.
    let names: Vec<String> = found.iter().map(|(c, _)| c.name.clone()).collect();
    let mut ordered = Vec::new();
    let mut done: Vec<String> = Vec::new();
    while ordered.len() < found.len() {
        let before = ordered.len();
        for (c, deps) in &found {
            if done.contains(&c.name) {
                continue;
            }
            if deps
                .iter()
                .filter(|d| names.contains(d))
                .all(|d| done.contains(d))
            {
                done.push(c.name.clone());
                ordered.push(c.clone());
            }
        }
        if ordered.len() == before {
            return Err("dependency cycle between publishable crates".into());
        }
    }
    Ok(ordered)
}

fn common_version(list: &[Crate]) -> Result<String, String> {
    let first = list.first().ok_or("no publishable crates found")?;
    if let Some(other) = list.iter().find(|c| c.version != first.version) {
        return Err(format!(
            "versions differ ({} is {}, {} is {}); run `cargo xtask release bump =<version>` to align them",
            first.name, first.version, other.name, other.version
        ));
    }
    Ok(first.version.clone())
}

/// Whether `name@version` is on crates.io (`Some(false)` = not found,
/// `None` = could not tell, e.g. offline).
fn published(name: &str, version: &str) -> Option<bool> {
    let out = Command::new(cargo())
        .args([
            "info",
            "--quiet",
            "--registry",
            "crates-io",
            &format!("{name}@{version}"),
        ])
        .current_dir(std::env::temp_dir())
        .output()
        .ok()?;
    if out.status.success() {
        return Some(true);
    }
    let err = String::from_utf8_lossy(&out.stderr).to_lowercase();
    if err.contains("could not find") || err.contains("not found") || err.contains("no matching") {
        Some(false)
    } else {
        None
    }
}

// ----- versions -----

#[derive(Debug, Clone, PartialEq, Eq)]
struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    /// e.g. `("alpha", 1)`.
    pre: Option<(String, u64)>,
}

impl Version {
    fn parse(s: &str) -> Result<Version, String> {
        let bad = || format!("unsupported version {s:?} (expected X.Y.Z or X.Y.Z-stage.N)");
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (s, None),
        };
        let mut it = core.split('.').map(|p| p.parse::<u64>().map_err(|_| bad()));
        let (major, minor, patch) = (
            it.next().ok_or_else(bad)??,
            it.next().ok_or_else(bad)??,
            it.next().ok_or_else(bad)??,
        );
        if it.next().is_some() {
            return Err(bad());
        }
        let pre = match pre {
            None => None,
            Some(p) => {
                let (stage, n) = p.split_once('.').ok_or_else(bad)?;
                if stage.is_empty() || !stage.chars().all(|c| c.is_ascii_alphabetic()) {
                    return Err(bad());
                }
                Some((stage.to_owned(), n.parse().map_err(|_| bad())?))
            }
        };
        Ok(Version {
            major,
            minor,
            patch,
            pre,
        })
    }

    fn bump(&self, level: &str) -> Result<Version, String> {
        let mut v = self.clone();
        match level {
            "major" => {
                v = Version {
                    major: v.major + 1,
                    minor: 0,
                    patch: 0,
                    pre: None,
                }
            }
            "minor" => {
                v = Version {
                    minor: v.minor + 1,
                    patch: 0,
                    pre: None,
                    ..v
                }
            }
            "patch" => {
                v = Version {
                    patch: v.patch + 1,
                    pre: None,
                    ..v
                }
            }
            "pre" => match &mut v.pre {
                Some((_, n)) => *n += 1,
                None => return Err("not a pre-release; use alpha/beta/rc to start one".into()),
            },
            "alpha" | "beta" | "rc" => {
                if v.pre.as_ref().is_some_and(|(s, _)| s.as_str() >= level) {
                    return Err(format!("already at or past `{level}`; use `pre`"));
                }
                if v.pre.is_none() {
                    // Starting a pre-release of the next patch version.
                    v.patch += 1;
                }
                v.pre = Some((level.to_owned(), 1));
            }
            "release" => {
                if v.pre.is_none() {
                    return Err("already a release version".into());
                }
                v.pre = None;
            }
            exact if exact.starts_with('=') => v = Version::parse(&exact[1..])?,
            other => return Err(format!("unknown bump level {other:?}")),
        }
        Ok(v)
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some((s, n)) = &self.pre {
            write!(f, "-{s}.{n}")?;
        }
        Ok(())
    }
}

/// Rewrites `version = "<old>"` on `[package]` version lines and on
/// dependency lines that point into the group by path.
fn rewrite_versions(
    path: &Path,
    g: &Group,
    old: &str,
    new: &str,
    is_root: bool,
) -> Result<bool, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let old_field = format!("version = \"{old}\"");
    let new_field = format!("version = \"{new}\"");
    let mut changed = false;
    let mut in_package = false;
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') {
            in_package = trimmed.starts_with("[package]");
        }
        let package_version = !is_root && in_package && trimmed.starts_with("version =");
        let group_dep = trimmed.contains("path = ")
            && (if is_root {
                trimmed.contains(&format!("path = \"{}/", g.dir))
            } else {
                // Sibling crates inside the group (`path = "../x"`).
                trimmed.contains("path = \"../")
            });
        if (package_version || group_dep) && line.contains(&old_field) {
            out.push_str(&line.replacen(&old_field, &new_field, 1));
            changed = true;
        } else {
            out.push_str(line);
        }
    }
    if changed {
        std::fs::write(path, out).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(changed)
}

fn ensure_changelog_section(g: &Group, version: &str) -> Result<bool, String> {
    let path = workspace_root().join(g.changelog);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        format!(
            "# Changelog: {}\n\nAll notable changes to the `{}` crates.\n",
            g.name, g.name
        )
    });
    if text.contains(&format!("## [{version}]")) {
        return Ok(false);
    }
    let section = format!("## [{version}] - Unreleased\n\n- \n\n");
    let new = match text.find("\n## [") {
        Some(i) => format!("{}\n{}{}", &text[..i], section, &text[i + 1..]),
        None => format!("{}\n\n{section}", text.trim_end()),
    };
    std::fs::write(&path, new).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(true)
}

// ----- commands -----

fn run_step(desc: &str, cmd: &mut Command) -> Result<(), String> {
    eprintln!("release: {desc}");
    let status = cmd
        .current_dir(workspace_root())
        .status()
        .map_err(|e| format!("cannot run {desc}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("step failed: {desc}"))
    }
}

fn package_args(list: &[Crate]) -> Vec<String> {
    list.iter()
        .flat_map(|c| ["-p".to_owned(), c.name.clone()])
        .collect()
}

fn plan() -> Result<(), String> {
    let g = group();
    let list = crates(g)?;
    println!("group `{}` ({}), publish order:", g.name, g.dir);
    for c in &list {
        let state = match published(&c.name, &c.version) {
            Some(true) => "published",
            Some(false) => "not published",
            None => "unknown (offline?)",
        };
        println!("  {:<20} {:<16} {state}", c.name, c.version);
    }
    match common_version(&list) {
        Ok(v) => println!("group version: {v}"),
        Err(e) => println!("warning: {e}"),
    }
    Ok(())
}

fn bump(level: &str) -> Result<(), String> {
    let g = group();
    let list = crates(g)?;
    let old = common_version(&list).or_else(|e| {
        if level.starts_with('=') {
            Ok(list[0].version.clone())
        } else {
            Err(e)
        }
    })?;
    let new = Version::parse(&old)?.bump(level)?.to_string();
    let root = workspace_root();
    let mut touched = Vec::new();
    for c in &list {
        let from = if level.starts_with('=') {
            c.version.clone()
        } else {
            old.clone()
        };
        if rewrite_versions(&c.manifest, g, &from, &new, false)? {
            touched.push(c.manifest.clone());
        }
    }
    // Unpublished crates of the group (e.g. placeholders) still depend on
    // siblings by path + version; keep them consistent too.
    for entry in std::fs::read_dir(root.join(g.dir)).map_err(|e| e.to_string())? {
        let manifest = entry.map_err(|e| e.to_string())?.path().join("Cargo.toml");
        if manifest.exists()
            && !list.iter().any(|c| c.manifest == manifest)
            && rewrite_versions(&manifest, g, &old, &new, false)?
        {
            touched.push(manifest);
        }
    }
    if rewrite_versions(&root.join("Cargo.toml"), g, &old, &new, true)? {
        touched.push(root.join("Cargo.toml"));
    }
    run_step(
        "refresh Cargo.lock",
        Command::new(cargo()).args(["update", "--workspace", "--offline"]),
    )
    .or_else(|_| {
        run_step(
            "refresh Cargo.lock",
            Command::new(cargo()).args(["update", "--workspace"]),
        )
    })?;
    let added = ensure_changelog_section(g, &new)?;
    println!("{}: {old} -> {new}", g.name);
    for t in touched {
        println!(
            "  updated {}",
            t.strip_prefix(&root).unwrap_or(&t).display()
        );
    }
    if added {
        println!(
            "  added a `## [{new}]` section to {} — fill it in before publishing",
            g.changelog
        );
    }
    Ok(())
}

fn check(allow_dirty: bool) -> Result<(String, Vec<Crate>), String> {
    let g = group();
    let list = crates(g)?;
    let version = common_version(&list)?;
    Version::parse(&version)?;

    // Git: a release is built from committed sources.
    let status = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(workspace_root())
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if !status.status.success() {
        return Err("not a git repository (or git failed)".into());
    }
    let dirty = !status.stdout.is_empty();
    if dirty && !allow_dirty {
        return Err("the working tree has uncommitted changes; commit first (or pass --allow-dirty for a dry run)".into());
    }
    let head = Command::new("git")
        .args(["rev-parse", "--verify", "HEAD"])
        .current_dir(workspace_root())
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if !head.status.success() && !allow_dirty {
        return Err("the repository has no commits yet; commit first".into());
    }

    // Changelog entry for this version.
    let changelog = std::fs::read_to_string(workspace_root().join(g.changelog))
        .map_err(|_| format!("{} is missing", g.changelog))?;
    let heading = changelog
        .lines()
        .find(|l| l.starts_with(&format!("## [{version}]")))
        .ok_or_else(|| format!("{} has no `## [{version}]` section", g.changelog))?;
    if heading.contains("Unreleased") {
        eprintln!(
            "release: warning: changelog section for {version} is still marked Unreleased (set the date when publishing)"
        );
    }

    // Policy and quality gates.
    // In-process: re-running xtask via `cargo run` would try to rebuild the
    // executable that is currently running (fails on Windows).
    eprintln!("release: dependency rule (D-17)");
    let (_, violations) = crate::deps::check()?;
    if let Some((krate, path)) = violations.first() {
        return Err(format!(
            "D-17 violated: {krate} depends on a rustomium-* crate via {}",
            path.join(" -> ")
        ));
    }
    let pkgs = package_args(&list);
    run_step(
        "tests",
        Command::new(cargo())
            .arg("test")
            .args(&pkgs)
            .arg("--all-features"),
    )?;
    run_step(
        "docs",
        Command::new(cargo())
            .arg("doc")
            .args(&pkgs)
            .args(["--no-deps", "--all-features"])
            .env("RUSTDOCFLAGS", "-D warnings"),
    )?;
    let mut dry = Command::new(cargo());
    dry.args(["publish", "--dry-run"]).args(&pkgs);
    if dirty {
        dry.arg("--allow-dirty");
    }
    run_step("package + build as published (dry run)", &mut dry)?;
    Ok((version, list))
}

fn publish(execute: bool, allow_dirty: bool, tag: bool, skip_checks: bool) -> Result<(), String> {
    if execute && allow_dirty {
        return Err("--allow-dirty is only for dry runs; commit before publishing".into());
    }
    let g = group();
    let (version, list) = if skip_checks {
        let list = crates(g)?;
        (common_version(&list)?, list)
    } else {
        check(allow_dirty)?
    };
    // Only crates whose current version is not on crates.io yet: this makes
    // the first publish and every update the same command, and lets a
    // partially failed run be resumed.
    let mut todo = Vec::new();
    for c in &list {
        match published(&c.name, &c.version) {
            Some(true) => eprintln!(
                "release: {}@{} already published, skipping",
                c.name, c.version
            ),
            Some(false) => todo.push(c.clone()),
            None if execute => {
                return Err(format!(
                    "cannot tell whether {}@{} is published (offline?)",
                    c.name, c.version
                ));
            }
            None => todo.push(c.clone()),
        }
    }
    if todo.is_empty() {
        println!("{} {version}: everything is already published", g.name);
        return Ok(());
    }
    let names: Vec<&str> = todo.iter().map(|c| c.name.as_str()).collect();
    if !execute {
        println!(
            "dry run OK. `cargo xtask release publish --execute` would upload, in order: {}",
            names.join(", ")
        );
        return Ok(());
    }
    run_step(
        &format!("publish {}", names.join(", ")),
        Command::new(cargo())
            .arg("publish")
            .args(package_args(&todo)),
    )?;
    let tag_name = format!("{}-v{version}", g.name);
    if tag {
        run_step(
            &format!("git tag {tag_name}"),
            Command::new("git").args([
                "tag",
                "-a",
                &tag_name,
                "-m",
                &format!("{} {version}", g.name),
            ]),
        )?;
        println!("tagged {tag_name}; push it with: git push origin {tag_name}");
    } else {
        println!(
            "published. Suggested: git tag -a {tag_name} -m \"{} {version}\" && git push origin {tag_name}",
            g.name
        );
    }
    Ok(())
}

const HELP: &str = "\
usage: cargo xtask release <command>

commands:
  plan                       list crates (publish order), versions, crates.io status
  bump <level>               major | minor | patch | pre | alpha | beta | rc | release | =X.Y.Z[-stage.N]
  check [--allow-dirty]      preflight: git clean, changelog, D-17 rule, tests, docs, publish dry run
  publish [--execute] [--allow-dirty] [--tag] [--skip-checks]
                             dry run by default; --execute uploads unpublished versions in order
";

pub(crate) fn run(args: &[String]) -> ExitCode {
    let flag = |f: &str| args.iter().any(|a| a == f);
    let result = match args.first().map(String::as_str) {
        Some("plan") => plan(),
        Some("bump") => match args.get(1) {
            Some(level) => bump(level),
            None => Err("bump needs a level".into()),
        },
        Some("check") => check(flag("--allow-dirty"))
            .map(|(v, _)| println!("preflight OK for {} {v}", group().name)),
        Some("publish") => publish(
            flag("--execute"),
            flag("--allow-dirty"),
            flag("--tag"),
            flag("--skip-checks"),
        ),
        _ => {
            eprint!("{HELP}");
            return ExitCode::FAILURE;
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("release: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bumped(v: &str, level: &str) -> String {
        Version::parse(v).unwrap().bump(level).unwrap().to_string()
    }

    #[test]
    fn version_bumps() {
        assert_eq!(bumped("0.1.0-alpha.1", "pre"), "0.1.0-alpha.2");
        assert_eq!(bumped("0.1.0-alpha.3", "beta"), "0.1.0-beta.1");
        assert_eq!(bumped("0.1.0-rc.2", "release"), "0.1.0");
        assert_eq!(bumped("0.1.0", "patch"), "0.1.1");
        assert_eq!(bumped("0.1.4", "minor"), "0.2.0");
        assert_eq!(bumped("0.9.1-alpha.1", "major"), "1.0.0");
        assert_eq!(bumped("0.1.0", "alpha"), "0.1.1-alpha.1");
        assert_eq!(bumped("0.1.0", "=0.3.0-beta.2"), "0.3.0-beta.2");
        assert!(Version::parse("0.1.0").unwrap().bump("pre").is_err());
        assert!(
            Version::parse("0.1.0-beta.1")
                .unwrap()
                .bump("alpha")
                .is_err()
        );
        assert!(Version::parse("1.2").is_err());
    }

    #[test]
    fn rewrites_only_group_versions() {
        let dir = std::env::temp_dir().join(format!("xtask-release-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("Cargo.toml");
        std::fs::write(
            &root,
            "[workspace.package]\nversion = \"0.0.0\"\n[workspace.dependencies]\n\
             oxide-js = { path = \"crates/js/oxide-js\", version = \"0.1.0-alpha.1\" }\n\
             other = { path = \"crates/other\", version = \"0.1.0-alpha.1\" }\n",
        )
        .unwrap();
        assert!(rewrite_versions(&root, group(), "0.1.0-alpha.1", "0.1.0-alpha.2", true).unwrap());
        let text = std::fs::read_to_string(&root).unwrap();
        assert!(text.contains("crates/js/oxide-js\", version = \"0.1.0-alpha.2\""));
        assert!(text.contains("crates/other\", version = \"0.1.0-alpha.1\""));
        assert!(text.contains("version = \"0.0.0\""));
        let member = dir.join("member.toml");
        std::fs::write(
            &member,
            "[package]\nname = \"x\"\nversion = \"0.1.0-alpha.1\"\n[dependencies]\n\
             oxide-js = { path = \"../oxide-js\", version = \"0.1.0-alpha.1\" }\n",
        )
        .unwrap();
        assert!(
            rewrite_versions(&member, group(), "0.1.0-alpha.1", "0.1.0-alpha.2", false).unwrap()
        );
        assert!(
            !std::fs::read_to_string(&member)
                .unwrap()
                .contains("alpha.1")
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
