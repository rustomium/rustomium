//! `cargo xtask notices [--target <triple>] [--out <file>]`: writes the
//! `THIRD-PARTY-NOTICES.txt` that the packaging scripts (`packaging/`) ship
//! next to the `rustomium` binary.
//!
//! It lists the data files embedded in the binary with their licences, and
//! every external crate linked into `rustomium` for `<triple>` (from
//! `cargo metadata --filter-platform`, following normal dependencies only:
//! build scripts, dev-dependencies and procedural macros do not end up in
//! the binary), followed by the licence files those crates publish. Identical
//! texts are printed once with the list of crates they belong to.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use serde_json::Value;

const USAGE: &str = "usage: cargo xtask notices [--target <triple>] [--out <file>]";

pub(crate) fn run(args: &[String]) -> ExitCode {
    let mut target = None;
    let mut out = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--target" => target = it.next().cloned(),
            "--out" => out = it.next().map(PathBuf::from),
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::FAILURE;
            }
        }
    }
    let root = crate::suites::workspace_root();
    let target = match target.map_or_else(host_triple, Ok) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("xtask: notices: {e}");
            return ExitCode::FAILURE;
        }
    };
    let out = out.unwrap_or_else(|| root.join("target/package/THIRD-PARTY-NOTICES.txt"));
    match generate(&root, &target) {
        Ok(text) => {
            if let Some(dir) = out.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if let Err(e) = std::fs::write(&out, text) {
                eprintln!("xtask: notices: cannot write {}: {e}", out.display());
                return ExitCode::FAILURE;
            }
            eprintln!("xtask: wrote {} ({target})", out.display());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("xtask: notices: {e}");
            ExitCode::FAILURE
        }
    }
}

fn host_triple() -> Result<String, String> {
    let out = Command::new("rustc")
        .arg("-vV")
        .output()
        .map_err(|e| format!("cannot run rustc: {e}"))?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("host: ").map(str::to_owned))
        .ok_or_else(|| "no host triple in `rustc -vV`".into())
}

/// A crate in the dependency graph.
struct Package {
    name: String,
    version: String,
    license: String,
    repository: String,
    dir: PathBuf,
    workspace: bool,
}

fn generate(root: &Path, target: &str) -> Result<String, String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let out = Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--locked"])
        .args(["--filter-platform", target])
        .current_dir(root)
        .output()
        .map_err(|e| format!("cannot run cargo metadata: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let meta: Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("cargo metadata JSON: {e}"))?;
    let str_of = |v: &Value| v.as_str().unwrap_or_default().to_owned();

    let mut packages = HashMap::new();
    let mut proc_macros = BTreeSet::new();
    let mut root_id = None;
    for p in meta["packages"].as_array().ok_or("no packages")? {
        let id = str_of(&p["id"]);
        let name = str_of(&p["name"]);
        let workspace = p["source"].is_null();
        if workspace && name == "rustomium" {
            root_id = Some(id.clone());
        }
        let is_proc_macro = p["targets"].as_array().is_some_and(|ts| {
            ts.iter().any(|t| {
                t["kind"]
                    .as_array()
                    .is_some_and(|k| k.iter().any(|k| k == "proc-macro"))
            })
        });
        if is_proc_macro {
            proc_macros.insert(id.clone());
        }
        let manifest = PathBuf::from(str_of(&p["manifest_path"]));
        let license = match p["license"].as_str() {
            Some(l) => l.to_owned(),
            None if p["license_file"].is_string() => {
                format!("see {}", str_of(&p["license_file"]))
            }
            None => "unspecified".to_owned(),
        };
        packages.insert(
            id,
            Package {
                name,
                version: str_of(&p["version"]),
                license,
                repository: str_of(&p["repository"]),
                dir: manifest.parent().map(Path::to_path_buf).unwrap_or_default(),
                workspace,
            },
        );
    }
    let root_id = root_id.ok_or("package `rustomium` not found")?;

    // Normal-dependency edges of the resolved graph for this platform.
    let mut edges: HashMap<String, Vec<String>> = HashMap::new();
    for node in meta["resolve"]["nodes"]
        .as_array()
        .ok_or("no resolve graph")?
    {
        let deps = node["deps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| {
                d["dep_kinds"]
                    .as_array()
                    .is_some_and(|ks| ks.iter().any(|k| k["kind"].is_null()))
            })
            .map(|d| str_of(&d["pkg"]))
            .collect();
        edges.insert(str_of(&node["id"]), deps);
    }
    let mut seen = BTreeSet::new();
    let mut stack = vec![root_id.clone()];
    while let Some(id) = stack.pop() {
        if proc_macros.contains(&id) || !seen.insert(id.clone()) {
            continue;
        }
        stack.extend(edges.get(&id).into_iter().flatten().cloned());
    }
    let mut linked: Vec<&Package> = seen.iter().filter_map(|id| packages.get(id)).collect();
    linked.sort_by(|a, b| (&a.name, &a.version).cmp(&(&b.name, &b.version)));
    let version = packages
        .get(&root_id)
        .map_or("?", |p| p.version.as_str())
        .to_owned();
    let (own, external): (Vec<&Package>, Vec<&Package>) =
        linked.into_iter().partition(|p| p.workspace);

    let mut s = String::new();
    let title = format!("rustOmium {version} - third-party notices ({target})");
    let _ = writeln!(s, "{title}\n{}\n", "=".repeat(title.len()));
    s.push_str(INTRO);
    s.push_str(&bundled_data(root)?);

    let _ = writeln!(
        s,
        "\n2. Rust crates linked into the binary\n{}\n",
        "-".repeat(37)
    );
    let _ = writeln!(
        s,
        "rustOmium's own crates (MIT OR Apache-2.0, see LICENSE-MIT and LICENSE-APACHE):"
    );
    let names: Vec<&str> = own.iter().map(|p| p.name.as_str()).collect();
    for line in wrap(&names.join(", "), 90) {
        let _ = writeln!(s, "  {line}");
    }
    let _ = writeln!(
        s,
        "\n{} external crates (name, version, licence, repository):\n",
        external.len()
    );
    let w = external
        .iter()
        .map(|p| p.name.len() + p.version.len() + 1)
        .max()
        .unwrap_or(0);
    for p in &external {
        let id = format!("{} {}", p.name, p.version);
        let _ = writeln!(s, "  {id:<w$}  {}  {}", p.license, p.repository);
    }

    // Licence texts, deduplicated.
    let mut texts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut missing = Vec::new();
    for p in &external {
        let files = licence_files(&p.dir);
        if files.is_empty() {
            missing.push(p);
        }
        for (file, text) in files {
            texts
                .entry(text)
                .or_default()
                .push(format!("{} {} ({file})", p.name, p.version));
        }
    }
    let _ = writeln!(
        s,
        "\n\n3. Licence texts of the external crates\n{}\n",
        "-".repeat(39)
    );
    s.push_str(
        "Each text below is reproduced from the files published with the crates listed above it.\n",
    );
    if !missing.is_empty() {
        s.push_str(
            "\nThese crates publish no licence file; the standard text of their declared SPDX\n\
             licence applies (https://spdx.org/licenses/; the Apache-2.0 text is also in\n\
             LICENSE-APACHE), with the crate authors as copyright holders:\n",
        );
        for p in &missing {
            let _ = writeln!(s, "  {} {}: {}", p.name, p.version, p.license);
        }
    }
    // Most widely shared texts first.
    let mut texts: Vec<(String, Vec<String>)> = texts.into_iter().collect();
    texts.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.1.cmp(&b.1)));
    for (text, crates) in texts {
        let _ = writeln!(s, "\n{}\n", "~".repeat(78));
        let _ = writeln!(s, "Used by:");
        for c in crates {
            let _ = writeln!(s, "  {c}");
        }
        let _ = writeln!(s, "\n{text}");
    }
    Ok(s)
}

/// Licence-like files at the top of a crate directory (and in `LICENSES/`),
/// as `(file name, normalized text)`.
fn licence_files(dir: &Path) -> Vec<(String, String)> {
    let is_licence = |name: &str| {
        let n = name.to_ascii_uppercase();
        [
            "LICENSE",
            "LICENCE",
            "COPYING",
            "COPYRIGHT",
            "NOTICE",
            "UNLICENSE",
        ]
        .iter()
        .any(|p| n.starts_with(p))
    };
    let mut out = Vec::new();
    let mut add_dir = |dir: &Path, prefix: &str| {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if !path.is_file() || (prefix.is_empty() && !is_licence(name)) {
                continue;
            }
            if let Ok(bytes) = std::fs::read(&path) {
                let text = String::from_utf8_lossy(&bytes)
                    .replace("\r\n", "\n")
                    .trim()
                    .to_owned();
                if !text.is_empty() {
                    out.push((format!("{prefix}{name}"), text));
                }
            }
        }
    };
    add_dir(dir, "");
    add_dir(&dir.join("LICENSES"), "LICENSES/");
    out
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    for word in text.split(' ') {
        let line = lines.last_mut().expect("non-empty");
        if !line.is_empty() && line.len() + 1 + word.len() > width {
            lines.push(word.to_owned());
        } else {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
    }
    lines
}

const INTRO: &str = "\
rustOmium is free software licensed under the MIT License or the Apache License 2.0,
at your option (see LICENSE-MIT and LICENSE-APACHE). The rustomium executable also
contains the third-party data and software listed below, each under its own licence.

Contents:
  1. Data embedded in the executable
  2. Rust crates linked into the binary
  3. Licence texts of the external crates

";

/// Section 1: data files embedded with `include_bytes!`/`include_str!` or
/// generated from bundled sources.
fn bundled_data(root: &Path) -> Result<String, String> {
    let read = |rel: &str| {
        std::fs::read_to_string(root.join(rel))
            .map(|t| t.replace("\r\n", "\n").trim().to_owned())
            .map_err(|e| format!("cannot read {rel}: {e}"))
    };
    let psl = read("crates/url/data/public_suffix_list.dat")?;
    let psl_version = psl
        .lines()
        .filter(|l| l.starts_with("// VERSION:") || l.starts_with("// COMMIT:"))
        .map(|l| l.trim_start_matches("// "))
        .collect::<Vec<_>>()
        .join(", ");
    let ofl = read("resources/fonts/inter/OFL.txt")?;
    let opus = read("crates/engine/media-native/libopus/COPYING")?;
    let vpx = read("crates/engine/media-native/libvpx/LICENSE")?;
    let vpx_patents = read("crates/engine/media-native/libvpx/PATENTS")?;
    let mut s = format!("1. Data embedded in the executable\n{}\n", "-".repeat(34));
    let _ = write!(
        s,
        "
1.1 Inter typeface (InterVariable.ttf), the user-interface and fallback font
    Copyright (c) 2016 The Inter Project Authors (https://github.com/rsms/inter)
    Licensed under the SIL Open Font License, Version 1.1 (full text below).

1.2 Public Suffix List (public_suffix_list.dat)
    https://publicsuffix.org/ - {psl_version}
    This Source Code Form is subject to the terms of the Mozilla Public License,
    v. 2.0. If a copy of the MPL was not distributed with this file, You can obtain
    one at https://mozilla.org/MPL/2.0/. The list is embedded unmodified; its source
    form is available from https://publicsuffix.org/list/public_suffix_list.dat and
    in the rustOmium source tree at crates/url/data/public_suffix_list.dat.

1.3 User-agent stylesheet (ua.css, quirks.css)
    Derived from the \"Rendering\" section of the HTML Living Standard,
    https://html.spec.whatwg.org/multipage/rendering.html
    Copyright (c) WHATWG (Apple, Google, Mozilla, Microsoft). Licensed under a
    Creative Commons Attribution 4.0 International License
    (https://creativecommons.org/licenses/by/4.0/). Changes: the CSS blocks of the
    Rendering section were concatenated into single sheets (quirks-mode blocks in
    quirks.css), @namespace lines merged and comments added.

1.4 Web IDL definitions (used to generate the DOM bindings)
    DOM, HTML, Console and Web IDL Standards: Copyright (c) WHATWG (Apple, Google,
    Mozilla, Microsoft), licensed under CC BY 4.0
    (https://creativecommons.org/licenses/by/4.0/).
    UI Events, Pointer Events, Selection API, High Resolution Time: Copyright (c)
    W3C, licensed under the W3C Software and Document License
    (https://www.w3.org/copyright/software-license-2023/).
    Unmodified IDL fragments as extracted by webref (https://github.com/w3c/webref).

1.5 Unicode data (ICU4X compiled data, Unicode character database tables)
    Copyright (c) 1991-2026 Unicode, Inc. Licensed under the Unicode License v3
    (Unicode-3.0, https://www.unicode.org/license.txt); the full text is
    reproduced in section 3 with the icu_* crates that embed the data.

1.6 Mozilla root certificates (webpki-root-certs, Linux fallback trust store)
    Licensed under the Community Data License Agreement - Permissive 2.0
    (CDLA-Permissive-2.0); see section 3 where applicable.

1.7 libopus 1.5.2 (the Opus audio decoder and encoder, compiled into the
    executable)
    https://opus-codec.org/ - unmodified decoder and encoder sources, in the
    rustOmium source tree at crates/engine/media-native/libopus/. BSD 3-Clause
    License with the royalty-free patent licences it lists (full text below).

1.8 libvpx 1.17.0 (the VP8 and VP9 video decoders and real-time encoders,
    compiled into the executable)
    https://chromium.googlesource.com/webm/libvpx - unmodified sources, in the
    rustOmium source tree at crates/engine/media-native/libvpx/. BSD 3-Clause
    License with the WebM project's patent grant (full texts below); the x86
    assembly macros (third_party/x86inc) are ISC-licensed (see
    libvpx/third_party/x86inc/LICENSE in the source tree).

1.9 HTML Editing APIs reference implementation (editing_spec.js, the
    execCommand engine)
    By Aryeh Gregor, from web-platform-tests (editing/include/implementation.js,
    https://github.com/web-platform-tests/wpt), adapted (see the file header in
    crates/engine/bindings/src/editing_spec.js). web-platform-tests is licensed
    under the 3-Clause BSD License: Copyright (c) web-platform-tests
    contributors. Redistribution and use in source and binary forms, with or
    without modification, are permitted provided that the following conditions
    are met: 1. Redistributions of source code must retain the above copyright
    notice, this list of conditions and the following disclaimer.
    2. Redistributions in binary form must reproduce the above copyright notice,
    this list of conditions and the following disclaimer in the documentation
    and/or other materials provided with the distribution. 3. Neither the name
    of the copyright holder nor the names of its contributors may be used to
    endorse or promote products derived from this software without specific
    prior written permission. THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT
    HOLDERS AND CONTRIBUTORS \"AS IS\" AND ANY EXPRESS OR IMPLIED WARRANTIES,
    INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND
    FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE
    COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT,
    INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
    LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA,
    OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF
    LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING
    NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE,
    EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

1.10 Foxit standard PDF fonts (FoxitSans, FoxitSerif, FoxitFixed with their
    bold and italic styles, FoxitSymbol, FoxitDingbats; the PDF viewer's
    substitutes for the 14 standard PDF fonts, embedded by the hayro-font crate)
    From PDFium (https://pdfium.googlesource.com/pdfium/), unmodified.
    Copyright 2014 PDFium Authors. All rights reserved. BSD 3-Clause License:
    Redistribution and use in source and binary forms, with or without
    modification, are permitted provided that the following conditions are met:
    Redistributions of source code must retain the above copyright notice, this
    list of conditions and the following disclaimer. Redistributions in binary
    form must reproduce the above copyright notice, this list of conditions and
    the following disclaimer in the documentation and/or other materials
    provided with the distribution. Neither the name of Google Inc. nor the names of
    its contributors may be used to endorse or promote products derived from
    this software without specific prior written permission. THIS SOFTWARE IS
    PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS \"AS IS\" AND ANY EXPRESS
    OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES
    OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN
    NO EVENT SHALL THE COPYRIGHT OWNER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT,
    INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES
    (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES;
    LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND
    ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
    (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF
    THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

1.11 Adobe CMap resources (character maps of CJK PDF fonts, embedded
    brotli-compressed by the hayro-cmap crate)
    From https://github.com/adobe-type-tools/cmap-resources (repackaged, see
    https://github.com/LaurenzV/cmap-resources/tree/hayro).
    Copyright 1990-2023 Adobe. All rights reserved. BSD 3-Clause License:
    Redistribution and use in source and binary forms, with or without
    modification, are permitted provided that the following conditions are met:
    Redistributions of source code must retain the above copyright notice, this
    list of conditions and the following disclaimer. Redistributions in binary
    form must reproduce the above copyright notice, this list of conditions and
    the following disclaimer in the documentation and/or other materials
    provided with the distribution. Neither the name of Adobe nor the names of
    its contributors may be used to endorse or promote products derived from
    this software without specific prior written permission. THIS SOFTWARE IS
    PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS \"AS IS\" AND ANY EXPRESS
    OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES
    OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN
    NO EVENT SHALL THE COPYRIGHT OWNER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT,
    INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES
    (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES;
    LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND
    ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
    (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF
    THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

SIL Open Font License 1.1 (Inter):

{ofl}

libopus licence (COPYING):

{opus}

libvpx licence (LICENSE):

{vpx}

libvpx patent grant (PATENTS):

{vpx_patents}
"
    );
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_words() {
        assert_eq!(wrap("aa bb cc", 5), vec!["aa bb", "cc"]);
        assert_eq!(wrap("", 5), vec![""]);
    }
}
