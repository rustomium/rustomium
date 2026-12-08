//! Bookmark import and export: Chrome/Edge (`Bookmarks` JSON in their
//! profile directories), Firefox (`places.sqlite`), Netscape HTML (what
//! every browser exports), and export to Netscape HTML.
//!
//! Other browsers' files are never opened in place: they are copied to a
//! fresh temporary directory first and only the copy is read (a running
//! Firefox keeps `places.sqlite` open; SQLite would also create its side
//! files next to the database it opens).

use std::path::{Path, PathBuf};

use rustomium_storage::db::rusqlite;

/// A bookmark or folder read from another browser or a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// A bookmark.
    Url {
        /// Title.
        title: String,
        /// Address.
        url: String,
        /// When it was added (ms since the epoch), if known.
        added: Option<i64>,
    },
    /// A folder.
    Folder {
        /// Name.
        title: String,
        /// When it was added (ms since the epoch), if known.
        added: Option<i64>,
        /// Its contents in order.
        children: Vec<Item>,
    },
}

/// Everything read from one source, by root.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Imported {
    /// The bookmarks bar (Firefox: bookmarks toolbar).
    pub bar: Vec<Item>,
    /// Other bookmarks (Firefox: the bookmarks menu and other bookmarks).
    pub other: Vec<Item>,
    /// Mobile bookmarks.
    pub mobile: Vec<Item>,
}

impl Imported {
    /// The number of bookmarks (not folders).
    pub fn count(&self) -> usize {
        fn n(items: &[Item]) -> usize {
            items
                .iter()
                .map(|i| match i {
                    Item::Url { .. } => 1,
                    Item::Folder { children, .. } => n(children),
                })
                .sum()
        }
        n(&self.bar) + n(&self.other) + n(&self.mobile)
    }
}

/// Why an import failed.
#[derive(Debug)]
pub enum ImportError {
    /// Reading or copying the file failed.
    Io(std::io::Error),
    /// The file is not in the expected format.
    Format(String),
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportError::Io(e) => write!(f, "{e}"),
            ImportError::Format(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for ImportError {}

impl From<std::io::Error> for ImportError {
    fn from(e: std::io::Error) -> Self {
        ImportError::Io(e)
    }
}

/// Largest file read (bookmark files are small; this bounds memory).
const MAX_FILE: u64 = 256 * 1024 * 1024;

// ---------------------------------------------------------------------
// Netscape HTML.

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#039;", "'")
        .replace("&amp;", "&")
}

/// Attribute `name` (lower case) of the start tag `tag`.
fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find(name) {
        let start = from + i;
        let before_ok = start > 0 && lower.as_bytes()[start - 1].is_ascii_whitespace();
        let rest = &lower[start + name.len()..];
        if before_ok && rest.starts_with("=\"") {
            let v = start + name.len() + 2;
            let end = tag[v..].find('"')? + v;
            return Some(unescape(&tag[v..end]));
        }
        from = start + name.len();
    }
    None
}

fn seconds_attr(tag: &str, name: &str) -> Option<i64> {
    attr(tag, name)?
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|&s| s > 0)
        .map(|s| s.saturating_mul(1000))
}

/// A folder being read: its heading and contents.
struct Frame {
    title: String,
    added: Option<i64>,
    toolbar: bool,
    children: Vec<Item>,
}

/// Reads a Netscape bookmark file. A folder marked
/// `PERSONAL_TOOLBAR_FOLDER` at the top level becomes the bookmarks bar;
/// the rest of the top level goes to other bookmarks (Firefox's marked
/// "other bookmarks" folder is merged into it).
pub fn parse_netscape(html: &str) -> Imported {
    let mut stack: Vec<Frame> = vec![Frame {
        title: String::new(),
        added: None,
        toolbar: false,
        children: Vec::new(),
    }];
    let mut root_open = false;
    // The heading waiting for its `<DL>`.
    let mut pending: Option<Frame> = None;
    let mut bar: Vec<Item> = Vec::new();
    let mut extra_other: Vec<Item> = Vec::new();
    let finish = |frame: Frame,
                  parent: &mut Frame,
                  depth: usize,
                  bar: &mut Vec<Item>,
                  extra: &mut Vec<Item>| {
        if depth == 1 && frame.toolbar && bar.is_empty() {
            *bar = frame.children;
        } else if depth == 1 && frame.title.is_empty() {
            extra.extend(frame.children);
        } else {
            parent.children.push(Item::Folder {
                title: frame.title,
                added: frame.added,
                children: frame.children,
            });
        }
    };
    let upper_all = html.to_ascii_uppercase();
    let mut at = 0;
    while let Some(i) = html[at..].find('<') {
        let start = at + i;
        let end = html[start..].find('>').map_or(html.len(), |e| start + e);
        let tag = &html[start..end];
        let upper = &upper_all[start..end];
        let next = (end + 1).min(html.len());
        if upper.starts_with("<H3") {
            let text_end = upper_all[next..].find("</H3").map_or(next, |e| next + e);
            let title = unescape(html[next..text_end].trim());
            pending = Some(Frame {
                title: if title.is_empty() {
                    "Folder".into()
                } else {
                    title
                },
                added: seconds_attr(tag, "add_date"),
                toolbar: attr(tag, "personal_toolbar_folder").is_some_and(|v| v == "true"),
                children: Vec::new(),
            });
            // Firefox's "Other Bookmarks" folder: merged into other.
            if attr(tag, "unfiled_bookmarks_folder").is_some_and(|v| v == "true")
                && let Some(p) = pending.as_mut()
            {
                p.title.clear();
            }
        } else if upper.starts_with("<DL") {
            match pending.take() {
                Some(f) => stack.push(f),
                None if !root_open && stack.len() == 1 => root_open = true,
                None => stack.push(Frame {
                    title: String::new(),
                    added: None,
                    toolbar: false,
                    children: Vec::new(),
                }),
            }
        } else if upper.starts_with("</DL") {
            if stack.len() > 1 {
                let depth = stack.len() - 1;
                let frame = stack.pop().expect("len > 1");
                let parent = stack.last_mut().expect("root frame");
                if frame.title.is_empty() && depth > 1 {
                    // An anonymous list inside a folder: its items.
                    parent.children.extend(frame.children);
                } else {
                    finish(frame, parent, depth, &mut bar, &mut extra_other);
                }
            }
        } else if upper.starts_with("<A ") || upper.starts_with("<A\t") || upper.starts_with("<A\n")
        {
            let text_end = upper_all[next..].find("</A").map_or(next, |e| next + e);
            if let Some(href) = attr(tag, "href") {
                let title = unescape(html[next..text_end].trim());
                stack
                    .last_mut()
                    .expect("root frame")
                    .children
                    .push(Item::Url {
                        title,
                        url: href.trim().to_owned(),
                        added: seconds_attr(tag, "add_date"),
                    });
            }
        }
        at = next;
        if at >= html.len() {
            break;
        }
    }
    // Unclosed lists.
    while stack.len() > 1 {
        let depth = stack.len() - 1;
        let frame = stack.pop().expect("len > 1");
        let parent = stack.last_mut().expect("root frame");
        finish(frame, parent, depth, &mut bar, &mut extra_other);
    }
    let mut other = stack.pop().map(|f| f.children).unwrap_or_default();
    other.extend(extra_other);
    Imported {
        bar,
        other,
        mobile: Vec::new(),
    }
}

/// Writes the Netscape bookmark file for these roots' contents: the bar
/// as the toolbar folder, other bookmarks at the top level, mobile
/// bookmarks as a folder (as Chrome writes it).
pub fn export_netscape(
    bar: &[super::TreeNode],
    other: &[super::TreeNode],
    mobile: &[super::TreeNode],
) -> String {
    fn write(out: &mut String, items: &[super::TreeNode], depth: usize) {
        let indent = "    ".repeat(depth);
        for t in items {
            let n = &t.node;
            match &n.url {
                Some(url) => out.push_str(&format!(
                    "{indent}<DT><A HREF=\"{}\" ADD_DATE=\"{}\">{}</A>\n",
                    escape(url),
                    n.added / 1000,
                    escape(&n.title)
                )),
                None => {
                    out.push_str(&format!(
                        "{indent}<DT><H3 ADD_DATE=\"{}\" LAST_MODIFIED=\"{}\">{}</H3>\n{indent}<DL><p>\n",
                        n.added / 1000,
                        n.modified / 1000,
                        escape(&n.title)
                    ));
                    write(out, &t.children, depth + 1);
                    out.push_str(&format!("{indent}</DL><p>\n"));
                }
            }
        }
    }
    let mut out = String::from(
        "<!DOCTYPE NETSCAPE-Bookmark-file-1>\n<!-- This is an automatically generated file.\n     It will be read and overwritten.\n     DO NOT EDIT! -->\n\
         <META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">\n<TITLE>Bookmarks</TITLE>\n<H1>Bookmarks</H1>\n<DL><p>\n",
    );
    out.push_str("    <DT><H3 PERSONAL_TOOLBAR_FOLDER=\"true\">Bookmarks bar</H3>\n    <DL><p>\n");
    write(&mut out, bar, 2);
    out.push_str("    </DL><p>\n");
    write(&mut out, other, 1);
    if !mobile.is_empty() {
        out.push_str("    <DT><H3>Mobile bookmarks</H3>\n    <DL><p>\n");
        write(&mut out, mobile, 2);
        out.push_str("    </DL><p>\n");
    }
    out.push_str("</DL><p>\n");
    out
}

// ---------------------------------------------------------------------
// Chrome / Edge JSON.

/// Microseconds since 1601-01-01 (Chrome's `date_added`) to ms since the
/// Unix epoch.
fn webkit_time(v: &serde_json::Value) -> Option<i64> {
    let us: i64 = v.as_str()?.parse().ok()?;
    let ms = us / 1000 - 11_644_473_600_000;
    (ms > 0).then_some(ms)
}

fn chrome_items(node: &serde_json::Value, depth: usize) -> Vec<Item> {
    let Some(children) = node.get("children").and_then(|c| c.as_array()) else {
        return Vec::new();
    };
    children
        .iter()
        .filter_map(|c| {
            let title = c
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_owned();
            let added = c.get("date_added").and_then(webkit_time);
            match c.get("type").and_then(|t| t.as_str()) {
                Some("url") => Some(Item::Url {
                    title,
                    url: c.get("url")?.as_str()?.to_owned(),
                    added,
                }),
                Some("folder") if depth < 64 => Some(Item::Folder {
                    title,
                    added,
                    children: chrome_items(c, depth + 1),
                }),
                _ => None,
            }
        })
        .collect()
}

/// Reads Chrome's (and Edge's, Brave's, Chromium's) `Bookmarks` JSON.
pub fn parse_chrome_json(text: &str) -> Result<Imported, ImportError> {
    let v: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| ImportError::Format(format!("not a Chrome bookmarks file: {e}")))?;
    let roots = v
        .get("roots")
        .ok_or_else(|| ImportError::Format("not a Chrome bookmarks file (no roots)".into()))?;
    let root = |name: &str| {
        roots
            .get(name)
            .map(|r| chrome_items(r, 0))
            .unwrap_or_default()
    };
    Ok(Imported {
        bar: root("bookmark_bar"),
        other: root("other"),
        mobile: root("synced"),
    })
}

// ---------------------------------------------------------------------
// Firefox places.sqlite.

/// Reads the bookmarks of a Firefox `places.sqlite` that is already a
/// private copy (see [`read_firefox`]).
pub fn parse_firefox_places(copy: &Path) -> Result<Imported, ImportError> {
    let conn = rusqlite::Connection::open_with_flags(
        copy,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| ImportError::Format(format!("not a Firefox places database: {e}")))?;
    let fmt =
        |e: rusqlite::Error| ImportError::Format(format!("not a Firefox places database: {e}"));
    // (id, type, parent, title, url, added µs, guid), in order.
    type Row = (i64, i64, i64, String, Option<String>, Option<i64>, String);
    let rows: Vec<Row> = {
        let mut st = conn
            .prepare(
                "SELECT b.id, b.type, b.parent, COALESCE(b.title, ''), p.url, b.dateAdded, b.guid \
                 FROM moz_bookmarks b LEFT JOIN moz_places p ON p.id = b.fk \
                 ORDER BY b.parent, b.position",
            )
            .map_err(fmt)?;
        st.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get::<_, Option<String>>(6)?.unwrap_or_default(),
            ))
        })
        .map_err(fmt)?
        .collect::<rusqlite::Result<_>>()
        .map_err(fmt)?
    };
    let mut by_parent: std::collections::HashMap<i64, Vec<&Row>> = Default::default();
    for r in &rows {
        by_parent.entry(r.2).or_default().push(r);
    }
    fn items(
        parent: i64,
        by_parent: &std::collections::HashMap<i64, Vec<&Row>>,
        depth: usize,
    ) -> Vec<Item> {
        let Some(children) = by_parent.get(&parent) else {
            return Vec::new();
        };
        children
            .iter()
            .filter_map(|&&(id, kind, _, ref title, ref url, added, _)| {
                let added = added.map(|us| us / 1000).filter(|&ms| ms > 0);
                match kind {
                    1 => Some(Item::Url {
                        title: title.clone(),
                        url: url.clone()?,
                        added,
                    }),
                    2 if depth < 64 => Some(Item::Folder {
                        title: title.clone(),
                        added,
                        children: items(id, by_parent, depth + 1),
                    }),
                    _ => None,
                }
            })
            .collect()
    }
    let root = |guid: &str| {
        rows.iter()
            .find(|r| r.6 == guid)
            .map(|r| items(r.0, &by_parent, 0))
            .unwrap_or_default()
    };
    let menu = root("menu________");
    let mut other = Vec::new();
    if !menu.is_empty() {
        other.push(Item::Folder {
            title: "Bookmarks Menu".into(),
            added: None,
            children: menu,
        });
    }
    other.extend(root("unfiled_____"));
    Ok(Imported {
        bar: root("toolbar_____"),
        other,
        mobile: root("mobile______"),
    })
}

/// A temporary directory removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> std::io::Result<TempDir> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rustomium-import-{}-{}-{n}",
            std::process::id(),
            rustomium_storage::db::now_ms()
        ));
        std::fs::create_dir_all(&dir)?;
        Ok(TempDir(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn check_size(path: &Path) -> Result<(), ImportError> {
    let len = std::fs::metadata(path)?.len();
    if len > MAX_FILE {
        return Err(ImportError::Format("the file is too large".into()));
    }
    Ok(())
}

/// Copies Firefox's `places.sqlite` (with its write-ahead log, which
/// holds the latest changes while Firefox runs) to a temporary directory
/// and reads the copy.
pub fn read_firefox(places: &Path) -> Result<Imported, ImportError> {
    check_size(places)?;
    let tmp = TempDir::new()?;
    let copy = tmp.0.join("places.sqlite");
    std::fs::copy(places, &copy)?;
    let mut wal = places.as_os_str().to_owned();
    wal.push("-wal");
    let wal = PathBuf::from(wal);
    if wal.is_file() {
        let _ = std::fs::copy(&wal, tmp.0.join("places.sqlite-wal"));
    }
    parse_firefox_places(&copy)
}

/// Reads a bookmarks file of any supported kind: Chrome JSON, a Firefox
/// places database, or Netscape HTML (by its content). The file is
/// copied first; the original is only read.
pub fn read_file(path: &Path) -> Result<Imported, ImportError> {
    check_size(path)?;
    let tmp = TempDir::new()?;
    let copy = tmp.0.join("import");
    std::fs::copy(path, &copy)?;
    let bytes = std::fs::read(&copy)?;
    if bytes.starts_with(b"SQLite format 3\0") {
        drop(bytes);
        return read_firefox(path);
    }
    let text = String::from_utf8_lossy(&bytes);
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    if trimmed.starts_with('{') {
        return parse_chrome_json(trimmed);
    }
    let imported = parse_netscape(&text);
    if imported.count() == 0 && !text.to_ascii_uppercase().contains("<DL") {
        return Err(ImportError::Format(
            "not a bookmarks file (Chrome JSON, Firefox places.sqlite or bookmarks HTML)".into(),
        ));
    }
    Ok(imported)
}

// ---------------------------------------------------------------------
// Other browsers on this computer.

/// A browser whose bookmarks can be imported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Browser {
    /// Google Chrome.
    Chrome,
    /// Microsoft Edge.
    Edge,
    /// Chromium.
    Chromium,
    /// Brave.
    Brave,
    /// Mozilla Firefox.
    Firefox,
}

impl Browser {
    /// Its name.
    pub fn name(self) -> &'static str {
        match self {
            Browser::Chrome => "Chrome",
            Browser::Edge => "Edge",
            Browser::Chromium => "Chromium",
            Browser::Brave => "Brave",
            Browser::Firefox => "Firefox",
        }
    }
}

/// Bookmarks of another browser's profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// The browser.
    pub browser: Browser,
    /// The profile's directory name (`Default`, `Profile 1`, …).
    pub profile: String,
    /// The bookmarks file (`Bookmarks` or `places.sqlite`).
    pub path: PathBuf,
}

impl Source {
    /// "Chrome", or "Chrome (Profile 1)" for other profiles.
    pub fn label(&self) -> String {
        if self.profile == "Default" || self.profile.is_empty() {
            self.browser.name().to_owned()
        } else {
            format!("{} ({})", self.browser.name(), self.profile)
        }
    }

    /// Reads its bookmarks (from a copy).
    pub fn read(&self) -> Result<Imported, ImportError> {
        match self.browser {
            Browser::Firefox => read_firefox(&self.path),
            _ => read_file(&self.path),
        }
    }
}

/// Where browsers keep their profiles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrowserDirs {
    /// `%LOCALAPPDATA%` (Windows).
    pub local_app_data: Option<PathBuf>,
    /// `%APPDATA%` (Windows).
    pub app_data: Option<PathBuf>,
    /// The home directory (Linux, macOS).
    pub home: Option<PathBuf>,
}

impl BrowserDirs {
    /// From the environment.
    pub fn from_env() -> BrowserDirs {
        let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
        BrowserDirs {
            local_app_data: var("LOCALAPPDATA"),
            app_data: var("APPDATA"),
            home: var("HOME").or_else(|| var("USERPROFILE")),
        }
    }
}

/// The Chromium-family "User Data" directories.
fn chromium_dirs(dirs: &BrowserDirs) -> Vec<(Browser, PathBuf)> {
    let mut out = Vec::new();
    if let Some(l) = &dirs.local_app_data {
        out.push((Browser::Chrome, l.join("Google/Chrome/User Data")));
        out.push((Browser::Edge, l.join("Microsoft/Edge/User Data")));
        out.push((Browser::Chromium, l.join("Chromium/User Data")));
        out.push((
            Browser::Brave,
            l.join("BraveSoftware/Brave-Browser/User Data"),
        ));
    }
    if let Some(h) = &dirs.home {
        let config = h.join(".config");
        out.push((Browser::Chrome, config.join("google-chrome")));
        out.push((Browser::Edge, config.join("microsoft-edge")));
        out.push((Browser::Chromium, config.join("chromium")));
        out.push((Browser::Brave, config.join("BraveSoftware/Brave-Browser")));
        let support = h.join("Library/Application Support");
        out.push((Browser::Chrome, support.join("Google/Chrome")));
        out.push((Browser::Edge, support.join("Microsoft Edge")));
        out.push((Browser::Chromium, support.join("Chromium")));
        out.push((Browser::Brave, support.join("BraveSoftware/Brave-Browser")));
    }
    out
}

/// The Firefox profile root directories (with `profiles.ini`).
fn firefox_dirs(dirs: &BrowserDirs) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(a) = &dirs.app_data {
        out.push(a.join("Mozilla/Firefox"));
    }
    if let Some(h) = &dirs.home {
        out.push(h.join(".mozilla/firefox"));
        out.push(h.join("Library/Application Support/Firefox"));
    }
    out
}

/// The profile paths listed in a `profiles.ini` (relative to `root` when
/// marked so).
pub fn firefox_profiles(ini: &str, root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let mut name = String::new();
    let mut path: Option<String> = None;
    let mut relative = true;
    let mut in_profile = false;
    let mut flush = |name: &mut String, path: &mut Option<String>, relative: bool| {
        if let Some(p) = path.take() {
            let dir = if relative {
                root.join(&p)
            } else {
                PathBuf::from(&p)
            };
            out.push((std::mem::take(name), dir));
        }
        name.clear();
    };
    for line in ini.lines().map(str::trim) {
        if line.starts_with('[') {
            if in_profile {
                flush(&mut name, &mut path, relative);
            }
            in_profile = line.to_ascii_lowercase().starts_with("[profile");
            relative = true;
            continue;
        }
        if !in_profile {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "Name" => name = v.trim().to_owned(),
                "Path" => path = Some(v.trim().to_owned()),
                "IsRelative" => relative = v.trim() != "0",
                _ => {}
            }
        }
    }
    if in_profile {
        flush(&mut name, &mut path, relative);
    }
    out
}

/// Every other browser profile with bookmarks under `dirs` (nothing is
/// opened, only listed).
pub fn find_sources(dirs: &BrowserDirs) -> Vec<Source> {
    let mut out: Vec<Source> = Vec::new();
    for (browser, user_data) in chromium_dirs(dirs) {
        let Ok(entries) = std::fs::read_dir(&user_data) else {
            continue;
        };
        let mut found: Vec<Source> = entries
            .flatten()
            .filter_map(|e| {
                let path = e.path().join("Bookmarks");
                path.is_file().then(|| Source {
                    browser,
                    profile: e.file_name().to_string_lossy().into_owned(),
                    path,
                })
            })
            .collect();
        found.sort_by(|a, b| {
            (a.profile != "Default", &a.profile).cmp(&(b.profile != "Default", &b.profile))
        });
        out.extend(found);
    }
    for root in firefox_dirs(dirs) {
        let Ok(ini) = std::fs::read_to_string(root.join("profiles.ini")) else {
            continue;
        };
        for (name, dir) in firefox_profiles(&ini, &root) {
            let path = dir.join("places.sqlite");
            if path.is_file() {
                out.push(Source {
                    browser: Browser::Firefox,
                    profile: name,
                    path,
                });
            }
        }
    }
    out.dedup_by(|a, b| a.path == b.path);
    out
}
