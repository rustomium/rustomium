//! Dependency rule of decision D-17: the JavaScript engine crates
//! (`crates/js/**`) must not depend, directly or transitively, on any
//! browser crate (`rustomium-*`), so that they stay usable as standalone
//! libraries. `cargo xtask check-deps` checks it; the unit test below makes
//! `cargo test --workspace` (and so CI) enforce it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// A violation: `(js crate, path of package names to the browser crate)`.
type Violation = (String, Vec<String>);

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

/// Runs `cargo metadata` and returns the violations of the rule.
pub(crate) fn check() -> Result<(Vec<String>, Vec<Violation>), String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let root = workspace_root();
    let out = Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--manifest-path"])
        .arg(root.join("Cargo.toml"))
        .output()
        .map_err(|e| format!("cannot run cargo metadata: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let meta: serde_json::Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("bad cargo metadata: {e}"))?;
    let js_dir = root.join("crates").join("js");

    let mut names: HashMap<&str, &str> = HashMap::new();
    let mut js_ids = Vec::new();
    for p in meta["packages"].as_array().into_iter().flatten() {
        let (Some(id), Some(name)) = (p["id"].as_str(), p["name"].as_str()) else {
            continue;
        };
        names.insert(id, name);
        if p["manifest_path"]
            .as_str()
            .is_some_and(|m| Path::new(m).starts_with(&js_dir))
        {
            js_ids.push(id);
        }
    }
    let mut edges: HashMap<&str, Vec<&str>> = HashMap::new();
    for n in meta["resolve"]["nodes"].as_array().into_iter().flatten() {
        let Some(id) = n["id"].as_str() else { continue };
        let deps = n["deps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d["pkg"].as_str())
            .collect();
        edges.insert(id, deps);
    }

    let mut checked = Vec::new();
    let mut violations = Vec::new();
    for &start in &js_ids {
        let start_name = names.get(start).copied().unwrap_or(start);
        checked.push(start_name.to_owned());
        // Breadth-first search with parent links for a readable path.
        let mut parent: HashMap<&str, &str> = HashMap::new();
        let mut seen: HashSet<&str> = HashSet::from([start]);
        let mut queue = VecDeque::from([start]);
        while let Some(id) = queue.pop_front() {
            for &dep in edges.get(id).into_iter().flatten() {
                if !seen.insert(dep) {
                    continue;
                }
                parent.insert(dep, id);
                let name = names.get(dep).copied().unwrap_or(dep);
                if name.starts_with("rustomium") {
                    let mut path = vec![name.to_owned()];
                    let mut cur = id;
                    while cur != start {
                        path.push(names.get(cur).copied().unwrap_or(cur).to_owned());
                        cur = parent.get(cur).copied().unwrap_or(start);
                    }
                    path.push(start_name.to_owned());
                    path.reverse();
                    violations.push((start_name.to_owned(), path));
                    continue;
                }
                queue.push_back(dep);
            }
        }
    }
    checked.sort();
    Ok((checked, violations))
}

/// `cargo xtask check-deps`.
pub(crate) fn run() -> ExitCode {
    match check() {
        Ok((checked, violations)) if violations.is_empty() => {
            eprintln!(
                "xtask: D-17 dependency rule holds for {} JS crates ({})",
                checked.len(),
                checked.join(", ")
            );
            ExitCode::SUCCESS
        }
        Ok((_, violations)) => {
            for (krate, path) in violations {
                eprintln!(
                    "xtask: {krate} depends on a browser crate: {}",
                    path.join(" -> ")
                );
            }
            eprintln!("xtask: JS crates must not depend on rustomium-* crates (decision D-17)");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn js_crates_do_not_depend_on_browser_crates() {
        let (checked, violations) = super::check().expect("cargo metadata");
        assert!(
            checked.iter().any(|c| c == "oxide-js"),
            "no JS crates found: {checked:?}"
        );
        assert!(
            violations.is_empty(),
            "JS crates must not depend on rustomium-* crates (D-17): {violations:?}"
        );
    }
}
