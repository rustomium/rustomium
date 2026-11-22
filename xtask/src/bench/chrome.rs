//! Finding and driving Chrome (or another Chromium browser) through the
//! DevTools Protocol.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use rustomium_gfx::RgbaImage;
use serde_json::{Value, json};

use super::cdp::{Cdp, base64_decode};
use super::proc;

/// A Chromium-based browser found on this machine.
#[derive(Debug, Clone)]
pub(crate) struct ChromeInfo {
    pub(crate) path: PathBuf,
    /// "Google Chrome", "Microsoft Edge", ...
    pub(crate) name: String,
    pub(crate) version: String,
}

/// Finds Chrome: `--chrome <path>`, `$CHROME`, then the standard install
/// locations (stable, Beta, Dev, Canary; then Edge as a Chromium fallback),
/// then the Windows `App Paths` registry key.
pub(crate) fn find(explicit: Option<&str>) -> Result<ChromeInfo, String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = explicit {
        candidates.push(PathBuf::from(p));
    } else if let Some(p) = std::env::var_os("CHROME").filter(|p| !p.is_empty()) {
        candidates.push(PathBuf::from(p));
    } else {
        candidates.extend(standard_paths());
        candidates.extend(registry_path());
    }
    for path in candidates {
        if path.is_file() {
            let version = version_of(&path).unwrap_or_else(|| "unknown".into());
            return Ok(ChromeInfo {
                name: product_name(&path),
                path,
                version,
            });
        }
    }
    Err(match explicit {
        Some(p) => format!("no browser at {p}"),
        None => {
            "no Chrome, Chromium or Edge installation found (use --chrome <path> or CHROME=...)"
                .into()
        }
    })
}

fn standard_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if cfg!(windows) {
        let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
        let roots = [
            env("ProgramFiles"),
            env("ProgramFiles(x86)"),
            env("LOCALAPPDATA"),
        ];
        for sub in [
            "Google/Chrome/Application/chrome.exe",
            "Google/Chrome Beta/Application/chrome.exe",
            "Google/Chrome Dev/Application/chrome.exe",
            "Google/Chrome SxS/Application/chrome.exe",
            "Chromium/Application/chrome.exe",
        ] {
            out.extend(roots.iter().flatten().map(|r| r.join(sub)));
        }
        for sub in [
            "Microsoft/Edge/Application/msedge.exe",
            "Microsoft/Edge Beta/Application/msedge.exe",
        ] {
            out.extend(roots.iter().flatten().map(|r| r.join(sub)));
        }
    } else if cfg!(target_os = "macos") {
        for app in [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Google Chrome Beta.app/Contents/MacOS/Google Chrome Beta",
            "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        ] {
            out.push(PathBuf::from(app));
        }
    } else {
        for bin in [
            "/usr/bin/google-chrome",
            "/usr/bin/google-chrome-stable",
            "/usr/bin/google-chrome-beta",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/snap/bin/chromium",
            "/usr/bin/microsoft-edge",
        ] {
            out.push(PathBuf::from(bin));
        }
    }
    out
}

fn registry_path() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    for hive in ["HKLM", "HKCU"] {
        let key = format!(r"{hive}\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\chrome.exe");
        let out = Command::new("reg")
            .args(["query", &key, "/ve"])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        if let Some(path) = text
            .lines()
            .find_map(|l| l.split_once("REG_SZ").map(|(_, v)| v.trim().to_owned()))
        {
            return Some(PathBuf::from(path));
        }
    }
    None
}

fn product_name(path: &Path) -> String {
    let p = path.to_string_lossy().to_ascii_lowercase();
    let name = if p.contains("edge") {
        "Microsoft Edge"
    } else if p.contains("chromium") {
        "Chromium"
    } else if p.contains("sxs") || p.contains("canary") {
        "Google Chrome Canary"
    } else if p.contains("beta") {
        "Google Chrome Beta"
    } else if p.contains("dev") {
        "Google Chrome Dev"
    } else {
        "Google Chrome"
    };
    name.into()
}

/// The browser's version: the executable's file version on Windows,
/// `--version` elsewhere.
fn version_of(path: &Path) -> Option<String> {
    if cfg!(windows) {
        let script = format!(
            "(Get-Item -LiteralPath '{}').VersionInfo.ProductVersion",
            path.display().to_string().replace('\'', "''")
        );
        let out = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdin(Stdio::null())
            .output()
            .ok()?;
        let v = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (!v.is_empty()).then_some(v)
    } else {
        let out = Command::new(path).arg("--version").output().ok()?;
        let v = String::from_utf8_lossy(&out.stdout);
        v.split_whitespace()
            .find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit()))
            .map(str::to_owned)
    }
}

/// How to launch the browser.
#[derive(Debug, Clone)]
pub(crate) struct Launch {
    pub(crate) headless: bool,
    pub(crate) profile: PathBuf,
    /// Opened at startup (default `about:blank`).
    pub(crate) url: Option<String>,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// Flags shared by every launch: deterministic, quiet, offline except for
/// the loopback benchmark server.
pub(crate) fn common_flags(width: u32, height: u32) -> Vec<String> {
    [
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-extensions",
        "--disable-component-extensions-with-background-pages",
        "--disable-background-networking",
        "--disable-component-update",
        "--disable-sync",
        "--disable-default-apps",
        "--disable-breakpad",
        "--disable-crash-reporter",
        "--metrics-recording-only",
        "--disable-features=Translate,OptimizationHints,MediaRouter,InterestFeedContentSuggestions",
        "--disable-background-timer-throttling",
        "--disable-renderer-backgrounding",
        "--disable-backgrounding-occluded-windows",
        "--hide-scrollbars",
        "--force-device-scale-factor=1",
        "--force-color-profile=srgb",
        // Only the loopback server is reachable: no network variance.
        "--host-resolver-rules=MAP * ~NOTFOUND , EXCLUDE 127.0.0.1",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .chain([format!("--window-size={width},{height}")])
    .collect()
}

/// A running browser with a CDP connection.
#[derive(Debug)]
pub(crate) struct Browser {
    pub(crate) child: Child,
    pub(crate) cdp: Cdp,
    pub(crate) spawned_at: SystemTime,
    pub(crate) spawned: Instant,
}

impl Browser {
    /// Starts the browser and connects to its DevTools endpoint.
    pub(crate) fn launch(info: &ChromeInfo, l: &Launch) -> Result<Browser, String> {
        let _ = std::fs::create_dir_all(&l.profile);
        let port_file = l.profile.join("DevToolsActivePort");
        let _ = std::fs::remove_file(&port_file);
        let mut cmd = Command::new(&info.path);
        cmd.args(common_flags(l.width, l.height))
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", l.profile.display()));
        if l.headless {
            cmd.arg("--headless=new");
        }
        cmd.arg(l.url.as_deref().unwrap_or("about:blank"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let spawned_at = SystemTime::now();
        let spawned = Instant::now();
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", info.path.display()))?;
        let deadline = spawned + Duration::from_secs(30);
        let ws = loop {
            if let Ok(text) = std::fs::read_to_string(&port_file)
                && let Some((port, path)) = parse_port_file(&text)
            {
                break format!("ws://127.0.0.1:{port}{path}");
            }
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!("{} exited early ({status})", info.name));
            }
            if Instant::now() > deadline {
                proc::kill_tree(&mut child);
                return Err(format!("{} did not open its DevTools port", info.name));
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        match Cdp::connect(&ws) {
            Ok(cdp) => Ok(Browser {
                child,
                cdp,
                spawned_at,
                spawned,
            }),
            Err(e) => {
                proc::kill_tree(&mut child);
                Err(e)
            }
        }
    }

    /// The first page target, attached (flattened session id).
    pub(crate) fn attach_first_page(&mut self) -> Result<String, String> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let targets = self.call("Target.getTargets", json!({}), None)?;
            if let Some(id) = targets["targetInfos"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|t| t["type"] == "page")
                .and_then(|t| t["targetId"].as_str())
            {
                let r = self.call(
                    "Target.attachToTarget",
                    json!({ "targetId": id, "flatten": true }),
                    None,
                )?;
                return r["sessionId"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "no sessionId".into());
            }
            if Instant::now() > deadline {
                return Err("no page target".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Opens a new tab (in a fresh browser context if `isolated`: no cache,
    /// cookies or storage from earlier runs), attached, with `Page`,
    /// `Runtime` enabled and the viewport set.
    pub(crate) fn new_page(
        &mut self,
        isolated: bool,
        width: u32,
        height: u32,
    ) -> Result<Page, String> {
        let context = if isolated {
            let r = self.call(
                "Target.createBrowserContext",
                json!({ "disposeOnDetach": true }),
                None,
            )?;
            r["browserContextId"].as_str().map(str::to_owned)
        } else {
            None
        };
        let mut params = json!({ "url": "about:blank" });
        if let Some(c) = &context {
            params["browserContextId"] = json!(c);
        }
        let r = self.call("Target.createTarget", params, None)?;
        let target = r["targetId"].as_str().ok_or("no targetId")?.to_owned();
        let r = self.call(
            "Target.attachToTarget",
            json!({ "targetId": target, "flatten": true }),
            None,
        )?;
        let session = r["sessionId"].as_str().ok_or("no sessionId")?.to_owned();
        let page = Page {
            target,
            session,
            context,
        };
        self.prepare(&page.session, width, height)?;
        Ok(page)
    }

    /// Enables the domains the benchmarks use and sets the viewport.
    pub(crate) fn prepare(&mut self, session: &str, width: u32, height: u32) -> Result<(), String> {
        let s = Some(session);
        self.call("Page.enable", json!({}), s)?;
        self.call("Runtime.enable", json!({}), s)?;
        self.call("Network.enable", json!({}), s)?;
        self.call(
            "Network.setCacheDisabled",
            json!({ "cacheDisabled": true }),
            s,
        )?;
        self.call(
            "Emulation.setDeviceMetricsOverride",
            json!({ "width": width, "height": height, "deviceScaleFactor": 1, "mobile": false }),
            s,
        )?;
        Ok(())
    }

    /// Closes a tab opened with [`Browser::new_page`].
    pub(crate) fn close_page(&mut self, page: Page) {
        let _ = self.call(
            "Target.closeTarget",
            json!({ "targetId": page.target }),
            None,
        );
        if let Some(c) = page.context {
            let _ = self.call(
                "Target.disposeBrowserContext",
                json!({ "browserContextId": c }),
                None,
            );
        }
    }

    pub(crate) fn call(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> Result<Value, String> {
        self.cdp
            .call(method, params, session, Duration::from_secs(60))
    }

    /// Navigates and waits for the load event. Returns the time from the
    /// command to the event.
    pub(crate) fn navigate(
        &mut self,
        session: &str,
        url: &str,
        timeout: Duration,
    ) -> Result<Duration, String> {
        self.cdp.clear_events();
        let start = Instant::now();
        let r = self.call("Page.navigate", json!({ "url": url }), Some(session))?;
        if let Some(e) = r["errorText"].as_str() {
            return Err(format!("navigation failed: {e}"));
        }
        self.cdp
            .wait_event("Page.loadEventFired", Some(session), timeout)?;
        Ok(start.elapsed())
    }

    /// Evaluates `expr` (awaiting promises) and returns its value.
    pub(crate) fn eval(
        &mut self,
        session: &str,
        expr: &str,
        timeout: Duration,
    ) -> Result<Value, String> {
        let r = self.cdp.call(
            "Runtime.evaluate",
            json!({ "expression": expr, "returnByValue": true, "awaitPromise": true }),
            Some(session),
            timeout,
        )?;
        if let Some(ex) = r.get("exceptionDetails") {
            let msg = ex["exception"]["description"]
                .as_str()
                .or_else(|| ex["text"].as_str())
                .unwrap_or("exception");
            return Err(msg.lines().next().unwrap_or(msg).to_owned());
        }
        Ok(r["result"]["value"].clone())
    }

    /// Screenshot of the viewport.
    pub(crate) fn screenshot(&mut self, session: &str) -> Result<RgbaImage, String> {
        let r = self.call(
            "Page.captureScreenshot",
            json!({ "format": "png", "captureBeyondViewport": false }),
            Some(session),
        )?;
        let data = base64_decode(r["data"].as_str().ok_or("no screenshot data")?)?;
        RgbaImage::from_png(&data).map_err(|e| e.to_string())
    }

    /// Asks the browser to quit, then makes sure its process tree is gone.
    pub(crate) fn close(mut self) {
        let _ = self
            .cdp
            .call("Browser.close", json!({}), None, Duration::from_secs(5));
        proc::wait_or_kill(&mut self.child, Duration::from_secs(10));
    }
}

/// An attached tab.
#[derive(Debug)]
pub(crate) struct Page {
    pub(crate) target: String,
    pub(crate) session: String,
    context: Option<String>,
}

/// Parses `DevToolsActivePort`: the port, then the browser endpoint path.
pub(crate) fn parse_port_file(text: &str) -> Option<(u16, String)> {
    let mut lines = text.lines();
    let port = lines.next()?.trim().parse().ok()?;
    let path = lines.next()?.trim();
    path.starts_with('/').then(|| (port, path.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_file() {
        assert_eq!(
            parse_port_file("9222\n/devtools/browser/abc\n"),
            Some((9222, "/devtools/browser/abc".into()))
        );
        assert_eq!(parse_port_file("9222\n"), None);
        assert_eq!(parse_port_file(""), None);
    }

    #[test]
    fn missing_chrome_is_an_error() {
        let e = find(Some("Z:/definitely/not/chrome.exe")).unwrap_err();
        assert!(e.contains("no browser"));
    }

    #[test]
    fn flags_block_the_network() {
        let f = common_flags(800, 600);
        assert!(f.iter().any(|a| a.starts_with("--host-resolver-rules=")));
        assert!(f.contains(&"--window-size=800,600".to_owned()));
    }
}
