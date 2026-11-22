//! Downloads (FEA-004): the decisions the browser's download manager makes
//! — whether a response is a download, the file name (from
//! `Content-Disposition`, the `download` attribute, the URL and the MIME
//! type), sanitizing it, unique names, the `.crdownload` partial file,
//! dangerous file types, the Mark of the Web, resuming with `Range` — and
//! the `rustomium://downloads` page. The manager itself (network, files,
//! UI) lives in `apps/browser`.
//!
//! Renderers never write files: a page can only *ask* for a download
//! (a navigation response that is an attachment or not displayable,
//! `<a download>`, Alt+click), with a validated IPC message; the browser
//! decides, fetches the URL on its own network connection and writes the
//! file under the downloads folder with a name it sanitized itself.

use std::path::{Path, PathBuf};

use rustomium_storage::download_store::{DownloadRecord, DownloadState};

use crate::pages::{escape, format_time};

/// The suffix of a download's partial file.
pub const PARTIAL_SUFFIX: &str = ".crdownload";
/// Longest file name produced (bytes), leaving room for " (99)" and the
/// partial suffix within common 255-byte limits.
const MAX_NAME_BYTES: usize = 200;

/// Whether a `Content-Disposition` value asks for a download
/// (`attachment`, RFC 6266).
pub fn is_attachment(content_disposition: &str) -> bool {
    content_disposition
        .split(';')
        .next()
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("attachment"))
}

/// The file name in a `Content-Disposition` value: `filename*` (RFC 8187,
/// UTF-8 or ISO-8859-1) wins over `filename`.
pub fn content_disposition_filename(value: &str) -> Option<String> {
    let mut plain = None;
    let mut extended = None;
    for param in split_params(value).into_iter().skip(1) {
        let Some((name, v)) = param.split_once('=') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let v = v.trim();
        match name.as_str() {
            "filename*" => extended = decode_ext_value(v),
            "filename" => plain = Some(unquote(v)),
            _ => {}
        }
    }
    extended.or(plain).filter(|n| !n.trim().is_empty())
}

/// Splits at `;` outside quoted strings.
fn split_params(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut start, mut quoted, mut escaped) = (0, false, false);
    for (i, c) in s.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ';' if !quoted => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

fn unquote(v: &str) -> String {
    let Some(inner) = v.strip_prefix('"').and_then(|v| v.strip_suffix('"')) else {
        // Unquoted: browsers also percent-decode UTF-8 here.
        return percent_decode_lossy(v);
    };
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(n) = chars.next() {
                out.push(n);
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn percent_decode_bytes(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

fn percent_decode_lossy(s: &str) -> String {
    let bytes = percent_decode_bytes(s);
    String::from_utf8(bytes).unwrap_or_else(|_| s.to_owned())
}

/// Decodes an RFC 8187 `ext-value` (`UTF-8''n%C3%A4me.txt`).
fn decode_ext_value(v: &str) -> Option<String> {
    let v = v.trim_matches('"');
    let mut parts = v.splitn(3, '\'');
    let charset = parts.next()?.to_ascii_lowercase();
    let _language = parts.next()?;
    let encoded = parts.next()?;
    let bytes = percent_decode_bytes(encoded);
    match charset.as_str() {
        "utf-8" => String::from_utf8(bytes).ok(),
        "iso-8859-1" => Some(bytes.iter().map(|&b| char::from(b)).collect()),
        _ => None,
    }
}

/// The last path segment of `url`, percent-decoded (`None` for `/`).
pub fn filename_from_url(url: &str) -> Option<String> {
    if url.starts_with("data:") {
        return None;
    }
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let path = rest.split(['?', '#']).next().unwrap_or("");
    let (_, path) = path.split_once('/').unwrap_or((path, ""));
    let last = path.rsplit('/').next().unwrap_or("");
    let decoded = percent_decode_lossy(last);
    (!decoded.trim().is_empty()).then_some(decoded)
}

/// The host of `url` (the fallback file name).
fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let host = rest.split(['/', '?', '#']).next()?;
    let host = host.rsplit('@').next()?.split(':').next()?;
    (!host.is_empty()).then(|| host.to_owned())
}

/// A file extension for a MIME type, for names that have none.
pub fn extension_for_mime(mime: &str) -> Option<&'static str> {
    let essence = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    Some(match essence.as_str() {
        "text/html" => "html",
        "text/plain" => "txt",
        "text/css" => "css",
        "text/csv" => "csv",
        "text/javascript" | "application/javascript" => "js",
        "application/json" => "json",
        "application/xml" | "text/xml" => "xml",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "application/gzip" | "application/x-gzip" => "gz",
        "application/x-tar" => "tar",
        "application/x-7z-compressed" => "7z",
        "application/vnd.rar" | "application/x-rar-compressed" => "rar",
        "application/x-msdownload" | "application/vnd.microsoft.portable-executable" => "exe",
        "application/x-msi" => "msi",
        "application/wasm" => "wasm",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "image/avif" => "avif",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "font/woff2" => "woff2",
        "font/woff" => "woff",
        "font/ttf" => "ttf",
        _ => return None,
    })
}

/// Windows device names that cannot be file names (with any extension).
const RESERVED_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9", "conin$",
    "conout$",
];

/// Makes `name` safe as a single file name on every platform: no path
/// separators or other reserved characters, no control or bidi override
/// characters, no leading dots (hidden files) or trailing dots and spaces,
/// no device names, at most 200 bytes (keeping the extension). Empty
/// results become `download`.
pub fn sanitize_filename(name: &str) -> String {
    // Only the last component of anything path-like.
    let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let mut out: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            // Bidi overrides and isolates (spoofed extensions), zero-width.
            '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200B}'..='\u{200F}'
            | '\u{FEFF}' => '_',
            c => c,
        })
        .collect();
    out = out
        .trim_start_matches(['.', ' '])
        .trim_end_matches(['.', ' '])
        .to_owned();
    if out.is_empty() {
        return "download".to_owned();
    }
    let stem = out
        .split('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if RESERVED_NAMES.contains(&stem.as_str()) {
        out.insert(0, '_');
    }
    if out.len() > MAX_NAME_BYTES {
        let (stem, ext) = split_extension(&out);
        let ext = if ext.len() <= 16 { ext } else { "" };
        let budget = MAX_NAME_BYTES.saturating_sub(ext.len() + 1);
        let mut cut = budget.min(stem.len());
        while !stem.is_char_boundary(cut) {
            cut -= 1;
        }
        out = if ext.is_empty() {
            stem[..cut].to_owned()
        } else {
            format!("{}.{ext}", &stem[..cut])
        };
    }
    out
}

/// `(stem, extension)` of a file name (`"a.tar.gz"` → `("a.tar", "gz")`).
pub fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => (&name[..i], &name[i + 1..]),
        _ => (name, ""),
    }
}

/// The file name for a download: `Content-Disposition`, then the
/// `download` attribute, then the URL, then the host; an extension from
/// the MIME type is added when the name has none. Always sanitized.
pub fn suggested_filename(
    content_disposition: Option<&str>,
    download_attribute: Option<&str>,
    url: &str,
    mime: &str,
) -> String {
    let name = content_disposition
        .and_then(content_disposition_filename)
        .or_else(|| {
            download_attribute
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| filename_from_url(url));
    // A host name's dots are not an extension.
    let from_host = name.is_none();
    let name = name
        .or_else(|| host_of(url))
        .unwrap_or_else(|| "download".to_owned());
    let mut name = sanitize_filename(&name);
    if (from_host || split_extension(&name).1.is_empty())
        && let Some(ext) = extension_for_mime(mime)
    {
        name = format!("{name}.{ext}");
    }
    name
}

/// `dir/name`, or `dir/stem (n).ext` with the smallest `n` for which
/// `taken` is false (also checking the partial file's name).
pub fn unique_path(dir: &Path, name: &str, taken: &dyn Fn(&Path) -> bool) -> PathBuf {
    let free = |p: &Path| !taken(p) && !taken(&partial_path(p));
    let first = dir.join(name);
    if free(&first) {
        return first;
    }
    let (stem, ext) = split_extension(name);
    for n in 1..10_000 {
        let candidate = if ext.is_empty() {
            format!("{stem} ({n})")
        } else {
            format!("{stem} ({n}).{ext}")
        };
        let p = dir.join(candidate);
        if free(&p) {
            return p;
        }
    }
    dir.join(format!("{stem}-{}", rustomium_storage::db::now_ms()))
}

/// The partial file of a download to `path` (`name.ext.crdownload`).
pub fn partial_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(PARTIAL_SUFFIX);
    PathBuf::from(s)
}

/// Extensions of files that can run code when opened (warned about before
/// they are kept, like other browsers).
const DANGEROUS_EXTENSIONS: &[&str] = &[
    "exe",
    "msi",
    "msix",
    "msixbundle",
    "appx",
    "appxbundle",
    "bat",
    "cmd",
    "com",
    "scr",
    "pif",
    "cpl",
    "dll",
    "sys",
    "drv",
    "ocx",
    "lnk",
    "url",
    "scf",
    "inf",
    "reg",
    "ps1",
    "psm1",
    "psd1",
    "ps1xml",
    "vbs",
    "vbe",
    "js",
    "jse",
    "wsf",
    "wsh",
    "wsc",
    "hta",
    "jar",
    "msc",
    "msp",
    "mst",
    "application",
    "gadget",
    "chm",
    "iso",
    "img",
    "vhd",
    "vhdx",
    "sh",
    "bash",
    "zsh",
    "csh",
    "ksh",
    "command",
    "run",
    "appimage",
    "deb",
    "rpm",
    "apk",
    "dmg",
    "pkg",
    "app",
    "py",
    "pyw",
    "pl",
    "rb",
    "desktop",
    "settingcontent-ms",
    "xll",
    "xlam",
    "docm",
    "xlsm",
    "pptm",
];

/// Whether a file with this name may run code when opened (the user must
/// confirm keeping it).
pub fn is_dangerous(name: &str) -> bool {
    let (_, ext) = split_extension(name.trim_end_matches(['.', ' ']));
    let ext = ext.to_ascii_lowercase();
    DANGEROUS_EXTENSIONS.contains(&ext.as_str())
}

/// A URL for the Mark of the Web: credentials removed; `data:` and other
/// non-HTTP URLs become `about:internet` (as other browsers do).
fn motw_url(url: &str) -> String {
    let Ok(mut u) = rustomium_url::Url::parse(url) else {
        return "about:internet".into();
    };
    if !matches!(u.scheme(), "http" | "https" | "ftp") {
        return "about:internet".into();
    }
    u.set_username("");
    u.set_password("");
    u.href()
}

/// The `Zone.Identifier` stream content for a file downloaded from `url`
/// (Internet zone, so SmartScreen and Office's Protected View apply).
pub fn zone_identifier(url: &str, referrer: Option<&str>) -> String {
    let mut s = String::from("[ZoneTransfer]\r\nZoneId=3\r\n");
    if let Some(r) = referrer.filter(|r| r.starts_with("http")) {
        s.push_str(&format!("ReferrerUrl={}\r\n", motw_url(r)));
    }
    s.push_str(&format!("HostUrl={}\r\n", motw_url(url)));
    s
}

/// Writes the Mark of the Web (the `Zone.Identifier` alternate data
/// stream) on `path`. Windows only (NTFS/ReFS; on other file systems the
/// write fails and is ignored by the caller); a no-op elsewhere.
pub fn write_mark_of_the_web(
    path: &Path,
    url: &str,
    referrer: Option<&str>,
) -> std::io::Result<()> {
    if !cfg!(windows) {
        return Ok(());
    }
    let mut ads = path.as_os_str().to_owned();
    ads.push(":Zone.Identifier");
    std::fs::write(PathBuf::from(ads), zone_identifier(url, referrer))
}

/// Reads back the Mark of the Web of `path` (tests, diagnostics).
pub fn read_mark_of_the_web(path: &Path) -> Option<String> {
    let mut ads = path.as_os_str().to_owned();
    ads.push(":Zone.Identifier");
    std::fs::read_to_string(PathBuf::from(ads)).ok()
}

/// The start offset of a `Content-Range: bytes a-b/c` value.
pub fn content_range_start(value: &str) -> Option<u64> {
    let rest = value.trim().strip_prefix("bytes")?.trim();
    rest.split('-').next()?.trim().parse().ok()
}

/// The total size of a `Content-Range: bytes a-b/c` value.
pub fn content_range_total(value: &str) -> Option<u64> {
    value.rsplit('/').next()?.trim().parse().ok()
}

/// A byte count for people (`1.5 MB`).
pub fn format_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut unit = 0;
    while v >= 1000.0 && unit + 1 < UNITS.len() {
        v /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else if v < 10.0 {
        format!("{v:.1} {}", UNITS[unit])
    } else {
        format!("{v:.0} {}", UNITS[unit])
    }
}

/// The status line of a download (`1.2 MB of 5 MB`, `Done`, …).
pub fn status_text(d: &DownloadRecord) -> String {
    let progress = || match d.total {
        Some(t) if t > 0 => format!("{} of {}", format_bytes(d.received), format_bytes(t)),
        _ => format_bytes(d.received),
    };
    match d.state {
        DownloadState::InProgress => progress(),
        DownloadState::Paused => format!("Paused, {}", progress()),
        DownloadState::Complete => format!("Done, {}", format_bytes(d.received)),
        DownloadState::Cancelled => "Cancelled".into(),
        DownloadState::Failed => match &d.error {
            Some(e) => format!("Failed: {e}"),
            None => "Failed".into(),
        },
        DownloadState::Dangerous => "This type of file can harm your computer".into(),
        DownloadState::Interrupted => format!("Interrupted, {}", progress()),
    }
}

/// `rustomium://downloads`: the history with its actions (links back to
/// `rustomium://downloads/<action>?id=`), newest first.
pub fn downloads_page(list: &[DownloadRecord], private: bool, message: Option<&str>) -> String {
    let mut body = crate::pages::note_html(message);
    if private {
        body.push_str(
            "<p class=muted>Private window: downloads are saved but not kept in this list after the window closes.</p>",
        );
    }
    if list.is_empty() {
        body.push_str("<p class=muted id=empty>Files you download appear here.</p>");
    } else {
        body.push_str(
            "<p><a href=\"rustomium://downloads/clear\">Clear all</a> · <a href=\"rustomium://downloads/\">Refresh</a></p><ul class=list id=downloads>",
        );
        for d in list {
            let id = d.id;
            let link = |action: &str, label: &str| {
                format!(
                    " <a class=action href=\"rustomium://downloads/{action}?id={id}\">{label}</a>"
                )
            };
            let mut actions = String::new();
            match d.state {
                DownloadState::Complete => {
                    actions.push_str(&link("open", "Open"));
                    actions.push_str(&link("show", "Show in folder"));
                }
                DownloadState::InProgress => {
                    actions.push_str(&link("pause", "Pause"));
                    actions.push_str(&link("cancel", "Cancel"));
                }
                DownloadState::Paused | DownloadState::Interrupted => {
                    actions.push_str(&link("resume", "Resume"));
                    actions.push_str(&link("cancel", "Cancel"));
                }
                DownloadState::Failed | DownloadState::Cancelled => {
                    actions.push_str(&link("retry", "Retry"));
                }
                DownloadState::Dangerous => {
                    actions.push_str(&link("keep", "Keep anyway"));
                    actions.push_str(&link("discard", "Discard"));
                }
            }
            actions.push_str(&link("remove", "Remove from list"));
            let warning = if d.state == DownloadState::Dangerous {
                " class=dangerous"
            } else {
                ""
            };
            body.push_str(&format!(
                "<li{warning} data-id={id}><div class=title>{}</div><div class=url>{}</div>\
                 <div class=muted>{} · {}</div><div>{actions}</div></li>",
                escape(&d.file_name),
                escape(&d.url),
                escape(&status_text(d)),
                format_time(d.start_ms)
            ));
        }
        body.push_str("</ul>");
    }
    crate::pages::page_html("Downloads", &body)
}

/// "Ask where to save": the form to choose where download `id` goes.
pub fn save_as_page(id: i64, name: &str, current: &str) -> String {
    let body = format!(
        "<p>Where should <b>{}</b> be saved? It is downloading meanwhile and moves there when done.</p>         <form action=\"rustomium://downloads/saveto\" method=get><input type=hidden name=id value={id}>         <p><input type=text name=path value=\"{}\" size=60></p><button>Save here</button>          <a href=\"rustomium://downloads/\">Keep in the downloads folder</a></form>",
        escape(name),
        escape(current)
    );
    crate::pages::page_html("Save as", &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_disposition() {
        assert!(is_attachment("attachment; filename=a.zip"));
        assert!(is_attachment("Attachment"));
        assert!(!is_attachment("inline; filename=a.pdf"));
        assert_eq!(
            content_disposition_filename("attachment; filename=\"a \\\"b\\\".txt\"").as_deref(),
            Some("a \"b\".txt")
        );
        assert_eq!(
            content_disposition_filename(
                "attachment; filename=\"fallback.txt\"; filename*=UTF-8''na%C3%AFve%20file.txt"
            )
            .as_deref(),
            Some("naïve file.txt")
        );
        assert_eq!(
            content_disposition_filename("attachment; filename*=iso-8859-1'en'%E9t%E9.txt")
                .as_deref(),
            Some("été.txt")
        );
        assert_eq!(
            content_disposition_filename("attachment; filename=plain.bin").as_deref(),
            Some("plain.bin")
        );
        assert_eq!(content_disposition_filename("attachment"), None);
        assert_eq!(
            content_disposition_filename("attachment; filename=\"semi;colon.txt\"").as_deref(),
            Some("semi;colon.txt")
        );
    }

    #[test]
    fn sanitizing() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename("C:\\Windows\\evil.dll"), "evil.dll");
        assert_eq!(sanitize_filename("a<b>c:d|e?f*.txt"), "a_b_c_d_e_f_.txt");
        assert_eq!(sanitize_filename("..hidden"), "hidden");
        assert_eq!(sanitize_filename("trailing. . "), "trailing");
        assert_eq!(sanitize_filename("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_filename("nul"), "_nul");
        assert_eq!(sanitize_filename(""), "download");
        assert_eq!(sanitize_filename("..."), "download");
        assert_eq!(sanitize_filename("tab\there\n.txt"), "tab_here_.txt");
        // Right-to-left override spoofing "exe.txt" as "txt.exe".
        assert_eq!(sanitize_filename("photo\u{202E}gpj.exe"), "photo_gpj.exe");
        let long = format!("{}.pdf", "x".repeat(400));
        let s = sanitize_filename(&long);
        assert!(s.len() <= 200 && s.ends_with(".pdf"), "{s}");
        let multibyte = format!("{}.txt", "é".repeat(300));
        let s = sanitize_filename(&multibyte);
        assert!(s.len() <= 200 && s.ends_with(".txt"));
    }

    #[test]
    fn suggested_names() {
        assert_eq!(
            suggested_filename(
                Some("attachment; filename=report.pdf"),
                Some("other.pdf"),
                "https://a.test/dl?id=1",
                "application/pdf"
            ),
            "report.pdf"
        );
        assert_eq!(
            suggested_filename(None, Some("my file"), "https://a.test/x", "text/plain"),
            "my file.txt"
        );
        assert_eq!(
            suggested_filename(None, None, "https://a.test/files/a%20b.zip?x=1#f", ""),
            "a b.zip"
        );
        assert_eq!(
            suggested_filename(None, None, "https://a.test/", "text/html"),
            "a.test.html"
        );
        assert_eq!(
            suggested_filename(None, None, "data:text/plain,hi", "text/plain"),
            "download.txt"
        );
        assert_eq!(
            suggested_filename(
                Some("attachment; filename=\"../../.bashrc\""),
                None,
                "https://a.test/",
                ""
            ),
            "bashrc"
        );
    }

    #[test]
    fn unique_names_and_partial_files() {
        let dir = Path::new("/dl");
        let taken = [
            dir.join("a.zip"),
            dir.join("a (1).zip"),
            partial_path(&dir.join("a (2).zip")),
            dir.join("README"),
        ];
        let is_taken = |p: &Path| taken.iter().any(|t| t == p);
        assert_eq!(unique_path(dir, "b.zip", &is_taken), dir.join("b.zip"));
        assert_eq!(unique_path(dir, "a.zip", &is_taken), dir.join("a (3).zip"));
        assert_eq!(
            unique_path(dir, "README", &is_taken),
            dir.join("README (1)")
        );
        assert_eq!(
            partial_path(&dir.join("a.zip")),
            dir.join("a.zip.crdownload")
        );
    }

    #[test]
    fn dangerous_types() {
        for name in [
            "setup.exe",
            "x.MSI",
            "run.bat",
            "s.ps1",
            "a.js",
            "v.vbs",
            "screen.scr",
            "link.lnk",
            "lib.dll",
            "install.sh",
            "App.AppImage",
            "trick.exe.",
        ] {
            assert!(is_dangerous(name), "{name}");
        }
        for name in ["photo.jpg", "doc.pdf", "archive.zip", "notes.txt", "exe"] {
            assert!(!is_dangerous(name), "{name}");
        }
    }

    #[test]
    fn mark_of_the_web_content() {
        let z = zone_identifier(
            "https://user:pw@dl.example/file.exe",
            Some("https://example.com/page"),
        );
        assert_eq!(
            z,
            "[ZoneTransfer]\r\nZoneId=3\r\nReferrerUrl=https://example.com/page\r\nHostUrl=https://dl.example/file.exe\r\n"
        );
        assert!(zone_identifier("data:text/plain,x", None).contains("HostUrl=about:internet"));
    }

    #[cfg(windows)]
    #[test]
    fn mark_of_the_web_is_written_on_windows() {
        let dir = crate::test_dir("motw");
        let file = dir.join("tool.exe");
        std::fs::write(&file, b"MZ").unwrap();
        write_mark_of_the_web(&file, "https://dl.example/tool.exe", None).unwrap();
        let ads = read_mark_of_the_web(&file).expect("Zone.Identifier stream");
        assert!(ads.contains("ZoneId=3") && ads.contains("HostUrl=https://dl.example/tool.exe"));
        // The file itself is unchanged.
        assert_eq!(std::fs::read(&file).unwrap(), b"MZ");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ranges_and_sizes() {
        assert_eq!(content_range_start("bytes 100-199/200"), Some(100));
        assert_eq!(content_range_total("bytes 100-199/200"), Some(200));
        assert_eq!(content_range_total("bytes 100-199/*"), None);
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1_500_000), "1.5 MB");
        assert_eq!(format_bytes(25_000_000), "25 MB");
    }

    #[test]
    fn page_lists_downloads_with_actions() {
        let d = DownloadRecord {
            id: 7,
            url: "https://a.test/<x>.exe".into(),
            referrer: None,
            path: "/dl/x.exe".into(),
            file_name: "<x>.exe".into(),
            mime: String::new(),
            total: Some(10),
            received: 10,
            state: DownloadState::Dangerous,
            dangerous: true,
            start_ms: 0,
            end_ms: None,
            etag: None,
            last_modified: None,
            error: None,
        };
        let html = downloads_page(&[d], false, None);
        assert!(!html.contains("<x>"));
        assert!(html.contains("rustomium://downloads/keep?id=7"));
        assert!(html.contains("rustomium://downloads/discard?id=7"));
        assert!(downloads_page(&[], true, None).contains("Private window"));
    }
}
