//! Internal pages rendered by our engine: `rustomium://history`,
//! `rustomium://bookmarks`, `rustomium://settings` and the first-run
//! search engine choice `rustomium://welcome`.
//!
//! Pages act through plain links and GET forms to `rustomium://` URLs
//! (e.g. `rustomium://history/delete?range=hour`), which the browser
//! intercepts, carries out and answers with the updated page. Web pages
//! cannot navigate to internal pages, so they cannot trigger these.

use crate::history::Entry;
use crate::search::{CUSTOM, Provider};

/// Escapes text for HTML content and attribute values.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Decodes a form value (`+` is a space, `%XX` escapes).
pub fn decode_component(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                match u8::from_str_radix(
                    std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("zz"),
                    16,
                ) {
                    Ok(b) => {
                        out.push(b);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The value of query parameter `name` in `url`.
pub fn query_param(url: &str, name: &str) -> Option<String> {
    let query = url.split_once('?')?.1.split('#').next()?;
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        (decode_component(k) == name).then(|| decode_component(v))
    })
}

/// Percent-encodes a value for a URL query.
pub fn encode_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

const STYLE: &str = "
html { color-scheme: light dark; }
body { font-family: system-ui, sans-serif; margin: 0; background: #fff; color: #202124; }
@media (prefers-color-scheme: dark) { body { background: #202124; color: #e8eaed; } .muted { color: #9aa0a6; } a { color: #8ab4f8; } }
main { max-width: 760px; margin: 0 auto; padding: 32px 24px; }
h1 { font-size: 24px; font-weight: 500; margin: 0 0 20px; }
h2 { font-size: 17px; font-weight: 500; margin: 28px 0 10px; }
nav a { margin-right: 16px; }
.muted { color: #5f6368; font-size: 13px; }
ul.list { list-style: none; padding: 0; margin: 0; }
ul.list li { padding: 8px 0; border-bottom: 1px solid rgba(127,127,127,0.25); }
.title { font-size: 15px; }
.url { font-size: 12px; color: #5f6368; word-break: break-all; }
form { margin: 8px 0; }
input[type=text], input[type=search] { padding: 6px 8px; font-size: 14px; min-width: 280px; }
button { padding: 6px 14px; font-size: 14px; }
.choice { display: block; padding: 12px 16px; margin: 8px 0; border: 1px solid rgba(127,127,127,0.4); border-radius: 8px; text-decoration: none; color: inherit; font-size: 16px; }
.note { padding: 8px 12px; border-radius: 6px; background: rgba(66,133,244,0.15); margin: 0 0 16px; }
.warn { padding: 8px 12px; border-radius: 6px; background: rgba(234,67,53,0.15); margin: 0 0 16px; }
li.dangerous .title { color: #d93025; }
a.action { margin-right: 12px; font-size: 13px; }
.status { font-size: 13px; margin-left: 6px; }
.status .ok { color: #188038; }
.status .error { color: #d93025; }
.restart { display: inline-block; padding: 6px 10px; border-radius: 6px; background: rgba(251,188,4,0.2); }
@media (prefers-color-scheme: dark) { .status .ok { color: #81c995; } .status .error { color: #f28b82; } }
code.secret { font-size: 15px; padding: 2px 6px; background: rgba(127,127,127,0.15); border-radius: 4px; }
";

fn page(title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=utf-8><title>{}</title><style>{STYLE}</style></head><body><main>\
         <nav class=muted><a href=\"rustomium://history/\">History</a><a href=\"rustomium://bookmarks/\">Bookmarks</a><a href=\"rustomium://downloads/\">Downloads</a><a href=\"rustomium://passwords/\">Passwords</a><a href=\"rustomium://settings/\">Settings</a></nav>\
         <h1>{}</h1>{body}</main></body></html>",
        escape(title),
        escape(title)
    )
}

/// A page with the shared style and navigation (other feature modules).
pub(crate) fn page_html(title: &str, body: &str) -> String {
    page(title, body)
}

/// A page with the shared style and navigation (the browser's own
/// pages).
pub fn page_html_public(title: &str, body: &str) -> String {
    page(title, body)
}

/// The message box at the top of a page.
pub(crate) fn note_html(message: Option<&str>) -> String {
    note(message)
}

fn note(message: Option<&str>) -> String {
    message
        .filter(|m| !m.is_empty())
        .map(|m| format!("<p class=note>{}</p>", escape(m)))
        .unwrap_or_default()
}

/// Formats a time (ms since the epoch, UTC) as `YYYY-MM-DD HH:MM`.
pub fn format_time(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil from days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60
    )
}

/// `rustomium://history`: entries (newest first), search, delete by range.
pub fn history_page(entries: &[Entry], query: &str, message: Option<&str>) -> String {
    let mut body = note(message);
    body.push_str(&format!(
        "<form action=\"rustomium://history/\" method=get><input type=search name=q value=\"{}\" placeholder=\"Search history\"> <button>Search</button></form>",
        escape(query)
    ));
    body.push_str(
        "<form action=\"rustomium://history/delete\" method=get>Delete history from \
         <select name=range><option value=hour>the last hour</option><option value=day>the last 24 hours</option>\
         <option value=week>the last 7 days</option><option value=4weeks>the last 4 weeks</option><option value=all>all time</option></select> \
         <button>Delete</button></form>",
    );
    if entries.is_empty() {
        body.push_str("<p class=muted id=empty>No history.</p>");
    } else {
        body.push_str("<ul class=list id=entries>");
        for e in entries {
            let title = if e.title.is_empty() { &e.url } else { &e.title };
            body.push_str(&format!(
                "<li><a class=title href=\"{}\">{}</a><div class=url>{} · {}</div></li>",
                escape(&e.url),
                escape(title),
                escape(&e.url),
                format_time(e.last_visit)
            ));
        }
        body.push_str("</ul>");
    }
    page("History", &body)
}

/// The download, cache and password sections of `rustomium://settings`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureSettings {
    /// The downloads folder in use.
    pub download_dir: String,
    /// Ask where to save each download.
    pub ask_where_to_save: bool,
    /// HTTP disk cache size limit (MiB).
    pub cache_mb: u64,
    /// HTTP disk cache bytes in use (`None`: no disk cache, e.g. private).
    pub cache_used: Option<u64>,
    /// Offer to save passwords.
    pub offer_save_passwords: bool,
    /// Fill saved passwords.
    pub autofill_passwords: bool,
    /// Site permissions: (origin, permission, state).
    pub site_permissions: Vec<(String, String, String)>,
    /// Pages are drawn on the CPU because GPU rendering failed in earlier
    /// starts (the Graphics section offers to try the GPU again).
    pub gpu_fallback: bool,
    /// The GPU process setting, where there can be one.
    pub gpu_process: Option<GpuProcessSetting>,
}

/// The GPU process switch of the Graphics section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuProcessSetting {
    /// The preference (what the next start does unless the command line
    /// says otherwise).
    pub enabled: bool,
    /// Whether this run started with a GPU process.
    pub in_use: bool,
    /// What this run does (one sentence, e.g. "A GPU process (pid 7)
    /// draws the windows.").
    pub status: String,
}

impl GpuProcessSetting {
    /// Whether the saved preference differs from what this run uses: it
    /// applies when rustOmium is started again.
    pub fn restart_needed(&self) -> bool {
        self.enabled != self.in_use
    }
}

/// The id of the Graphics section's restart note.
pub const GPU_RESTART_ELEMENT: &str = "gpu-restart";

/// The content of the GPU process switch's restart note: empty unless
/// the saved preference differs from what this run uses.
pub fn gpu_restart_note(g: &GpuProcessSetting) -> String {
    if !g.restart_needed() {
        return String::new();
    }
    format!(
        "<span class=restart>Restart rustOmium to apply: the GPU process is {} from the next start.</span>",
        if g.enabled { "used" } else { "not used" }
    )
}

/// A control's status element (live region): "Saved" or an error, set
/// by the browser after each change.
fn status_slot(key: &str) -> String {
    format!("<span id=status-{key} class=status role=status aria-live=polite></span>")
}

/// The settings page's script: each control marked `data-auto` saves on
/// its own (`change`: checkboxes, selects, and text fields on blur; Enter
/// in a text field), through [`crate::settings::SET_URL`]. The browser
/// answers in the control's status element without reloading the page.
const SETTINGS_SCRIPT: &str = "(function(){\
var last={};\
function q(k,v){return encodeURIComponent(k)+'='+encodeURIComponent(v);}\
function auto(el){return el&&el.getAttribute&&el.getAttribute('data-auto')!==null;}\
function save(el){\
if(!auto(el))return;\
var key=el.getAttribute('name');\
var val=el.type==='checkbox'?(el.checked?'1':'0'):el.value;\
var query=q(key,val);\
if(key==='engine'&&val==='custom'){query+='&'+q('template',document.getElementById('template').value);}\
if(key==='template'&&/^https:\\/\\//.test(val)&&val.indexOf('%s')>=0){document.getElementById('engine').value='custom';}\
if(last[key]===query)return;\
last[key]=query;\
location.replace('rustomium://settings/set?'+query+'&'+q('status','status-'+key)+'&auto=1');\
}\
document.addEventListener('change',function(e){save(e.target);});\
document.addEventListener('keydown',function(e){var t=e.target;\
if(e.key==='Enter'&&auto(t)&&t.tagName==='INPUT'&&t.type!=='checkbox'){e.preventDefault();save(t);}});\
document.addEventListener('submit',function(e){if(auto(e.target))e.preventDefault();});\
})();";

/// A section form: saves on its own with scripts, through its fallback
/// Save button without (`--disable-javascript`). `checkboxes` lists the
/// form's checkboxes (an unchecked one is not sent).
fn auto_form(id: &str, checkboxes: &str, body: &str) -> String {
    let hidden = if checkboxes.is_empty() {
        String::new()
    } else {
        format!("<input type=hidden name=checkboxes value=\"{checkboxes}\">")
    };
    format!(
        "<form action=\"{}\" method=get id={id} data-auto>{body}{hidden}\
         <noscript><button>Save</button></noscript></form>",
        crate::settings::SET_URL
    )
}

impl Default for FeatureSettings {
    fn default() -> Self {
        FeatureSettings {
            download_dir: String::new(),
            ask_where_to_save: false,
            cache_mb: crate::prefs::DEFAULT_CACHE_MB,
            cache_used: None,
            offer_save_passwords: true,
            autofill_passwords: true,
            site_permissions: Vec::new(),
            gpu_fallback: false,
            gpu_process: None,
        }
    }
}

fn checked(on: bool) -> &'static str {
    if on { " checked" } else { "" }
}

/// The form that allows a site to play media with sound without a user
/// gesture (autoplay, D13).
const ALLOW_AUTOPLAY_FORM: &str = "<form action=\"rustomium://settings/permissions\">\
<p>Sites play media with sound only after you interact with them. \
<label>Always allow sound for <input name=allow-autoplay placeholder=\"https://example.com\" size=30></label> \
<button>Allow</button></p></form>";

/// The site settings section: each origin's decisions with a Reset link.
fn site_settings_html(list: &[(String, String, String)]) -> String {
    let mut out = String::from("<h2>Site settings</h2>");
    if list.is_empty() {
        out.push_str(
            "<p class=muted>No site has been allowed or blocked notifications, \
             pop-ups or sound. Sites ask when they need them.</p>",
        );
        out.push_str(ALLOW_AUTOPLAY_FORM);
        return out;
    }
    out.push_str(
        "<table id=permissions><tr><th>Site</th><th>Permission</th><th>Setting</th><th></th></tr>",
    );
    let mut last = "";
    for (origin, name, state) in list {
        let label = match name.as_str() {
            "notifications" => "Notifications",
            "popups" => "Pop-ups and redirects",
            "autoplay" => "Sound (autoplay)",
            "clipboard-read" => "Clipboard",
            "geolocation" => "Location",
            "idle-detection" => "Computer use",
            other => other,
        };
        let setting = if state == "granted" {
            "Allowed"
        } else {
            "Blocked"
        };
        let reset = if origin != last {
            format!(
                "<a href=\"rustomium://settings/permissions?reset={}\">Reset</a>",
                encode_component(origin)
            )
        } else {
            String::new()
        };
        last = origin;
        out.push_str(&format!(
            "<tr><td>{}</td><td>{label}</td><td>{setting}</td><td>{reset}</td></tr>",
            escape(origin)
        ));
    }
    out.push_str("</table>");
    out.push_str(ALLOW_AUTOPLAY_FORM);
    out
}

fn feature_settings_html(f: &FeatureSettings) -> String {
    let used = f.cache_used.map_or_else(
        || "No disk cache in this window.".to_owned(),
        |b| format!("{} in use.", crate::downloads::format_bytes(b)),
    );
    let sites = site_settings_html(&f.site_permissions);
    let mut graphics = String::new();
    if f.gpu_fallback {
        graphics.push_str(
            "<p>Pages are drawn without the graphics card (slower) because \
             rendering with it stopped unexpectedly in earlier starts.</p>\
             <form action=\"rustomium://settings/gpu\" method=get id=gpu>\
             <input type=hidden name=retry value=1><button>Use the graphics card again</button></form>\
             <p class=muted>Takes effect when rustOmium is started again.</p>",
        );
    }
    if let Some(g) = &f.gpu_process {
        graphics.push_str(&auto_form(
            "gpu-process-form",
            "gpu-process",
            &format!(
                "<p><label><input type=checkbox name=gpu-process id=gpu-process data-auto{}> Draw windows in a separate \
                 GPU process (the browser keeps running if the graphics driver crashes)</label> {}</p>",
                checked(g.enabled),
                status_slot("gpu-process"),
            ),
        ));
        graphics.push_str(&format!(
            "<p class=muted id=gpu-process-now>Currently: {}</p>\
             <p id={GPU_RESTART_ELEMENT} role=status aria-live=polite>{}</p>",
            escape(&g.status),
            gpu_restart_note(g),
        ));
    }
    if !graphics.is_empty() {
        graphics.insert_str(0, "<h2>Graphics</h2>");
    }
    let downloads = auto_form(
        "downloads",
        "ask",
        &format!(
            "<p><label for=dir>Location</label> <input type=text name=dir id=dir data-auto value=\"{}\" size=40> {}</p>\
             <p><label><input type=checkbox name=ask id=ask data-auto{}> Ask where to save each file before downloading</label> {}</p>",
            escape(&f.download_dir),
            status_slot("dir"),
            checked(f.ask_where_to_save),
            status_slot("ask"),
        ),
    );
    let cache = auto_form(
        "cache",
        "",
        &format!(
            "<p><label for=mb>Disk cache size (MB)</label> <input type=number name=mb id=mb data-auto min={} max={} value={}> {}</p>",
            crate::prefs::CACHE_MB_RANGE.start(),
            crate::prefs::CACHE_MB_RANGE.end(),
            f.cache_mb,
            status_slot("mb"),
        ),
    );
    let passwords = auto_form(
        "passwords",
        "offer,autofill",
        &format!(
            "<p><label><input type=checkbox name=offer id=offer data-auto{}> Offer to save passwords</label> {}<br>\
             <label><input type=checkbox name=autofill id=autofill data-auto{}> Sign in automatically (fill saved passwords)</label> {}</p>",
            checked(f.offer_save_passwords),
            status_slot("offer"),
            checked(f.autofill_passwords),
            status_slot("autofill"),
        ),
    );
    format!(
        "<h2>Downloads</h2>{downloads}\
         <p class=muted>Leave the location empty for the default folder. Shortcut: Ctrl+J opens <a href=\"rustomium://downloads/\">Downloads</a>.</p>\
         <h2>Cache</h2>{cache}\
         <p class=muted>{used} <a href=\"rustomium://settings/clear?range=all&amp;cache=1\">Clear cached files</a></p>\
         <h2>Passwords</h2>{passwords}\
         <p class=muted><a href=\"rustomium://passwords/\">Manage passwords</a></p>{sites}{graphics}",
    )
}

/// `rustomium://settings`: search engine and clearing browsing data.
pub fn settings_page(
    providers: &[Provider],
    current: Option<&str>,
    custom: Option<&str>,
    private: bool,
    message: Option<&str>,
) -> String {
    settings_page_with(
        providers,
        current,
        custom,
        private,
        message,
        &FeatureSettings::default(),
    )
}

/// `rustomium://settings` with the download, cache and password sections.
pub fn settings_page_with(
    providers: &[Provider],
    current: Option<&str>,
    custom: Option<&str>,
    private: bool,
    message: Option<&str>,
    features: &FeatureSettings,
) -> String {
    let mut body = note(message);
    if private {
        body.push_str(
            "<p class=muted>This is a private window: changes here last until it closes.</p>",
        );
    }
    // Not chosen yet: the default is what searches use, so it shows
    // (choosing another one is a change that saves).
    let current = current.or(Some(crate::search::DEFAULT_PROVIDER));
    let mut options = String::new();
    for p in providers {
        let sel = if current == Some(p.id) {
            " selected"
        } else {
            ""
        };
        options.push_str(&format!(
            "<option value=\"{}\"{sel}>{}</option>",
            p.id,
            escape(p.name)
        ));
    }
    let sel = if current == Some(CUSTOM) {
        " selected"
    } else {
        ""
    };
    body.push_str("<p class=muted>Changes are saved as you make them.</p><h2>Search engine</h2>");
    body.push_str(&auto_form(
        "search",
        "",
        &format!(
            "<p><label for=engine>Search with</label> <select name=engine id=engine data-auto>{options}\
             <option value=custom{sel}>Custom</option></select> {}</p>\
             <p><label for=template>Custom address</label> <input type=text name=template id=template data-auto value=\"{}\" \
             placeholder=\"https://search.example/?q=%s\" size=40> {}</p>",
            status_slot("engine"),
            escape(custom.unwrap_or("")),
            status_slot("template"),
        ),
    ));
    body.push_str(
        "<p class=muted>Custom addresses must start with https:// and contain %s where the search terms go. \
         Search suggestions are off: nothing is sent until you search.</p>",
    );
    body.push_str(
        "<h2>Clear browsing data</h2><form action=\"rustomium://settings/clear\" method=get>\
         <p>Time range: <select name=range><option value=hour>Last hour</option><option value=day>Last 24 hours</option>\
         <option value=week>Last 7 days</option><option value=4weeks>Last 4 weeks</option><option value=all>All time</option></select></p>\
         <p><label><input type=checkbox name=history checked> Browsing history</label><br>\
         <label><input type=checkbox name=cookies checked> Cookies</label><br>\
         <label><input type=checkbox name=site_data checked> Site data (local storage, IndexedDB, caches)</label><br>\
         <label><input type=checkbox name=cache checked> Cached files</label></p>\
         <button>Clear data</button></form>",
    );
    body.push_str(&feature_settings_html(features));
    body.push_str(&format!("<script>{SETTINGS_SCRIPT}</script>"));
    page("Settings", &body)
}

/// `rustomium://welcome`: the first-run search engine choice, providers
/// in the given (neutral) order, none preselected.
pub fn welcome_page(providers: &[&Provider]) -> String {
    let mut body = String::from(
        "<p>Choose the search engine for the address bar. You can change it any time in Settings.</p>",
    );
    for p in providers {
        body.push_str(&format!(
            "<a class=choice href=\"rustomium://welcome/choose?engine={}\">{}</a>",
            p.id,
            escape(p.name)
        ));
    }
    page("Welcome to rustOmium", &body)
}

/// `rustomium://tracing`: start and stop a performance trace of every
/// process. `recording` is how long the current session has run;
/// `saved` lists the files written in this run.
pub fn tracing_page(
    recording: Option<std::time::Duration>,
    saved: &[String],
    message: Option<&str>,
) -> String {
    let mut body = note(message);
    body.push_str(
 "<p>A trace records what every process (browser, renderers, network, media) spends its time on: script tasks, style, layout, paint, IPC, compositing, network requests, garbage collection and JIT compilation. Open the file in <a href=\"https://ui.perfetto.dev\">ui.perfetto.dev</a> or <code>chrome://tracing</code>.</p>",
    );
    match recording {
        Some(d) => body.push_str(&format!(
            "<p class=warn>Recording for {:.0} s.</p><p><a class=choice id=stop href=\"rustomium://tracing/stop\">Stop and save</a></p>",
            d.as_secs_f64()
        )),
        None => body.push_str(
            "<p><a class=choice id=start href=\"rustomium://tracing/start\">Start recording</a></p>",
        ),
    }
    body.push_str(
 "<p class=detail>Ctrl+Shift+Alt+T starts and stops recording from any page; <code>RUSTOMIUM_TRACE=file.json</code> records from startup to exit.</p>",
    );
    if !saved.is_empty() {
        body.push_str("<h2>Saved traces</h2><ul class=list>");
        for f in saved.iter().rev() {
            body.push_str(&format!("<li><code>{}</code></li>", escape(f)));
        }
        body.push_str("</ul>");
    }
    page("Tracing", &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracing_page_states() {
        let idle = tracing_page(None, &["C:/t<1>.json".into()], Some("Saved"));
        assert!(idle.contains("rustomium://tracing/start"));
        assert!(idle.contains("t&lt;1&gt;.json"));
        assert!(idle.contains("Saved"));
        let on = tracing_page(Some(std::time::Duration::from_secs(3)), &[], None);
        assert!(on.contains("rustomium://tracing/stop"));
        assert!(on.contains("Recording for 3 s"));
    }

    #[test]
    fn query_parsing() {
        assert_eq!(
            query_param("rustomium://settings/search?engine=custom&template=https%3A%2F%2Fs.example%2F%3Fq%3D%25s", "template").as_deref(),
            Some("https://s.example/?q=%s")
        );
        assert_eq!(
            query_param("rustomium://history/?q=a+b", "q").as_deref(),
            Some("a b")
        );
        assert_eq!(query_param("rustomium://history/", "q"), None);
        assert_eq!(decode_component("100%"), "100%");
        assert_eq!(decode_component("%zz"), "%zz");
    }

    #[test]
    fn pages_escape_content() {
        let e = Entry {
            url: "https://x/<script>".into(),
            title: "<b>t</b>".into(),
            last_visit: 0,
            visits: 1,
        };
        let html = history_page(&[e], "\"q", None);
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;b&gt;t&lt;/b&gt;"));
        assert!(html.contains("1970-01-01 00:00 UTC"));
        let w = welcome_page(&crate::search::neutral_order(3));
        assert!(w.contains("Google") && w.contains("DuckDuckGo") && !w.contains("selected"));
    }
}

#[cfg(test)]
mod settings_tests {
    #[test]
    fn settings_have_download_cache_and_password_sections() {
        let f = super::FeatureSettings {
            download_dir: "D:/Downloads <x>".into(),
            ask_where_to_save: true,
            cache_mb: 256,
            cache_used: Some(3_000_000),
            offer_save_passwords: false,
            autofill_passwords: true,
            site_permissions: Vec::new(),
            gpu_fallback: false,
            gpu_process: None,
        };
        let html = super::settings_page_with(crate::search::PROVIDERS, None, None, false, None, &f);
        assert!(!html.contains("Graphics"));
        let process = super::FeatureSettings {
            gpu_process: Some(super::GpuProcessSetting {
                enabled: true,
                in_use: true,
                status: "a GPU process <1> draws the windows.".into(),
            }),
            ..super::FeatureSettings::default()
        };
        let process_html =
            super::settings_page_with(crate::search::PROVIDERS, None, None, false, None, &process);
        assert!(process_html.contains("<h2>Graphics</h2>"));
        assert!(process_html.contains("name=gpu-process id=gpu-process data-auto checked"));
        assert!(process_html.contains("Currently: a GPU process &lt;1&gt; draws the windows."));
        assert!(!process_html.contains("Restart rustOmium"));
        assert!(!process_html.contains("started again"));
        let gpu = super::FeatureSettings {
            gpu_fallback: true,
            ..super::FeatureSettings::default()
        };
        let gpu_html =
            super::settings_page_with(crate::search::PROVIDERS, None, None, false, None, &gpu);
        assert!(
            gpu_html.contains("<h2>Graphics</h2>") && gpu_html.contains("rustomium://settings/gpu")
        );
        assert!(html.contains("rustomium://settings/set"));
        assert!(html.contains("Downloads &lt;x&gt;"));
        assert!(html.contains("name=ask id=ask data-auto checked"));
        assert!(html.contains("value=256"));
        assert!(html.contains("3.0 MB in use"));
        assert!(
            html.contains("name=offer id=offer data-auto>")
                && html.contains("name=autofill id=autofill data-auto checked")
        );
        assert!(html.contains("rustomium://passwords/"));
        assert!(html.contains("Site settings") && html.contains("Sites ask when they need them"));
    }

    #[test]
    fn settings_save_on_their_own() {
        let f = super::FeatureSettings {
            gpu_process: Some(super::GpuProcessSetting {
                enabled: false,
                in_use: false,
                status: "the browser draws its windows itself.".into(),
            }),
            ..super::FeatureSettings::default()
        };
        let html = super::settings_page_with(crate::search::PROVIDERS, None, None, false, None, &f);
        // No Save button, except the fallback without scripts.
        let saves = html.matches("<button>Save</button>").count();
        assert_eq!(
            saves,
            html.matches("<noscript><button>Save</button></noscript>")
                .count()
        );
        assert!(saves >= 4);
        // Every preference control saves on its own and has a status.
        for key in [
            "engine",
            "template",
            "dir",
            "ask",
            "mb",
            "offer",
            "autofill",
            "gpu-process",
        ] {
            assert!(
                html.contains(&format!("name={key} id={key} data-auto")),
                "{key}"
            );
            assert!(
                html.contains(&format!(
                    "id=status-{key} class=status role=status aria-live=polite"
                )),
                "{key}"
            );
        }
        // Text fields have labels.
        for key in ["engine", "template", "dir", "mb"] {
            assert!(html.contains(&format!("<label for={key}>")), "{key}");
        }
        assert!(html.contains("<script>") && html.contains("rustomium://settings/set?"));
        // Actions stay buttons.
        assert!(
            html.contains("<button>Clear data</button>") && html.contains("<button>Allow</button>")
        );
    }

    #[test]
    fn restart_note_only_when_the_preference_differs_from_this_run() {
        let setting = |enabled, in_use| super::GpuProcessSetting {
            enabled,
            in_use,
            status: "s.".into(),
        };
        assert!(!setting(true, true).restart_needed());
        assert!(!setting(false, false).restart_needed());
        assert!(setting(true, false).restart_needed());
        assert!(setting(false, true).restart_needed());
        assert_eq!(super::gpu_restart_note(&setting(true, true)), "");
        assert!(
            super::gpu_restart_note(&setting(true, false)).contains("Restart rustOmium to apply")
        );
        assert!(super::gpu_restart_note(&setting(false, true)).contains("not used"));
        let page = |enabled, in_use| {
            super::settings_page_with(
                crate::search::PROVIDERS,
                None,
                None,
                false,
                None,
                &super::FeatureSettings {
                    gpu_process: Some(setting(enabled, in_use)),
                    ..super::FeatureSettings::default()
                },
            )
        };
        assert!(!page(true, true).contains("Restart rustOmium"));
        assert!(page(false, true).contains(
            "<p id=gpu-restart role=status aria-live=polite><span class=restart>Restart rustOmium to apply"
        ));
    }

    #[test]
    fn site_settings_list_permissions_with_reset_links() {
        let f = super::FeatureSettings {
            site_permissions: vec![
                (
                    "https://a.example".into(),
                    "notifications".into(),
                    "granted".into(),
                ),
                ("https://a.example".into(), "popups".into(), "denied".into()),
                (
                    "https://<b>.example".into(),
                    "popups".into(),
                    "granted".into(),
                ),
            ],
            ..super::FeatureSettings::default()
        };
        let html = super::settings_page_with(crate::search::PROVIDERS, None, None, false, None, &f);
        assert!(html.contains("<td>https://a.example</td><td>Notifications</td><td>Allowed</td>"));
        assert!(html.contains("<td>Pop-ups and redirects</td><td>Blocked</td>"));
        assert_eq!(
            html.matches("rustomium://settings/permissions?reset=https%3A%2F%2Fa.example")
                .count(),
            1
        );
        assert!(html.contains("https://&lt;b&gt;.example"));
    }
}

#[cfg(test)]
mod history_page_tests {
    #[test]
    fn history_page_lists_visits() {
        let h = crate::history::History::open(None).unwrap();
        h.record_visit("https://visited.example/", "Visited page", 86_400_000)
            .unwrap();
        let html = super::history_page(&h.search("", 10).unwrap(), "", None);
        assert!(html.contains("Visited page"));
        assert!(html.contains("https://visited.example/"));
        assert!(html.contains("1970-01-02 00:00 UTC"));
    }
}
